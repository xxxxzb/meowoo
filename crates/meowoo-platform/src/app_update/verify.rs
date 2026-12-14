//! Offline Ed25519 signature verification, SHA-256 archive checking, pre-extraction ZIP
//! central-directory safety inspection, safe `ditto` unpacking, recursive symlink validation,
//! `Info.plist` metadata validation, and `codesign --verify` policy hook.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use ed25519_dalek::{Signature, Signer as _, SigningKey, VerifyingKey};
use meowoo_model::AppVersion;
use sha2::{Digest as _, Sha256};
use thiserror::Error;

use super::manifest::expected_asset_name;
use super::{EXPECTED_BUNDLE_EXECUTABLE, EXPECTED_BUNDLE_IDENTIFIER};
use crate::util::{open_file_no_follow, run_command_with_timeout};

static UNPACK_COUNTER: AtomicU64 = AtomicU64::new(1);

const ED25519_SPKI_PREFIX: [u8; 12] = [
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];
const PEM_PUBLIC_KEY_BEGIN: &str = "-----BEGIN PUBLIC KEY-----";
const PEM_PUBLIC_KEY_END: &str = "-----END PUBLIC KEY-----";

const MAX_ZIP_ENTRIES: u64 = 10_000;
const MAX_UNCOMPRESSED_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_ZIP_CENTRAL_DIR_BYTES: u64 = 16 * 1024 * 1024;
const MAX_SYMLINK_TARGET_BYTES: u64 = 4096;
const MAX_BUNDLE_WALK_DEPTH: usize = 64;

const ZIP_EOCD_SIG: [u8; 4] = [0x50, 0x4b, 0x05, 0x06];
const ZIP64_LOCATOR_SIG: [u8; 4] = [0x50, 0x4b, 0x06, 0x07];
const ZIP64_EOCD_SIG: [u8; 4] = [0x50, 0x4b, 0x06, 0x06];
const ZIP_CD_HEADER_SIG: [u8; 4] = [0x50, 0x4b, 0x01, 0x02];
const ZIP_LOCAL_HEADER_SIG: [u8; 4] = [0x50, 0x4b, 0x03, 0x04];

const DITTO_TIMEOUT: Duration = Duration::from_secs(120);
const CODESIGN_TIMEOUT: Duration = Duration::from_secs(60);
const PLUTIL_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Error)]
pub enum VerifyError {
    #[error("文件读写失败: {0}")]
    Io(#[from] io::Error),
    #[error("目标版本号无效: {0}")]
    InvalidVersion(String),
    #[error("拒绝降级或重放安装包（当前 v{current}，目标 v{target}）")]
    NotNewerVersion { current: String, target: String },
    #[error("安装包名称不合法: 预期 {expected}，实际 {actual}")]
    AssetNameMismatch { expected: String, actual: String },
    #[error("安装包大小校验失败: 预期 {expected} 字节，实际 {actual} 字节")]
    SizeMismatch { expected: u64, actual: u64 },
    #[error("安装包 SHA-256 校验失败")]
    Sha256Mismatch,
    #[error("内置签名公钥格式无效")]
    InvalidPublicKey,
    #[error("签名格式无效")]
    InvalidSignatureEncoding,
    #[error("Ed25519 离线签名校验失败")]
    SignatureVerificationFailed,
    #[error("解压安装包失败: {0}")]
    UnpackFailed(String),
    #[error("解压产物结构无效: {0}")]
    InvalidBundleStructure(String),
    #[error("解析 Info.plist 失败: {0}")]
    InvalidInfoPlist(String),
    #[error("代码签名校验失败: {0}")]
    CodeSignFailed(String),
}

/// Parameters required to verify a downloaded macOS update archive offline.
#[derive(Clone, Copy, Debug)]
pub struct ArchiveExpectation<'a> {
    pub current_version: &'a AppVersion,
    pub expected_version: &'a str,
    pub expected_arch: &'a str,
    pub expected_asset_name: &'a str,
    pub expected_size: u64,
    pub expected_sha256: &'a str,
    pub signature_b64: &'a str,
    pub public_key_b64: &'a str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedArchiveDigest {
    pub version: AppVersion,
    pub size_bytes: u64,
    pub sha256_hex: String,
}

/// Optional macOS `codesign --verify` verification policy for unpacked `.app` bundles.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BundleCodeSignPolicy {
    /// Skips `codesign` verification (for unsigned synthetic test bundles).
    Skip,
    /// Runs `/usr/bin/codesign --verify --deep --strict -R =identifier "app.meowoo" <bundle>`.
    StrictBundle,
    /// Runs `/usr/bin/codesign --verify --deep --strict -R <req> <bundle>`.
    Requirement(String),
}

/// Constructs the domain-separated canonical signing statement bound to version, arch, asset, size, and SHA-256.
#[must_use]
pub fn canonical_signing_payload(
    version: &str,
    arch: &str,
    asset_name: &str,
    size: u64,
    sha256_hex: &str,
) -> String {
    let sha = sha256_hex.to_ascii_lowercase();
    format!(
        "meowoo-app-update-v1\nversion={version}\narch={arch}\nasset={asset_name}\nsize={size}\nsha256={sha}"
    )
}

/// Decodes an Ed25519 public verifying key from 32-byte raw base64, 44-byte Ed25519 SPKI DER
/// base64 (ignoring ASCII whitespace), or standard `-----BEGIN PUBLIC KEY-----` PEM.
///
/// # Errors
/// Returns [`VerifyError::InvalidPublicKey`] if decoding fails or the key is not a valid Ed25519 key.
pub fn parse_verifying_key_base64(input: &str) -> Result<VerifyingKey, VerifyError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(VerifyError::InvalidPublicKey);
    }

    let key_bytes: [u8; 32] = if trimmed.contains("-----BEGIN") {
        let lines: Vec<&str> = trimmed
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        if lines.len() < 3
            || lines.first() != Some(&PEM_PUBLIC_KEY_BEGIN)
            || lines.last() != Some(&PEM_PUBLIC_KEY_END)
        {
            return Err(VerifyError::InvalidPublicKey);
        }
        let body: String = lines[1..lines.len() - 1]
            .iter()
            .flat_map(|line| line.chars())
            .filter(|c| !c.is_ascii_whitespace())
            .collect();
        let der = BASE64
            .decode(body)
            .map_err(|_| VerifyError::InvalidPublicKey)?;
        if der.len() != 44 || !der.starts_with(&ED25519_SPKI_PREFIX) {
            return Err(VerifyError::InvalidPublicKey);
        }
        der[12..44]
            .try_into()
            .map_err(|_| VerifyError::InvalidPublicKey)?
    } else {
        let compact: String = trimmed
            .chars()
            .filter(|c| !c.is_ascii_whitespace())
            .collect();
        let decoded = BASE64
            .decode(compact)
            .map_err(|_| VerifyError::InvalidPublicKey)?;
        if decoded.len() == 32 {
            decoded
                .try_into()
                .map_err(|_| VerifyError::InvalidPublicKey)?
        } else if decoded.len() == 44 && decoded.starts_with(&ED25519_SPKI_PREFIX) {
            decoded[12..44]
                .try_into()
                .map_err(|_| VerifyError::InvalidPublicKey)?
        } else {
            return Err(VerifyError::InvalidPublicKey);
        }
    };

    VerifyingKey::from_bytes(&key_bytes).map_err(|_| VerifyError::InvalidPublicKey)
}

/// Signs the canonical statement with a 32-byte Ed25519 secret seed and returns standard base64.
#[must_use]
pub fn sign_canonical_payload(
    signing_key_bytes: &[u8; 32],
    version: &str,
    arch: &str,
    asset_name: &str,
    size: u64,
    sha256_hex: &str,
) -> String {
    let signing_key = SigningKey::from_bytes(signing_key_bytes);
    let payload = canonical_signing_payload(version, arch, asset_name, size, sha256_hex);
    let signature = signing_key.sign(payload.as_bytes());
    BASE64.encode(signature.to_bytes())
}

pub(crate) fn parse_signature_base64(signature_b64: &str) -> Result<Signature, VerifyError> {
    let sig_raw = BASE64
        .decode(signature_b64.trim())
        .map_err(|_| VerifyError::InvalidSignatureEncoding)?;
    let sig_bytes: [u8; 64] = sig_raw
        .try_into()
        .map_err(|_| VerifyError::InvalidSignatureEncoding)?;
    Ok(Signature::from_bytes(&sig_bytes))
}

pub(crate) fn verify_canonical_signature(
    version: &str,
    arch: &str,
    asset_name: &str,
    size: u64,
    sha256_hex: &str,
    signature_b64: &str,
    public_key_b64: &str,
) -> Result<(), VerifyError> {
    let verifying_key = parse_verifying_key_base64(public_key_b64)?;
    let signature = parse_signature_base64(signature_b64)?;
    let payload = canonical_signing_payload(version, arch, asset_name, size, sha256_hex);
    verifying_key
        .verify_strict(payload.as_bytes(), &signature)
        .map_err(|_| VerifyError::SignatureVerificationFailed)
}

fn verify_computed_digest(
    actual_size: u64,
    actual_sha256: String,
    expectation: &ArchiveExpectation<'_>,
) -> Result<VerifiedArchiveDigest, VerifyError> {
    let target_version: AppVersion = expectation
        .expected_version
        .parse()
        .map_err(|_| VerifyError::InvalidVersion(expectation.expected_version.to_string()))?;
    if target_version <= *expectation.current_version {
        return Err(VerifyError::NotNewerVersion {
            current: expectation.current_version.to_string(),
            target: target_version.to_string(),
        });
    }

    let required_asset =
        expected_asset_name(expectation.expected_version, expectation.expected_arch);
    if expectation.expected_asset_name != required_asset {
        return Err(VerifyError::AssetNameMismatch {
            expected: required_asset,
            actual: expectation.expected_asset_name.to_string(),
        });
    }

    if actual_size != expectation.expected_size {
        return Err(VerifyError::SizeMismatch {
            expected: expectation.expected_size,
            actual: actual_size,
        });
    }

    let expected_sha = expectation.expected_sha256.to_ascii_lowercase();
    if actual_sha256 != expected_sha {
        return Err(VerifyError::Sha256Mismatch);
    }

    verify_canonical_signature(
        expectation.expected_version,
        expectation.expected_arch,
        expectation.expected_asset_name,
        actual_size,
        &actual_sha256,
        expectation.signature_b64,
        expectation.public_key_b64,
    )?;

    Ok(VerifiedArchiveDigest {
        version: target_version,
        size_bytes: actual_size,
        sha256_hex: actual_sha256,
    })
}

/// Verifies archive bytes against size, SHA-256, downgrade protection, and strict Ed25519 signature.
///
/// # Errors
/// Returns [`VerifyError`] if any version, digest, or cryptographic check fails.
pub fn verify_archive_bytes(
    archive_bytes: &[u8],
    expectation: &ArchiveExpectation<'_>,
) -> Result<VerifiedArchiveDigest, VerifyError> {
    let actual_size = archive_bytes.len() as u64;
    let actual_sha256 = hex::encode(Sha256::digest(archive_bytes));
    verify_computed_digest(actual_size, actual_sha256, expectation)
}

/// Streams an archive file from disk (`O_NOFOLLOW`) and verifies size, SHA-256, downgrade check,
/// and strict Ed25519 signature.
///
/// # Errors
/// Returns [`VerifyError`] if reading fails or any integrity/signature check fails.
pub fn verify_archive_file(
    archive_path: &Path,
    expectation: &ArchiveExpectation<'_>,
) -> Result<VerifiedArchiveDigest, VerifyError> {
    let meta = fs::symlink_metadata(archive_path)?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(VerifyError::InvalidBundleStructure(
            "安装包路径不是普通文件".into(),
        ));
    }

    let mut file = open_file_no_follow(archive_path).map_err(|err| {
        if err.kind() == io::ErrorKind::InvalidInput {
            VerifyError::InvalidBundleStructure("安装包路径不是普通文件".into())
        } else {
            VerifyError::Io(err)
        }
    })?;
    verify_archive_reader(&mut file, expectation)
}

fn verify_archive_reader(
    file: &mut File,
    expectation: &ArchiveExpectation<'_>,
) -> Result<VerifiedArchiveDigest, VerifyError> {
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut actual_size: u64 = 0;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        actual_size = actual_size.saturating_add(n as u64);
    }
    let actual_sha256 = hex::encode(hasher.finalize());
    verify_computed_digest(actual_size, actual_sha256, expectation)
}

/// Builds the exact `/usr/bin/codesign` CLI arguments for `policy`.
#[must_use]
pub fn build_codesign_verify_args(
    app_bundle: &Path,
    policy: &BundleCodeSignPolicy,
) -> Option<Vec<OsString>> {
    match policy {
        BundleCodeSignPolicy::Skip => None,
        BundleCodeSignPolicy::StrictBundle => Some(vec![
            OsString::from("--verify"),
            OsString::from("--deep"),
            OsString::from("--strict"),
            OsString::from("-R"),
            OsString::from(format!("=identifier \"{EXPECTED_BUNDLE_IDENTIFIER}\"")),
            app_bundle.as_os_str().to_os_string(),
        ]),
        BundleCodeSignPolicy::Requirement(req) => {
            let trimmed = req.trim();
            let inline_req = if trimmed.starts_with('=') {
                trimmed.to_string()
            } else {
                format!("={trimmed}")
            };
            Some(vec![
                OsString::from("--verify"),
                OsString::from("--deep"),
                OsString::from("--strict"),
                OsString::from("-R"),
                OsString::from(inline_req),
                app_bundle.as_os_str().to_os_string(),
            ])
        }
    }
}

/// Executes `/usr/bin/codesign` when required by `policy`.
///
/// # Errors
/// Returns [`VerifyError::CodeSignFailed`] if `codesign` rejects the bundle or fails to run.
pub fn verify_bundle_codesign(
    app_bundle: &Path,
    policy: &BundleCodeSignPolicy,
) -> Result<(), VerifyError> {
    let Some(args) = build_codesign_verify_args(app_bundle, policy) else {
        return Ok(());
    };
    let output = run_command_with_timeout(
        Command::new("/usr/bin/codesign").args(&args),
        None,
        CODESIGN_TIMEOUT,
    )?;
    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        Err(VerifyError::CodeSignFailed(if stderr.is_empty() {
            format!("codesign exited with {}", output.status)
        } else {
            stderr
        }))
    }
}

/// Inspects a ZIP archive's Central Directory before extraction to reject path traversal,
/// absolute paths, out-of-bundle symlinks, special files, entry floods, and Zip Bombs.
///
/// # Errors
/// Returns [`VerifyError::InvalidBundleStructure`] or [`VerifyError::Io`] on any unsafe or invalid ZIP.
pub fn inspect_zip_archive_safety(zip_path: &Path) -> Result<(), VerifyError> {
    let mut file = open_file_no_follow(zip_path).map_err(|err| {
        if err.kind() == io::ErrorKind::InvalidInput {
            VerifyError::InvalidBundleStructure("压缩包路径不是普通文件".into())
        } else {
            VerifyError::Io(err)
        }
    })?;
    inspect_zip_reader_safety(&mut file)
}

fn read_u16_le(buf: &[u8], offset: usize) -> Option<u16> {
    let bytes: [u8; 2] = buf.get(offset..offset + 2)?.try_into().ok()?;
    Some(u16::from_le_bytes(bytes))
}

fn read_u32_le(buf: &[u8], offset: usize) -> Option<u32> {
    let bytes: [u8; 4] = buf.get(offset..offset + 4)?.try_into().ok()?;
    Some(u32::from_le_bytes(bytes))
}

fn read_u64_le(buf: &[u8], offset: usize) -> Option<u64> {
    let bytes: [u8; 8] = buf.get(offset..offset + 8)?.try_into().ok()?;
    Some(u64::from_le_bytes(bytes))
}

struct ZipDirectoryInfo {
    total_entries: u64,
    cd_size: u64,
    cd_offset: u64,
}

fn locate_zip_central_directory(
    file: &mut File,
    file_len: u64,
) -> Result<ZipDirectoryInfo, VerifyError> {
    if file_len < 22 {
        return Err(VerifyError::InvalidBundleStructure(
            "压缩包不是有效的 ZIP 文件".into(),
        ));
    }
    let tail_len = file_len.min(22 + 65_535) as usize;
    let tail_start = file_len - tail_len as u64;
    file.seek(SeekFrom::Start(tail_start))?;
    let mut tail = vec![0u8; tail_len];
    file.read_exact(&mut tail)?;

    let mut eocd_rel = None;
    for pos in (0..=tail_len - 22).rev() {
        if tail[pos..pos + 4] == ZIP_EOCD_SIG {
            let comment_len = read_u16_le(&tail, pos + 20).unwrap_or(0) as usize;
            if pos + 22 + comment_len == tail_len {
                eocd_rel = Some(pos);
                break;
            }
        }
    }
    let Some(pos) = eocd_rel else {
        return Err(VerifyError::InvalidBundleStructure(
            "ZIP 缺少中央目录结束记录".into(),
        ));
    };

    let disk_num = read_u16_le(&tail, pos + 4).unwrap_or(0);
    let cd_disk = read_u16_le(&tail, pos + 6).unwrap_or(0);
    let entries_16 = read_u16_le(&tail, pos + 10).unwrap_or(0);
    let cd_size_32 = read_u32_le(&tail, pos + 12).unwrap_or(0);
    let cd_offset_32 = read_u32_le(&tail, pos + 16).unwrap_or(0);

    let needs_zip64 = entries_16 == u16::MAX
        || cd_size_32 == u32::MAX
        || cd_offset_32 == u32::MAX
        || disk_num == u16::MAX
        || cd_disk == u16::MAX;

    if needs_zip64 {
        let eocd_abs = tail_start + pos as u64;
        if eocd_abs < 20 {
            return Err(VerifyError::InvalidBundleStructure(
                "ZIP64 定位记录缺失".into(),
            ));
        }
        file.seek(SeekFrom::Start(eocd_abs - 20))?;
        let mut locator = [0u8; 20];
        file.read_exact(&mut locator)?;
        if locator[0..4] != ZIP64_LOCATOR_SIG {
            return Err(VerifyError::InvalidBundleStructure(
                "ZIP64 定位记录签名无效".into(),
            ));
        }
        let zip64_eocd_offset = read_u64_le(&locator, 8).unwrap_or(u64::MAX);
        if zip64_eocd_offset
            .checked_add(56)
            .is_none_or(|end| end > file_len)
        {
            return Err(VerifyError::InvalidBundleStructure(
                "ZIP64 中央目录偏移越界".into(),
            ));
        }
        file.seek(SeekFrom::Start(zip64_eocd_offset))?;
        let mut z64 = [0u8; 56];
        file.read_exact(&mut z64)?;
        if z64[0..4] != ZIP64_EOCD_SIG {
            return Err(VerifyError::InvalidBundleStructure(
                "ZIP64 中央目录记录签名无效".into(),
            ));
        }
        let z64_disk = read_u32_le(&z64, 16).unwrap_or(1);
        let z64_cd_disk = read_u32_le(&z64, 20).unwrap_or(1);
        if z64_disk != 0 || z64_cd_disk != 0 {
            return Err(VerifyError::InvalidBundleStructure(
                "不支持分卷 ZIP 压缩包".into(),
            ));
        }
        Ok(ZipDirectoryInfo {
            total_entries: read_u64_le(&z64, 32).unwrap_or(0),
            cd_size: read_u64_le(&z64, 40).unwrap_or(0),
            cd_offset: read_u64_le(&z64, 48).unwrap_or(0),
        })
    } else {
        if disk_num != 0 || cd_disk != 0 {
            return Err(VerifyError::InvalidBundleStructure(
                "不支持分卷 ZIP 压缩包".into(),
            ));
        }
        Ok(ZipDirectoryInfo {
            total_entries: u64::from(entries_16),
            cd_size: u64::from(cd_size_32),
            cd_offset: u64::from(cd_offset_32),
        })
    }
}

fn parse_zip64_extra(
    extra: &[u8],
    uncompressed: &mut u64,
    compressed: &mut u64,
    local_offset: &mut u64,
) -> Result<(), VerifyError> {
    let mut cursor = 0usize;
    while cursor + 4 <= extra.len() {
        let header_id = read_u16_le(extra, cursor).unwrap_or(0);
        let data_size = read_u16_le(extra, cursor + 2).unwrap_or(0) as usize;
        let data_start = cursor + 4;
        let Some(data_end) = data_start.checked_add(data_size) else {
            return Err(VerifyError::InvalidBundleStructure(
                "ZIP 扩展字段长度溢出".into(),
            ));
        };
        if data_end > extra.len() {
            return Err(VerifyError::InvalidBundleStructure(
                "ZIP 扩展字段越界".into(),
            ));
        }
        if header_id == 0x0001 {
            let field = &extra[data_start..data_end];
            let mut off = 0usize;
            if *uncompressed == u64::from(u32::MAX) {
                *uncompressed = read_u64_le(field, off).ok_or_else(|| {
                    VerifyError::InvalidBundleStructure("ZIP64 解压大小缺失".into())
                })?;
                off += 8;
            }
            if *compressed == u64::from(u32::MAX) {
                *compressed = read_u64_le(field, off).ok_or_else(|| {
                    VerifyError::InvalidBundleStructure("ZIP64 压缩大小缺失".into())
                })?;
                off += 8;
            }
            if *local_offset == u64::from(u32::MAX) {
                *local_offset = read_u64_le(field, off).ok_or_else(|| {
                    VerifyError::InvalidBundleStructure("ZIP64 本地头偏移缺失".into())
                })?;
            }
            return Ok(());
        }
        cursor = data_end;
    }
    Ok(())
}

fn validate_zip_entry_path(name: &str) -> Result<Vec<&str>, VerifyError> {
    if name.is_empty() || name.contains('\0') || name.contains('\\') || name.starts_with('/') {
        return Err(VerifyError::InvalidBundleStructure(format!(
            "ZIP 包含非法路径条目: {name}"
        )));
    }
    let trimmed = name.trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(VerifyError::InvalidBundleStructure(
            "ZIP 包含空目录条目".into(),
        ));
    }
    let mut parts = Vec::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." || seg.contains(':') {
            return Err(VerifyError::InvalidBundleStructure(format!(
                "ZIP 包含路径遍历或非法段: {name}"
            )));
        }
        parts.push(seg);
    }
    if !matches!(parts.first().copied(), Some("Meowoo.app" | "__MACOSX")) {
        return Err(VerifyError::InvalidBundleStructure(format!(
            "ZIP 包含应用包之外的顶层条目: {name}"
        )));
    }
    Ok(parts)
}

fn validate_relative_symlink_within_bundle(
    entry_rel_from_bundle: &[&str],
    target: &str,
) -> Result<(), VerifyError> {
    if target.is_empty()
        || target.contains('\0')
        || target.starts_with('/')
        || target.contains('\\')
    {
        return Err(VerifyError::InvalidBundleStructure(format!(
            "检测到越界或绝对符号链接目标: {target}"
        )));
    }
    let Some(parent_len) = entry_rel_from_bundle.len().checked_sub(1) else {
        return Err(VerifyError::InvalidBundleStructure(
            "符号链接不能位于应用包根目录".into(),
        ));
    };
    let mut depth = parent_len;
    for comp in Path::new(target).components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(_) => {
                depth = depth.saturating_add(1);
            }
            Component::ParentDir => {
                if depth == 0 {
                    return Err(VerifyError::InvalidBundleStructure(format!(
                        "符号链接逃逸应用包根目录: {target}"
                    )));
                }
                depth -= 1;
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(VerifyError::InvalidBundleStructure(format!(
                    "符号链接指向绝对路径: {target}"
                )));
            }
        }
    }
    Ok(())
}

fn inspect_zip_reader_safety(file: &mut File) -> Result<(), VerifyError> {
    let file_len = file.metadata()?.len();
    let dir_info = locate_zip_central_directory(file, file_len)?;

    if dir_info.total_entries == 0 || dir_info.total_entries > MAX_ZIP_ENTRIES {
        return Err(VerifyError::InvalidBundleStructure(format!(
            "ZIP 条目数量异常: {}",
            dir_info.total_entries
        )));
    }
    if dir_info.cd_size > MAX_ZIP_CENTRAL_DIR_BYTES {
        return Err(VerifyError::InvalidBundleStructure(
            "ZIP 中央目录体积超过安全上限".into(),
        ));
    }
    if dir_info
        .cd_offset
        .checked_add(dir_info.cd_size)
        .is_none_or(|end| end > file_len)
    {
        return Err(VerifyError::InvalidBundleStructure(
            "ZIP 中央目录偏移越界".into(),
        ));
    }

    file.seek(SeekFrom::Start(dir_info.cd_offset))?;
    let mut cd_buf = vec![0u8; dir_info.cd_size as usize];
    file.read_exact(&mut cd_buf)?;

    let mut cursor = 0usize;
    let mut total_uncompressed: u64 = 0;

    for _ in 0..dir_info.total_entries {
        if cursor + 46 > cd_buf.len() || cd_buf[cursor..cursor + 4] != ZIP_CD_HEADER_SIG {
            return Err(VerifyError::InvalidBundleStructure(
                "ZIP 中央目录头损坏".into(),
            ));
        }
        let version_made_by = read_u16_le(&cd_buf, cursor + 4).unwrap_or(0);
        let compression_method = read_u16_le(&cd_buf, cursor + 10).unwrap_or(0);
        let mut compressed_size = u64::from(read_u32_le(&cd_buf, cursor + 20).unwrap_or(0));
        let mut uncompressed_size = u64::from(read_u32_le(&cd_buf, cursor + 24).unwrap_or(0));
        let name_len = read_u16_le(&cd_buf, cursor + 28).unwrap_or(0) as usize;
        let extra_len = read_u16_le(&cd_buf, cursor + 30).unwrap_or(0) as usize;
        let comment_len = read_u16_le(&cd_buf, cursor + 32).unwrap_or(0) as usize;
        let external_attrs = read_u32_le(&cd_buf, cursor + 38).unwrap_or(0);
        let mut local_offset = u64::from(read_u32_le(&cd_buf, cursor + 42).unwrap_or(0));

        let name_start = cursor + 46;
        let Some(extra_start) = name_start.checked_add(name_len) else {
            return Err(VerifyError::InvalidBundleStructure(
                "ZIP 条目名称溢出".into(),
            ));
        };
        let Some(comment_start) = extra_start.checked_add(extra_len) else {
            return Err(VerifyError::InvalidBundleStructure("ZIP 扩展区溢出".into()));
        };
        let Some(next_cursor) = comment_start.checked_add(comment_len) else {
            return Err(VerifyError::InvalidBundleStructure("ZIP 注释区溢出".into()));
        };
        if next_cursor > cd_buf.len() {
            return Err(VerifyError::InvalidBundleStructure(
                "ZIP 中央目录条目越界".into(),
            ));
        }

        if uncompressed_size == u64::from(u32::MAX)
            || compressed_size == u64::from(u32::MAX)
            || local_offset == u64::from(u32::MAX)
        {
            parse_zip64_extra(
                &cd_buf[extra_start..comment_start],
                &mut uncompressed_size,
                &mut compressed_size,
                &mut local_offset,
            )?;
        }

        let name = std::str::from_utf8(&cd_buf[name_start..extra_start]).map_err(|_| {
            VerifyError::InvalidBundleStructure("ZIP 条目文件名不是有效 UTF-8".into())
        })?;
        let parts = validate_zip_entry_path(name)?;

        total_uncompressed = total_uncompressed
            .checked_add(uncompressed_size)
            .ok_or_else(|| {
                VerifyError::InvalidBundleStructure("ZIP 解压总大小溢出安全上限".into())
            })?;
        if total_uncompressed > MAX_UNCOMPRESSED_ARCHIVE_BYTES {
            return Err(VerifyError::InvalidBundleStructure(format!(
                "ZIP 解压总大小超过安全上限 ({MAX_UNCOMPRESSED_ARCHIVE_BYTES} 字节)"
            )));
        }

        let host_os = version_made_by >> 8;
        if host_os == 3 || host_os == 19 {
            let unix_mode = (external_attrs >> 16) & 0o170_000;
            match unix_mode {
                0 | 0o040_000 | 0o100_000 => {}
                0o120_000 => {
                    if parts.first().copied() != Some("Meowoo.app") || parts.len() < 2 {
                        return Err(VerifyError::InvalidBundleStructure(format!(
                            "ZIP 含有非法位置的符号链接: {name}"
                        )));
                    }
                    if compression_method != 0
                        || uncompressed_size > MAX_SYMLINK_TARGET_BYTES
                        || compressed_size > MAX_SYMLINK_TARGET_BYTES
                    {
                        return Err(VerifyError::InvalidBundleStructure(format!(
                            "ZIP 符号链接条目格式异常: {name}"
                        )));
                    }
                    let target = read_stored_local_entry(
                        file,
                        file_len,
                        local_offset,
                        uncompressed_size as usize,
                    )?;
                    validate_relative_symlink_within_bundle(&parts[1..], &target)?;
                }
                _ => {
                    return Err(VerifyError::InvalidBundleStructure(format!(
                        "ZIP 包含不允许的特殊文件类型: {name}"
                    )));
                }
            }
        }

        cursor = next_cursor;
    }

    Ok(())
}

fn read_stored_local_entry(
    file: &mut File,
    file_len: u64,
    local_offset: u64,
    expected_len: usize,
) -> Result<String, VerifyError> {
    if local_offset
        .checked_add(30)
        .is_none_or(|end| end > file_len)
    {
        return Err(VerifyError::InvalidBundleStructure(
            "ZIP 本地文件头偏移越界".into(),
        ));
    }
    file.seek(SeekFrom::Start(local_offset))?;
    let mut header = [0u8; 30];
    file.read_exact(&mut header)?;
    if header[0..4] != ZIP_LOCAL_HEADER_SIG {
        return Err(VerifyError::InvalidBundleStructure(
            "ZIP 本地文件头签名无效".into(),
        ));
    }
    let name_len = u64::from(read_u16_le(&header, 26).unwrap_or(0));
    let extra_len = u64::from(read_u16_le(&header, 28).unwrap_or(0));
    let data_offset = local_offset
        .checked_add(30)
        .and_then(|v| v.checked_add(name_len))
        .and_then(|v| v.checked_add(extra_len))
        .ok_or_else(|| VerifyError::InvalidBundleStructure("ZIP 本地数据偏移溢出".into()))?;
    if data_offset
        .checked_add(expected_len as u64)
        .is_none_or(|end| end > file_len)
    {
        return Err(VerifyError::InvalidBundleStructure(
            "ZIP 符号链接数据区越界".into(),
        ));
    }
    file.seek(SeekFrom::Start(data_offset))?;
    let mut target_bytes = vec![0u8; expected_len];
    file.read_exact(&mut target_bytes)?;
    String::from_utf8(target_bytes)
        .map_err(|_| VerifyError::InvalidBundleStructure("ZIP 符号链接目标不是有效 UTF-8".into()))
}

fn copy_archive_into_private_dir(
    zip_path: &Path,
    extract_dir: &Path,
) -> Result<PathBuf, VerifyError> {
    let mut src = open_file_no_follow(zip_path).map_err(|err| {
        if err.kind() == io::ErrorKind::InvalidInput {
            VerifyError::InvalidBundleStructure("安装包路径不是普通文件".into())
        } else {
            VerifyError::Io(err)
        }
    })?;

    let private_zip = extract_dir.join(".archive.zip");
    let mut open = OpenOptions::new();
    open.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        open.mode(0o600);
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        open.custom_flags(crate::util::O_NOFOLLOW);
    }
    let mut dst = open.open(&private_zip)?;
    let mut buf = [0u8; 64 * 1024];
    let mut copied: u64 = 0;
    loop {
        let n = src.read(&mut buf)?;
        if n == 0 {
            break;
        }
        copied = copied.saturating_add(n as u64);
        if copied > MAX_UNCOMPRESSED_ARCHIVE_BYTES {
            drop(dst);
            let _ = fs::remove_file(&private_zip);
            return Err(VerifyError::InvalidBundleStructure(
                "安装包体积超过安全上限".into(),
            ));
        }
        dst.write_all(&buf[..n])?;
    }
    dst.flush()?;
    Ok(private_zip)
}

fn create_private_extract_dir(unpack_parent: &Path) -> Result<PathBuf, VerifyError> {
    fs::create_dir_all(unpack_parent)?;
    let nonce = UNPACK_COUNTER.fetch_add(1, Ordering::Relaxed);
    let extract_dir = unpack_parent.join(format!("unpacked-{}-{nonce}", std::process::id()));

    let mut dir_builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        dir_builder.mode(0o700);
    }
    dir_builder.create(&extract_dir)?;
    Ok(extract_dir)
}

fn extract_private_zip_and_validate(
    private_zip: &Path,
    extract_dir: &Path,
    expected_version: &str,
    codesign_policy: &BundleCodeSignPolicy,
) -> Result<PathBuf, VerifyError> {
    inspect_zip_archive_safety(private_zip)?;

    let ditto_output = run_command_with_timeout(
        Command::new("/usr/bin/ditto")
            .args(["-x", "-k"])
            .arg(private_zip)
            .arg(extract_dir),
        None,
        DITTO_TIMEOUT,
    )
    .map_err(|err| VerifyError::UnpackFailed(err.to_string()))?;

    let _ = fs::remove_file(private_zip);

    if !ditto_output.status.success() {
        let stderr = String::from_utf8_lossy(&ditto_output.stderr)
            .trim()
            .to_string();
        return Err(VerifyError::UnpackFailed(if stderr.is_empty() {
            format!("ditto exited with {}", ditto_output.status)
        } else {
            stderr
        }));
    }

    let app_path = extract_dir.join("Meowoo.app");
    validate_unpacked_bundle(&app_path, expected_version, codesign_policy)?;
    Ok(app_path)
}

/// Copies an archive (`O_NOFOLLOW`) into a private `0700` directory, verifies its SHA-256 + Ed25519
/// signature, inspects its ZIP central directory, extracts via `ditto`, and validates the resulting
/// bundle in one TOCTOU-free flow.
///
/// # Errors
/// Returns [`VerifyError`] if copying, cryptographic verification, ZIP safety checks, extraction,
/// bundle structure, plist metadata, or codesign fails.
pub fn verify_and_unpack_app_bundle(
    archive_path: &Path,
    expectation: &ArchiveExpectation<'_>,
    unpack_parent: &Path,
    codesign_policy: &BundleCodeSignPolicy,
) -> Result<(VerifiedArchiveDigest, PathBuf), VerifyError> {
    let extract_dir = create_private_extract_dir(unpack_parent)?;
    let result = (|| {
        let private_zip = copy_archive_into_private_dir(archive_path, &extract_dir)?;
        let digest = verify_archive_file(&private_zip, expectation)?;
        let app_path = extract_private_zip_and_validate(
            &private_zip,
            &extract_dir,
            expectation.expected_version,
            codesign_policy,
        )?;
        Ok((digest, app_path))
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&extract_dir);
    }
    result
}

/// Unpacks a verified macOS ZIP archive via `/usr/bin/ditto -x -k` into a private `0700` directory,
/// inspects its ZIP central directory before extraction, and validates `Meowoo.app` recursively,
/// including `Info.plist` metadata, executable file, symlinks, and optional `codesign`.
///
/// # Errors
/// Returns [`VerifyError`] if extraction, ZIP/symlink validation, plist validation, or codesign fails.
pub fn unpack_and_verify_app_bundle(
    zip_path: &Path,
    unpack_parent: &Path,
    expected_version: &str,
    codesign_policy: &BundleCodeSignPolicy,
) -> Result<PathBuf, VerifyError> {
    let extract_dir = create_private_extract_dir(unpack_parent)?;
    let result = (|| {
        let private_zip = copy_archive_into_private_dir(zip_path, &extract_dir)?;
        extract_private_zip_and_validate(
            &private_zip,
            &extract_dir,
            expected_version,
            codesign_policy,
        )
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&extract_dir);
    }
    result
}

pub(crate) fn validate_bundle_tree(app_path: &Path) -> Result<(), VerifyError> {
    let canon_root = fs::canonicalize(app_path)?;
    let mut stack: Vec<(PathBuf, usize)> = vec![(app_path.to_path_buf(), 0)];
    let mut seen_entries: u64 = 0;
    let mut total_bytes: u64 = 0;

    while let Some((dir, depth)) = stack.pop() {
        if depth > MAX_BUNDLE_WALK_DEPTH {
            return Err(VerifyError::InvalidBundleStructure(
                "应用包目录层级超过安全上限".into(),
            ));
        }
        for entry_res in fs::read_dir(&dir)? {
            let entry = entry_res?;
            let entry_path = entry.path();
            seen_entries = seen_entries.saturating_add(1);
            if seen_entries > MAX_ZIP_ENTRIES {
                return Err(VerifyError::InvalidBundleStructure(
                    "解压产物文件数量超过安全上限".into(),
                ));
            }

            let meta = fs::symlink_metadata(&entry_path)?;
            let file_type = meta.file_type();
            if file_type.is_symlink() {
                let target = fs::read_link(&entry_path)?;
                let target_str = target.to_str().ok_or_else(|| {
                    VerifyError::InvalidBundleStructure("符号链接目标不是有效 UTF-8".into())
                })?;
                let rel = entry_path.strip_prefix(app_path).map_err(|_| {
                    VerifyError::InvalidBundleStructure("符号链接路径超出应用包范围".into())
                })?;
                let rel_parts: Vec<&str> = rel
                    .components()
                    .map(|c| match c {
                        Component::Normal(s) => s.to_str().ok_or_else(|| {
                            VerifyError::InvalidBundleStructure("路径不是有效 UTF-8".into())
                        }),
                        _ => Err(VerifyError::InvalidBundleStructure("非法相对路径".into())),
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                validate_relative_symlink_within_bundle(&rel_parts, target_str)?;

                match fs::canonicalize(&entry_path) {
                    Ok(resolved) => {
                        if !resolved.starts_with(&canon_root) {
                            return Err(VerifyError::InvalidBundleStructure(format!(
                                "符号链接解析结果逃逸应用包根目录: {}",
                                rel.display()
                            )));
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {
                        if let Some(parent) = entry_path.parent() {
                            let canon_parent = fs::canonicalize(parent)?;
                            if !canon_parent.starts_with(&canon_root) {
                                return Err(VerifyError::InvalidBundleStructure(
                                    "符号链接父目录超出应用包范围".into(),
                                ));
                            }
                        }
                    }
                    Err(err) => {
                        return Err(VerifyError::InvalidBundleStructure(format!(
                            "无法解析应用包内符号链接 {}: {err}",
                            rel.display()
                        )));
                    }
                }
            } else if file_type.is_dir() {
                stack.push((entry_path, depth + 1));
            } else if file_type.is_file() {
                total_bytes = total_bytes.saturating_add(meta.len());
                if total_bytes > MAX_UNCOMPRESSED_ARCHIVE_BYTES {
                    return Err(VerifyError::InvalidBundleStructure(
                        "解压产物总大小超过安全上限".into(),
                    ));
                }
            } else {
                return Err(VerifyError::InvalidBundleStructure(format!(
                    "应用包包含不允许的特殊文件: {}",
                    entry_path.display()
                )));
            }
        }
    }

    Ok(())
}

pub(crate) fn validate_unpacked_bundle(
    app_path: &Path,
    expected_version: &str,
    codesign_policy: &BundleCodeSignPolicy,
) -> Result<(), VerifyError> {
    let app_meta = fs::symlink_metadata(app_path).map_err(|_| {
        VerifyError::InvalidBundleStructure("压缩包中缺少 Meowoo.app 根目录".into())
    })?;
    if app_meta.file_type().is_symlink() || !app_meta.is_dir() {
        return Err(VerifyError::InvalidBundleStructure(
            "Meowoo.app 必须是普通目录且不能为符号链接".into(),
        ));
    }

    validate_bundle_tree(app_path)?;

    let contents = app_path.join("Contents");
    let contents_meta = fs::symlink_metadata(&contents)
        .map_err(|_| VerifyError::InvalidBundleStructure("Meowoo.app 缺少 Contents 目录".into()))?;
    if contents_meta.file_type().is_symlink() || !contents_meta.is_dir() {
        return Err(VerifyError::InvalidBundleStructure(
            "Contents 必须是普通目录".into(),
        ));
    }

    let plist_path = contents.join("Info.plist");
    let plist_meta = fs::symlink_metadata(&plist_path).map_err(|_| {
        VerifyError::InvalidBundleStructure("Meowoo.app 缺少 Contents/Info.plist".into())
    })?;
    if plist_meta.file_type().is_symlink() || !plist_meta.is_file() {
        return Err(VerifyError::InvalidBundleStructure(
            "Info.plist 必须是普通文件".into(),
        ));
    }

    let plist_json = read_plist_as_json(&plist_path)?;
    let bundle_id = plist_json
        .get("CFBundleIdentifier")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    if bundle_id != EXPECTED_BUNDLE_IDENTIFIER {
        return Err(VerifyError::InvalidInfoPlist(format!(
            "CFBundleIdentifier 不匹配: 预期 {EXPECTED_BUNDLE_IDENTIFIER}，实际 {bundle_id}"
        )));
    }

    let short_ver = plist_json
        .get("CFBundleShortVersionString")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    if short_ver != expected_version {
        return Err(VerifyError::InvalidInfoPlist(format!(
            "CFBundleShortVersionString 不匹配: 预期 {expected_version}，实际 {short_ver}"
        )));
    }

    let bundle_exe = plist_json
        .get("CFBundleExecutable")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    if bundle_exe != EXPECTED_BUNDLE_EXECUTABLE {
        return Err(VerifyError::InvalidInfoPlist(format!(
            "CFBundleExecutable 不匹配: 预期 {EXPECTED_BUNDLE_EXECUTABLE}，实际 {bundle_exe}"
        )));
    }

    let macos_dir = contents.join("MacOS");
    let macos_meta = fs::symlink_metadata(&macos_dir).map_err(|_| {
        VerifyError::InvalidBundleStructure("Meowoo.app 缺少 Contents/MacOS 目录".into())
    })?;
    if macos_meta.file_type().is_symlink() || !macos_meta.is_dir() {
        return Err(VerifyError::InvalidBundleStructure(
            "Contents/MacOS 必须是普通目录".into(),
        ));
    }

    let exe_path = macos_dir.join(bundle_exe);
    let exe_meta = fs::symlink_metadata(&exe_path).map_err(|_| {
        VerifyError::InvalidBundleStructure(format!("缺少主可执行文件 {bundle_exe}"))
    })?;
    if exe_meta.file_type().is_symlink() || !exe_meta.is_file() {
        return Err(VerifyError::InvalidBundleStructure(
            "主可执行文件必须为普通文件".into(),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if exe_meta.permissions().mode() & 0o111 == 0 {
            return Err(VerifyError::InvalidBundleStructure(
                "主可执行文件缺少执行权限".into(),
            ));
        }
    }

    verify_bundle_codesign(app_path, codesign_policy)?;
    Ok(())
}

pub(crate) fn read_plist_as_json(plist_path: &Path) -> Result<serde_json::Value, VerifyError> {
    let output = run_command_with_timeout(
        Command::new("/usr/bin/plutil")
            .args(["-convert", "json", "-o", "-"])
            .arg(plist_path),
        None,
        PLUTIL_TIMEOUT,
    )?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(VerifyError::InvalidInfoPlist(stderr));
    }
    serde_json::from_slice(&output.stdout).map_err(|e| VerifyError::InvalidInfoPlist(e.to_string()))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use std::os::unix::fs::{PermissionsExt as _, symlink};

    use super::*;

    fn test_keypair() -> ([u8; 32], String) {
        let seed = [7u8; 32];
        let sk = SigningKey::from_bytes(&seed);
        let pk_b64 = BASE64.encode(sk.verifying_key().to_bytes());
        (seed, pk_b64)
    }

    fn build_synthetic_zip(entries: &[(&str, &[u8], u32, Option<u32>)]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cd = Vec::new();
        for &(name, data, unix_mode, fake_uncompressed_size) in entries {
            let local_offset = out.len() as u32;
            let name_bytes = name.as_bytes();
            let comp_len = data.len() as u32;
            let uncomp_len = fake_uncompressed_size.unwrap_or(comp_len);

            out.extend_from_slice(&ZIP_LOCAL_HEADER_SIG);
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&comp_len.to_le_bytes());
            out.extend_from_slice(&uncomp_len.to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(data);

            cd.extend_from_slice(&ZIP_CD_HEADER_SIG);
            cd.extend_from_slice(&((3u16 << 8) | 20u16).to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&comp_len.to_le_bytes());
            cd.extend_from_slice(&uncomp_len.to_le_bytes());
            cd.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&(unix_mode << 16).to_le_bytes());
            cd.extend_from_slice(&local_offset.to_le_bytes());
            cd.extend_from_slice(name_bytes);
        }
        let cd_offset = out.len() as u32;
        let cd_size = cd.len() as u32;
        out.extend_from_slice(&cd);

        let count = entries.len() as u16;
        out.extend_from_slice(&ZIP_EOCD_SIG);
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    fn write_minimal_bundle(parent: &Path, version: &str) -> PathBuf {
        let app = parent.join("Meowoo.app");
        let macos = app.join("Contents/MacOS");
        fs::create_dir_all(&macos).unwrap();
        let plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleExecutable</key>
  <string>meowoo</string>
  <key>CFBundleIdentifier</key>
  <string>app.meowoo</string>
  <key>CFBundleShortVersionString</key>
  <string>{version}</string>
</dict>
</plist>
"#
        );
        fs::write(app.join("Contents/Info.plist"), plist).unwrap();
        let exe = macos.join("meowoo");
        fs::write(&exe, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
        app
    }

    #[test]
    fn ed25519_verification_accepts_valid_and_rejects_tamper_wrong_key_and_downgrade() {
        let (seed, pk_b64) = test_keypair();
        let data = b"fake-zip-archive-payload";
        let sha = hex::encode(Sha256::digest(data));
        let sig = sign_canonical_payload(
            &seed,
            "0.3.0",
            "arm64",
            "Meowoo-0.3.0-macos-arm64.zip",
            data.len() as u64,
            &sha,
        );

        let cur = AppVersion::new(0, 2, 0);
        let ok = verify_archive_bytes(
            data,
            &ArchiveExpectation {
                current_version: &cur,
                expected_version: "0.3.0",
                expected_arch: "arm64",
                expected_asset_name: "Meowoo-0.3.0-macos-arm64.zip",
                expected_size: data.len() as u64,
                expected_sha256: &sha,
                signature_b64: &sig,
                public_key_b64: &pk_b64,
            },
        )
        .expect("valid archive should pass");
        assert_eq!(ok.version, AppVersion::new(0, 3, 0));

        // Tampered bytes rejected
        let mut tampered = data.to_vec();
        tampered[0] ^= 0xff;
        assert!(matches!(
            verify_archive_bytes(
                &tampered,
                &ArchiveExpectation {
                    current_version: &cur,
                    expected_version: "0.3.0",
                    expected_arch: "arm64",
                    expected_asset_name: "Meowoo-0.3.0-macos-arm64.zip",
                    expected_size: data.len() as u64,
                    expected_sha256: &sha,
                    signature_b64: &sig,
                    public_key_b64: &pk_b64,
                },
            ),
            Err(VerifyError::Sha256Mismatch)
        ));

        // Wrong public key rejected
        let other_pk = BASE64.encode(
            SigningKey::from_bytes(&[9u8; 32])
                .verifying_key()
                .to_bytes(),
        );
        assert!(matches!(
            verify_archive_bytes(
                data,
                &ArchiveExpectation {
                    current_version: &cur,
                    expected_version: "0.3.0",
                    expected_arch: "arm64",
                    expected_asset_name: "Meowoo-0.3.0-macos-arm64.zip",
                    expected_size: data.len() as u64,
                    expected_sha256: &sha,
                    signature_b64: &sig,
                    public_key_b64: &other_pk,
                },
            ),
            Err(VerifyError::SignatureVerificationFailed)
        ));

        // Downgrade / same-version replay rejected
        let newer_cur = AppVersion::new(0, 3, 0);
        assert!(matches!(
            verify_archive_bytes(
                data,
                &ArchiveExpectation {
                    current_version: &newer_cur,
                    expected_version: "0.3.0",
                    expected_arch: "arm64",
                    expected_asset_name: "Meowoo-0.3.0-macos-arm64.zip",
                    expected_size: data.len() as u64,
                    expected_sha256: &sha,
                    signature_b64: &sig,
                    public_key_b64: &pk_b64,
                },
            ),
            Err(VerifyError::NotNewerVersion { .. })
        ));
    }

    #[test]
    fn public_key_parser_accepts_raw_spki_and_pem_and_rejects_malformed() {
        let (seed, raw_b64) = test_keypair();
        let expected_vk = SigningKey::from_bytes(&seed).verifying_key();

        let mut spki_der = Vec::with_capacity(44);
        spki_der.extend_from_slice(&ED25519_SPKI_PREFIX);
        spki_der.extend_from_slice(expected_vk.as_bytes());
        let spki_b64 = BASE64.encode(&spki_der);
        let spki_wrapped = format!("  {}\n  {}\n", &spki_b64[..20], &spki_b64[20..]);
        let pem = format!(
            "-----BEGIN PUBLIC KEY-----\n{}\n{}\n-----END PUBLIC KEY-----\n",
            &spki_b64[..32],
            &spki_b64[32..]
        );

        assert_eq!(parse_verifying_key_base64(&raw_b64).unwrap(), expected_vk);
        assert_eq!(
            parse_verifying_key_base64(&format!(" {raw_b64}\n ")).unwrap(),
            expected_vk
        );
        assert_eq!(parse_verifying_key_base64(&spki_b64).unwrap(), expected_vk);
        assert_eq!(
            parse_verifying_key_base64(&spki_wrapped).unwrap(),
            expected_vk
        );
        assert_eq!(parse_verifying_key_base64(&pem).unwrap(), expected_vk);

        assert!(matches!(
            parse_verifying_key_base64(""),
            Err(VerifyError::InvalidPublicKey)
        ));
        assert!(matches!(
            parse_verifying_key_base64("not-a-valid-key!!!"),
            Err(VerifyError::InvalidPublicKey)
        ));
        let bad_pem =
            format!("-----BEGIN PRIVATE KEY-----\n{spki_b64}\n-----END PRIVATE KEY-----\n");
        assert!(matches!(
            parse_verifying_key_base64(&bad_pem),
            Err(VerifyError::InvalidPublicKey)
        ));
        let mut bad_spki = spki_der;
        bad_spki[8] ^= 0xff;
        assert!(matches!(
            parse_verifying_key_base64(&BASE64.encode(&bad_spki)),
            Err(VerifyError::InvalidPublicKey)
        ));
    }

    #[test]
    fn codesign_verify_args_cover_skip_strict_and_requirement() {
        let bundle = Path::new("/Applications/Meowoo.app");
        assert!(build_codesign_verify_args(bundle, &BundleCodeSignPolicy::Skip).is_none());
        assert_eq!(
            build_codesign_verify_args(bundle, &BundleCodeSignPolicy::StrictBundle),
            Some(vec![
                OsString::from("--verify"),
                OsString::from("--deep"),
                OsString::from("--strict"),
                OsString::from("-R"),
                OsString::from("=identifier \"app.meowoo\""),
                OsString::from("/Applications/Meowoo.app"),
            ])
        );
        let req = "anchor apple generic and identifier \"app.meowoo\"";
        let expected_inline = format!("={req}");
        assert_eq!(
            build_codesign_verify_args(bundle, &BundleCodeSignPolicy::Requirement(req.into())),
            Some(vec![
                OsString::from("--verify"),
                OsString::from("--deep"),
                OsString::from("--strict"),
                OsString::from("-R"),
                OsString::from(&expected_inline),
                OsString::from("/Applications/Meowoo.app"),
            ])
        );
        assert_eq!(
            build_codesign_verify_args(
                bundle,
                &BundleCodeSignPolicy::Requirement(format!("  {expected_inline}  "))
            ),
            Some(vec![
                OsString::from("--verify"),
                OsString::from("--deep"),
                OsString::from("--strict"),
                OsString::from("-R"),
                OsString::from(&expected_inline),
                OsString::from("/Applications/Meowoo.app"),
            ])
        );
    }

    #[test]
    fn pre_extraction_zip_inspection_rejects_traversal_bombs_and_escaping_symlinks_but_allows_internal_links()
     {
        let tmp = tempfile::tempdir().unwrap();

        let ok_zip = tmp.path().join("ok.zip");
        fs::write(
            &ok_zip,
            build_synthetic_zip(&[
                ("Meowoo.app/Contents/Info.plist", b"plist", 0o100_644, None),
                (
                    "Meowoo.app/Contents/Frameworks/Foo.framework/Versions/A/Foo",
                    b"bin",
                    0o100_755,
                    None,
                ),
                (
                    "Meowoo.app/Contents/Frameworks/Foo.framework/Versions/Current",
                    b"A",
                    0o120_755,
                    None,
                ),
                (
                    "__MACOSX/Meowoo.app/Contents/._Info.plist",
                    b"meta",
                    0o100_644,
                    None,
                ),
            ]),
        )
        .unwrap();
        inspect_zip_archive_safety(&ok_zip).expect("valid internal symlink ZIP must pass");

        let traversal_zip = tmp.path().join("traversal.zip");
        fs::write(
            &traversal_zip,
            build_synthetic_zip(&[("Meowoo.app/../evil.txt", b"x", 0o100_644, None)]),
        )
        .unwrap();
        assert!(matches!(
            inspect_zip_archive_safety(&traversal_zip),
            Err(VerifyError::InvalidBundleStructure(_))
        ));

        let abs_zip = tmp.path().join("abs.zip");
        fs::write(
            &abs_zip,
            build_synthetic_zip(&[("/etc/evil.txt", b"x", 0o100_644, None)]),
        )
        .unwrap();
        assert!(matches!(
            inspect_zip_archive_safety(&abs_zip),
            Err(VerifyError::InvalidBundleStructure(_))
        ));

        let escape_link_zip = tmp.path().join("escape-link.zip");
        fs::write(
            &escape_link_zip,
            build_synthetic_zip(&[(
                "Meowoo.app/Contents/Resources/escape",
                b"../../../etc/passwd",
                0o120_755,
                None,
            )]),
        )
        .unwrap();
        assert!(matches!(
            inspect_zip_archive_safety(&escape_link_zip),
            Err(VerifyError::InvalidBundleStructure(_))
        ));

        let abs_link_zip = tmp.path().join("abs-link.zip");
        fs::write(
            &abs_link_zip,
            build_synthetic_zip(&[(
                "Meowoo.app/Contents/Resources/abs",
                b"/etc/passwd",
                0o120_755,
                None,
            )]),
        )
        .unwrap();
        assert!(matches!(
            inspect_zip_archive_safety(&abs_link_zip),
            Err(VerifyError::InvalidBundleStructure(_))
        ));

        let bomb_zip = tmp.path().join("bomb.zip");
        fs::write(
            &bomb_zip,
            build_synthetic_zip(&[(
                "Meowoo.app/Contents/Resources/bomb.bin",
                b"tiny",
                0o100_644,
                Some(600 * 1024 * 1024),
            )]),
        )
        .unwrap();
        assert!(matches!(
            inspect_zip_archive_safety(&bomb_zip),
            Err(VerifyError::InvalidBundleStructure(_))
        ));
    }

    #[test]
    fn recursive_bundle_validation_allows_internal_framework_symlink_and_rejects_deep_escape() {
        let tmp = tempfile::tempdir().unwrap();
        let app = write_minimal_bundle(tmp.path(), "0.3.0");

        let fw_versions = app.join("Contents/Frameworks/Foo.framework/Versions");
        fs::create_dir_all(fw_versions.join("A")).unwrap();
        fs::write(fw_versions.join("A/Foo"), b"lib").unwrap();
        symlink("A", fw_versions.join("Current")).unwrap();

        validate_unpacked_bundle(&app, "0.3.0", &BundleCodeSignPolicy::Skip)
            .expect("legitimate internal framework symlink must pass");

        let deep_dir = app.join("Contents/Resources/nested/dir");
        fs::create_dir_all(&deep_dir).unwrap();
        symlink("../../../../../etc/hosts", deep_dir.join("escape")).unwrap();
        assert!(matches!(
            validate_unpacked_bundle(&app, "0.3.0", &BundleCodeSignPolicy::Skip),
            Err(VerifyError::InvalidBundleStructure(_))
        ));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn strict_bundle_codesign_accepts_app_meowoo_and_rejects_mismatched_identifier() {
        let tmp = tempfile::tempdir().unwrap();
        let app = write_minimal_bundle(tmp.path(), "0.3.0");
        let exe = app.join("Contents/MacOS/meowoo");
        fs::copy("/usr/bin/true", &exe).unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();

        let sign_ok = Command::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-"])
            .arg(&app)
            .output()
            .unwrap();
        assert!(sign_ok.status.success());
        verify_bundle_codesign(&app, &BundleCodeSignPolicy::StrictBundle)
            .expect("ad-hoc signed app.meowoo bundle must satisfy StrictBundle");

        let sign_spoof = Command::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-", "--identifier", "com.evil.spoof"])
            .arg(&app)
            .output()
            .unwrap();
        assert!(sign_spoof.status.success());
        assert!(matches!(
            verify_bundle_codesign(&app, &BundleCodeSignPolicy::StrictBundle),
            Err(VerifyError::CodeSignFailed(_))
        ));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn verify_and_unpack_app_bundle_verifies_extracts_and_removes_private_archive_copy() {
        let tmp = tempfile::tempdir().unwrap();
        let build_dir = tmp.path().join("build");
        let unpack_dir = tmp.path().join("unpack");
        fs::create_dir_all(&build_dir).unwrap();
        let app = write_minimal_bundle(&build_dir, "0.3.0");

        let zip_path = tmp.path().join("Meowoo-0.3.0-macos-arm64.zip");
        let status = Command::new("/usr/bin/ditto")
            .args(["-c", "-k", "--sequesterRsrc", "--keepParent"])
            .arg(&app)
            .arg(&zip_path)
            .status()
            .unwrap();
        assert!(status.success());

        let zip_bytes = fs::read(&zip_path).unwrap();
        let sha = hex::encode(Sha256::digest(&zip_bytes));
        let (seed, pk_b64) = test_keypair();
        let sig = sign_canonical_payload(
            &seed,
            "0.3.0",
            "arm64",
            "Meowoo-0.3.0-macos-arm64.zip",
            zip_bytes.len() as u64,
            &sha,
        );
        let cur = AppVersion::new(0, 2, 0);
        let (digest, unpacked_app) = verify_and_unpack_app_bundle(
            &zip_path,
            &ArchiveExpectation {
                current_version: &cur,
                expected_version: "0.3.0",
                expected_arch: "arm64",
                expected_asset_name: "Meowoo-0.3.0-macos-arm64.zip",
                expected_size: zip_bytes.len() as u64,
                expected_sha256: &sha,
                signature_b64: &sig,
                public_key_b64: &pk_b64,
            },
            &unpack_dir,
            &BundleCodeSignPolicy::Skip,
        )
        .expect("verify_and_unpack_app_bundle succeeds");
        assert_eq!(digest.version, AppVersion::new(0, 3, 0));
        assert!(unpacked_app.is_dir());
        assert!(
            !unpacked_app.parent().unwrap().join(".archive.zip").exists(),
            "private .archive.zip copy must be deleted after extraction"
        );
    }
}
