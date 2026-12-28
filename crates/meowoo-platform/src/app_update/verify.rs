//! Offline Ed25519 signature verification, SHA-256 archive checking, pre-extraction ZIP
//! central-directory safety inspection, safe `ditto` unpacking, recursive symlink validation,
//! `Info.plist` metadata validation, and `codesign --verify` policy hook.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::{FileExt as _, PermissionsExt as _};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use ed25519_dalek::{Signature, Signer as _, SigningKey, VerifyingKey};
use meowoo_model::AppVersion;
use sha2::{Digest as _, Sha256};
use thiserror::Error;

use super::manifest::expected_asset_name;
use super::{EXPECTED_BUNDLE_EXECUTABLE, EXPECTED_BUNDLE_IDENTIFIER};
use crate::util::{self, checked_stdout, open_regular_file, run_command_with_timeout};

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

type VerifyResult<T> = Result<T, VerifyError>;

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

fn invalid_bundle(message: impl Into<String>) -> VerifyError {
    VerifyError::InvalidBundleStructure(message.into())
}

fn require_bundle(valid: bool, message: impl std::fmt::Display) -> VerifyResult<()> {
    valid
        .then_some(())
        .ok_or_else(|| invalid_bundle(message.to_string()))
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
pub fn parse_verifying_key_base64(input: &str) -> VerifyResult<VerifyingKey> {
    use VerifyError::InvalidPublicKey;
    let trimmed = input.trim();
    let pem = trimmed.contains("-----BEGIN");
    let mut body = if pem {
        let mut lines = trimmed
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty());
        if lines.next() != Some(PEM_PUBLIC_KEY_BEGIN)
            || lines.next_back() != Some(PEM_PUBLIC_KEY_END)
        {
            return Err(InvalidPublicKey);
        }
        lines.collect::<String>()
    } else {
        trimmed.to_owned()
    };
    body.retain(|c| !c.is_ascii_whitespace());
    let decoded = BASE64.decode(body).map_err(|_| InvalidPublicKey)?;
    let raw = if !pem && decoded.len() == 32 {
        &decoded[..]
    } else {
        decoded
            .strip_prefix(&ED25519_SPKI_PREFIX)
            .ok_or(InvalidPublicKey)?
    };
    VerifyingKey::from_bytes(raw.try_into().map_err(|_| InvalidPublicKey)?)
        .map_err(|_| InvalidPublicKey)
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

pub(crate) fn parse_signature_base64(signature_b64: &str) -> VerifyResult<Signature> {
    let mut bytes = [0; Signature::BYTE_SIZE];
    let len = BASE64
        .decode_slice(signature_b64.trim(), &mut bytes)
        .map_err(|_| VerifyError::InvalidSignatureEncoding)?;
    Signature::from_slice(&bytes[..len]).map_err(|_| VerifyError::InvalidSignatureEncoding)
}

pub(crate) fn verify_canonical_signature(
    version: &str,
    arch: &str,
    asset_name: &str,
    size: u64,
    sha256_hex: &str,
    signature_b64: &str,
    public_key_b64: &str,
) -> VerifyResult<()> {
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
) -> VerifyResult<VerifiedArchiveDigest> {
    let version = expectation.expected_version;
    let target_version: AppVersion = version
        .parse()
        .map_err(|_| VerifyError::InvalidVersion(version.into()))?;
    if target_version <= *expectation.current_version {
        return Err(VerifyError::NotNewerVersion {
            current: expectation.current_version.to_string(),
            target: target_version.to_string(),
        });
    }

    let required_asset = expected_asset_name(version, expectation.expected_arch);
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

    if !actual_sha256.eq_ignore_ascii_case(expectation.expected_sha256) {
        return Err(VerifyError::Sha256Mismatch);
    }

    verify_canonical_signature(
        version,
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
) -> VerifyResult<VerifiedArchiveDigest> {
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
) -> VerifyResult<VerifiedArchiveDigest> {
    let mut file = open_archive(archive_path, "安装包路径不是普通文件")?;
    let (size, sha256) = crate::util::sha256_file(&mut file)?;
    verify_computed_digest(size, sha256, expectation)
}

fn open_archive(path: &Path, invalid: &str) -> VerifyResult<File> {
    open_regular_file(path).map_err(|err| match err.kind() {
        io::ErrorKind::InvalidInput => invalid_bundle(invalid),
        _ => VerifyError::Io(err),
    })
}

/// Builds the exact `/usr/bin/codesign` CLI arguments for `policy`.
#[must_use]
pub fn build_codesign_verify_args(
    app_bundle: &Path,
    policy: &BundleCodeSignPolicy,
) -> Option<Vec<OsString>> {
    let requirement = match policy {
        BundleCodeSignPolicy::Skip => return None,
        BundleCodeSignPolicy::StrictBundle => {
            format!("=identifier \"{EXPECTED_BUNDLE_IDENTIFIER}\"")
        }
        BundleCodeSignPolicy::Requirement(req) => {
            let trimmed = req.trim();
            let requirement = trimmed.strip_prefix('=').unwrap_or(trimmed);
            format!("={requirement}")
        }
    };
    Some(vec![
        "--verify".into(),
        "--deep".into(),
        "--strict".into(),
        "-R".into(),
        requirement.into(),
        app_bundle.into(),
    ])
}

/// Executes `/usr/bin/codesign` when required by `policy`.
///
/// # Errors
/// Returns [`VerifyError::CodeSignFailed`] if `codesign` rejects the bundle or fails to run.
pub fn verify_bundle_codesign(
    app_bundle: &Path,
    policy: &BundleCodeSignPolicy,
) -> VerifyResult<()> {
    let Some(args) = build_codesign_verify_args(app_bundle, policy) else {
        return Ok(());
    };
    let mut verify = Command::new("/usr/bin/codesign");
    let out = run_command_with_timeout(verify.args(args), None, CODESIGN_TIMEOUT)?;
    checked_stdout(out, "codesign exited with")
        .map(drop)
        .map_err(VerifyError::CodeSignFailed)
}

/// Inspects a ZIP archive's Central Directory before extraction to reject path traversal,
/// absolute paths, out-of-bundle symlinks, special files, entry floods, and Zip Bombs.
///
/// # Errors
/// Returns [`VerifyError::InvalidBundleStructure`] or [`VerifyError::Io`] on any unsafe or invalid ZIP.
pub fn inspect_zip_archive_safety(zip_path: &Path) -> VerifyResult<()> {
    inspect_zip_reader_safety(&open_archive(zip_path, "压缩包路径不是普通文件")?)
}

fn read_u16_le(buf: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes(*buf.get(offset..)?.first_chunk()?))
}

fn read_u32_le(buf: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(*buf.get(offset..)?.first_chunk()?))
}

fn read_u64_le(buf: &[u8], offset: usize) -> Option<u64> {
    Some(u64::from_le_bytes(*buf.get(offset..)?.first_chunk()?))
}

fn zip_range(offset: u64, size: u64, limit: u64, error: &str) -> VerifyResult<u64> {
    offset
        .checked_add(size)
        .filter(|end| *end <= limit)
        .ok_or_else(|| invalid_bundle(error))
}

fn zip_header<const N: usize>(
    file: &File,
    offset: u64,
    signature: [u8; 4],
    invalid: &str,
) -> VerifyResult<[u8; N]> {
    let mut bytes = [0; N];
    file.read_exact_at(&mut bytes, offset)?;
    require_bundle(bytes.starts_with(&signature), invalid)?;
    Ok(bytes)
}

fn locate_zip_central_directory(file: &File, file_len: u64) -> VerifyResult<(u64, u64, u64)> {
    require_bundle(file_len >= 22, "压缩包不是有效的 ZIP 文件")?;
    let limit = file_len.min(22 + u64::from(u16::MAX));
    // Most archives fit the EOCD and comment in the last page. Retry the full legal window once.
    let mut len = limit.min(4096);
    let (eocd_offset, eocd) = 'search: loop {
        let mut tail = vec![0; len as usize];
        file.read_exact_at(&mut tail, file_len - len)?;
        let records = tail.array_windows::<22>().rev().enumerate();
        for (comment, record) in records {
            if record.starts_with(&ZIP_EOCD_SIG)
                && read_u16_le(record, 20).map(usize::from) == Some(comment)
            {
                break 'search (file_len - 22 - comment as u64, *record);
            }
        }
        require_bundle(len < limit, "ZIP 缺少中央目录结束记录")?;
        len = limit;
    };
    let short = |at| read_u16_le(&eocd, at).unwrap_or_default();
    let counts = [short(8), short(10)];
    let size = read_u32_le(&eocd, 12).unwrap_or_default();
    let offset = read_u32_le(&eocd, 16).unwrap_or_default();
    let split = "不支持分卷 ZIP 压缩包";
    let disks = [short(4), short(6)];
    require_bundle(disks.iter().all(|d| matches!(*d, 0 | u16::MAX)), split)?;
    if disks == [0, 0] && !counts.contains(&u16::MAX) && ![size, offset].contains(&u32::MAX) {
        require_bundle(counts[0] == counts[1], split)?;
        return Ok((counts[1].into(), size.into(), offset.into()));
    }
    let locator_offset = eocd_offset
        .checked_sub(20)
        .ok_or_else(|| invalid_bundle("ZIP64 定位记录缺失"))?;
    let locator = zip_header::<20>(
        file,
        locator_offset,
        ZIP64_LOCATOR_SIG,
        "ZIP64 定位记录签名无效",
    )?;
    require_bundle(
        locator[4..8] == [0; 4] && read_u32_le(&locator, 16) == Some(1),
        split,
    )?;
    let offset = read_u64_le(&locator, 8).unwrap_or(u64::MAX);
    zip_range(offset, 56, locator_offset, "ZIP64 中央目录偏移越界")?;
    let record = zip_header::<56>(file, offset, ZIP64_EOCD_SIG, "ZIP64 中央目录记录签名无效")?;
    let field = |offset| read_u64_le(&record, offset).unwrap_or_default();
    require_bundle(
        (44..=locator_offset - offset - 12).contains(&field(4)),
        "ZIP64 中央目录记录长度无效",
    )?;
    require_bundle(record[16..24] == [0; 8] && field(24) == field(32), split)?;
    Ok((field(32), field(40), field(48)))
}

fn zip64_field(mut extra: &[u8]) -> VerifyResult<&[u8]> {
    while let Some(header) = extra.split_off(..4) {
        let size = u16::from_le_bytes([header[2], header[3]]);
        let field = extra
            .split_off(..usize::from(size))
            .ok_or_else(|| invalid_bundle("ZIP 扩展字段越界"))?;
        if header[..2] == [1, 0] {
            return Ok(field);
        }
    }
    Err(invalid_bundle("ZIP64 扩展字段缺失"))
}

fn parse_zip64_extra(extra: &[u8], mut fields: [u64; 3], disk: u16) -> VerifyResult<[u64; 3]> {
    let sentinel = u64::from(u32::MAX);
    let mut disk = u32::from(disk);
    if disk == u32::from(u16::MAX) || fields.contains(&sentinel) {
        let mut field = zip64_field(extra)?;
        let errors = [
            "ZIP64 解压大小缺失",
            "ZIP64 压缩大小缺失",
            "ZIP64 本地头偏移缺失",
        ];
        for (value, missing) in fields.iter_mut().zip(errors) {
            if *value == sentinel {
                *value = read_u64_le(field, 0).ok_or_else(|| invalid_bundle(missing))?;
                field = &field[8..];
            }
        }
        if disk == u32::from(u16::MAX) {
            disk = read_u32_le(field, 0).ok_or_else(|| invalid_bundle("ZIP64 起始卷号缺失"))?;
        }
    }
    require_bundle(disk == 0, "不支持分卷 ZIP 压缩包")?;
    Ok(fields)
}

fn zip_entry_parent_depth(name: &str) -> VerifyResult<Option<usize>> {
    if name.is_empty() || name.contains(['\0', '\\']) || name.starts_with('/') {
        return Err(invalid_bundle(format!("ZIP 包含非法路径条目: {name}")));
    }
    let parts = name.trim_end_matches('/').split('/');
    let root = parts.clone().next().unwrap_or_default();
    require_bundle(!root.is_empty(), "ZIP 包含空目录条目")?;
    let mut depth = 0usize;
    for seg in parts {
        if matches!(seg, "" | "." | "..") || seg.contains(':') {
            return Err(invalid_bundle(format!("ZIP 包含路径遍历或非法段: {name}")));
        }
        depth += 1;
    }
    match root {
        "Meowoo.app" => Ok(depth.checked_sub(2)),
        "__MACOSX" => Ok(None),
        _ => Err(invalid_bundle(format!(
            "ZIP 包含应用包之外的顶层条目: {name}"
        ))),
    }
}

fn validate_relative_symlink_within_bundle(mut depth: usize, target: &str) -> VerifyResult<()> {
    if target.is_empty() || target.contains(['\0', '\\']) || target.starts_with('/') {
        return Err(invalid_bundle(format!(
            "检测到越界或绝对符号链接目标: {target}"
        )));
    }
    for comp in Path::new(target).components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(_) => depth = depth.saturating_add(1),
            Component::ParentDir => {
                depth = depth
                    .checked_sub(1)
                    .ok_or_else(|| invalid_bundle(format!("符号链接逃逸应用包根目录: {target}")))?
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(invalid_bundle(format!("符号链接指向绝对路径: {target}")));
            }
        }
    }
    Ok(())
}

fn inspect_zip_reader_safety(file: &File) -> VerifyResult<()> {
    let file_len = file.metadata()?.len();
    let (entries, size, offset) = locate_zip_central_directory(file, file_len)?;
    require_bundle(
        (1..=MAX_ZIP_ENTRIES).contains(&entries),
        format_args!("ZIP 条目数量异常: {entries}"),
    )?;
    require_bundle(
        size <= MAX_ZIP_CENTRAL_DIR_BYTES,
        "ZIP 中央目录体积超过安全上限",
    )?;
    zip_range(offset, size, file_len, "ZIP 中央目录偏移越界")?;
    let mut cd_buf = vec![0; size as usize];
    file.read_exact_at(&mut cd_buf, offset)?;

    let mut directory = cd_buf.as_slice();
    let mut total_uncompressed: u64 = 0;

    for _ in 0..entries {
        let bad_header = "ZIP 中央目录头损坏";
        let header = directory
            .split_off(..46)
            .ok_or_else(|| invalid_bundle(bad_header))?;
        require_bundle(header.starts_with(&ZIP_CD_HEADER_SIG), bad_header)?;
        let mut take = |len: u16| {
            directory
                .split_off(..usize::from(len))
                .ok_or_else(|| invalid_bundle("ZIP 中央目录条目越界"))
        };
        let short = |offset| read_u16_le(header, offset).unwrap_or_default();
        let long = |offset| read_u32_le(header, offset).unwrap_or_default();
        let name = take(short(28))?;
        let extra = take(short(30))?;
        take(short(32))?;
        let fields = [long(24), long(20), long(42)];
        let [uncompressed_size, compressed_size, local_offset] =
            parse_zip64_extra(extra, fields.map(u64::from), short(34))?;
        let name = std::str::from_utf8(name)
            .map_err(|_| invalid_bundle("ZIP 条目文件名不是有效 UTF-8"))?;
        let parent_depth = zip_entry_parent_depth(name)?;

        total_uncompressed = total_uncompressed
            .checked_add(uncompressed_size)
            .ok_or_else(|| invalid_bundle("ZIP 解压总大小溢出安全上限"))?;
        require_bundle(
            total_uncompressed <= MAX_UNCOMPRESSED_ARCHIVE_BYTES,
            format_args!("ZIP 解压总大小超过安全上限 ({MAX_UNCOMPRESSED_ARCHIVE_BYTES} 字节)"),
        )?;
        let unix_mode = match header[5] {
            3 | 19 => (long(38) >> 16) & 0o170_000,
            _ => 0,
        };
        match unix_mode {
            0 | 0o040_000 | 0o100_000 => {
                // A streaming writer can use ZIP64 only in the local header.
                local_data_offset(file, offset, local_offset)?;
            }
            0o120_000 => {
                let depth = parent_depth
                    .ok_or_else(|| invalid_bundle(format!("ZIP 含有非法位置的符号链接: {name}")))?;
                let largest = compressed_size.max(uncompressed_size);
                if short(10) != 0 || largest > MAX_SYMLINK_TARGET_BYTES {
                    return Err(invalid_bundle(format!("ZIP 符号链接条目格式异常: {name}")));
                }
                let len = uncompressed_size as usize;
                let target = read_stored_local_entry(file, offset, local_offset, len)?;
                validate_relative_symlink_within_bundle(depth, &target)?;
            }
            _ => {
                return Err(invalid_bundle(format!(
                    "ZIP 包含不允许的特殊文件类型: {name}"
                )));
            }
        }
    }

    Ok(())
}

fn local_data_offset(file: &File, file_len: u64, local_offset: u64) -> VerifyResult<u64> {
    let header_end = zip_range(local_offset, 30, file_len, "ZIP 本地文件头偏移越界")?;
    let header = zip_header::<30>(
        file,
        local_offset,
        ZIP_LOCAL_HEADER_SIG,
        "ZIP 本地文件头签名无效",
    )?;
    let length = |offset| u64::from(read_u16_le(&header, offset).unwrap_or_default());
    let data_offset = header_end
        .checked_add(length(26) + length(28))
        .ok_or_else(|| invalid_bundle("ZIP 本地数据偏移溢出"))?;
    require_bundle(data_offset <= file_len, "ZIP 本地文件头越界")?;
    if header[18..22] == [0xff; 4] || header[22..26] == [0xff; 4] {
        let mut extra = vec![0; length(28) as usize];
        file.read_exact_at(&mut extra, header_end + length(26))?;
        require_bundle(
            zip64_field(&extra)?.len() >= 16,
            "ZIP64 本地文件头大小字段缺失",
        )?;
    }
    Ok(data_offset)
}

fn read_stored_local_entry(
    file: &File,
    file_len: u64,
    local_offset: u64,
    expected_len: usize,
) -> VerifyResult<String> {
    let data_offset = local_data_offset(file, file_len, local_offset)?;
    let len = expected_len as u64;
    zip_range(data_offset, len, file_len, "ZIP 符号链接数据区越界")?;
    let mut target_bytes = vec![0u8; expected_len];
    file.read_exact_at(&mut target_bytes, data_offset)?;
    String::from_utf8(target_bytes).map_err(|_| invalid_bundle("ZIP 符号链接目标不是有效 UTF-8"))
}

fn copy_archive_into_private_dir(zip_path: &Path, extract_dir: &Path) -> VerifyResult<PathBuf> {
    let src = open_archive(zip_path, "安装包路径不是普通文件")?;
    let private_zip = extract_dir.join(".archive.zip");
    let mut dst = crate::util::exclusive_file_options(0o600).open(&private_zip)?;
    let mut bounded = src.take(MAX_UNCOMPRESSED_ARCHIVE_BYTES + 1);
    let copied = io::copy(&mut bounded, &mut dst)?;
    require_bundle(
        copied <= MAX_UNCOMPRESSED_ARCHIVE_BYTES,
        "安装包体积超过安全上限",
    )?;
    dst.flush()?;
    Ok(private_zip)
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
) -> VerifyResult<(VerifiedArchiveDigest, PathBuf)> {
    unpack_archive(
        archive_path,
        unpack_parent,
        expectation.expected_version,
        codesign_policy,
        |zip| verify_archive_file(zip, expectation),
    )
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
) -> VerifyResult<PathBuf> {
    let (_, app) = unpack_archive(
        zip_path,
        unpack_parent,
        expected_version,
        codesign_policy,
        |_| Ok(()),
    )?;
    Ok(app)
}

fn unpack_archive<T>(
    zip_path: &Path,
    unpack_parent: &Path,
    expected_version: &str,
    codesign_policy: &BundleCodeSignPolicy,
    verify: impl FnOnce(&Path) -> VerifyResult<T>,
) -> VerifyResult<(T, PathBuf)> {
    fs::create_dir_all(unpack_parent)?;
    let extract_dir = util::temp_path(unpack_parent, "unpacked");
    util::with_private_dir(&extract_dir, || {
        let zip = copy_archive_into_private_dir(zip_path, &extract_dir)?;
        let digest = verify(&zip)?;
        inspect_zip_archive_safety(&zip)?;
        let mut ditto = Command::new("/usr/bin/ditto");
        ditto.args(["-x", "-k"]).arg(&zip).arg(&extract_dir);
        let output = run_command_with_timeout(&mut ditto, None, DITTO_TIMEOUT)
            .map_err(|err| VerifyError::UnpackFailed(err.to_string()))?;
        let _ = fs::remove_file(zip);
        checked_stdout(output, "ditto exited with").map_err(VerifyError::UnpackFailed)?;
        let app = extract_dir.join("Meowoo.app");
        validate_unpacked_bundle(&app, expected_version, codesign_policy)?;
        Ok((digest, app))
    })
}

pub(crate) fn validate_bundle_tree(app_path: &Path) -> VerifyResult<()> {
    let canon_root = fs::canonicalize(app_path)?;
    let mut stack = vec![(app_path.to_path_buf(), 0)];
    let mut seen_entries: u64 = 0;
    let mut total_bytes: u64 = 0;

    while let Some((dir, depth)) = stack.pop() {
        require_bundle(depth <= MAX_BUNDLE_WALK_DEPTH, "应用包目录层级超过安全上限")?;
        for entry in fs::read_dir(&dir)? {
            let entry_path = entry?.path();
            seen_entries = seen_entries.saturating_add(1);
            require_bundle(
                seen_entries <= MAX_ZIP_ENTRIES,
                "解压产物文件数量超过安全上限",
            )?;

            let meta = fs::symlink_metadata(&entry_path)?;
            if meta.is_symlink() {
                let target = fs::read_link(&entry_path)?;
                let target_str = target
                    .to_str()
                    .ok_or_else(|| invalid_bundle("符号链接目标不是有效 UTF-8"))?;
                let rel = entry_path
                    .strip_prefix(app_path)
                    .map_err(|_| invalid_bundle("符号链接路径超出应用包范围"))?;
                require_bundle(!rel.as_os_str().is_empty(), "符号链接不能位于应用包根目录")?;
                let normal = rel
                    .components()
                    .all(|part| matches!(part, Component::Normal(_)));
                require_bundle(normal, "非法相对路径")?;
                let rel = rel
                    .to_str()
                    .ok_or_else(|| invalid_bundle("路径不是有效 UTF-8"))?;
                validate_relative_symlink_within_bundle(depth, target_str)?;
                match fs::canonicalize(&entry_path) {
                    Ok(target) => require_bundle(
                        target.starts_with(&canon_root),
                        format_args!("符号链接解析结果逃逸应用包根目录: {rel}"),
                    ),
                    Err(err) if err.kind() == io::ErrorKind::NotFound => require_bundle(
                        fs::canonicalize(&dir)?.starts_with(&canon_root),
                        "符号链接父目录超出应用包范围",
                    ),
                    Err(err) => Err(invalid_bundle(format!(
                        "无法解析应用包内符号链接 {rel}: {err}"
                    ))),
                }?;
            } else if meta.is_dir() {
                stack.push((entry_path, depth + 1));
            } else if meta.is_file() {
                total_bytes = total_bytes.saturating_add(meta.len());
                require_bundle(
                    total_bytes <= MAX_UNCOMPRESSED_ARCHIVE_BYTES,
                    "解压产物总大小超过安全上限",
                )?;
            } else {
                return Err(invalid_bundle(format!(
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
) -> VerifyResult<()> {
    let require = |path: &Path, kind: fn(&fs::Metadata) -> bool, label: &str| {
        let meta =
            fs::symlink_metadata(path).map_err(|e| invalid_bundle(format!("缺少 {label}: {e}")))?;
        require_bundle(kind(&meta), format_args!("{label} 类型错误或为符号链接"))?;
        Ok::<_, VerifyError>(meta)
    };
    let directory = fs::Metadata::is_dir;
    let file = fs::Metadata::is_file;
    require(app_path, directory, "Meowoo.app 根目录")?;
    validate_bundle_tree(app_path)?;
    let contents = app_path.join("Contents");
    require(&contents, directory, "Contents 目录")?;
    let plist_path = contents.join("Info.plist");
    require(&plist_path, file, "Contents/Info.plist 普通文件")?;
    let plist = read_plist_as_json(&plist_path)?;
    for (key, expected) in [
        ("CFBundleIdentifier", EXPECTED_BUNDLE_IDENTIFIER),
        ("CFBundleShortVersionString", expected_version),
        ("CFBundleExecutable", EXPECTED_BUNDLE_EXECUTABLE),
    ] {
        let actual = plist[key].as_str().unwrap_or_default();
        if actual != expected {
            return Err(VerifyError::InvalidInfoPlist(format!(
                "{key} 不匹配: 预期 {expected}，实际 {actual}"
            )));
        }
    }

    let macos = contents.join("MacOS");
    require(&macos, directory, "Contents/MacOS 目录")?;
    let executable = macos.join(EXPECTED_BUNDLE_EXECUTABLE);
    let label = format!("主可执行文件 {EXPECTED_BUNDLE_EXECUTABLE}");
    let exe_meta = require(&executable, file, &label)?;
    require_bundle(
        exe_meta.permissions().mode() & 0o111 != 0,
        "主可执行文件缺少执行权限",
    )?;
    verify_bundle_codesign(app_path, codesign_policy)
}

pub(crate) fn read_plist_as_json(plist_path: &Path) -> VerifyResult<serde_json::Value> {
    let mut convert = util::plist_json_command(plist_path);
    let output = run_command_with_timeout(&mut convert, None, PLUTIL_TIMEOUT)?;
    let json = checked_stdout(output, "").map_err(VerifyError::InvalidInfoPlist)?;
    serde_json::from_slice(&json).map_err(|e| VerifyError::InvalidInfoPlist(e.to_string()))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use std::io::Seek as _;
    use std::os::unix::fs::symlink;

    use super::*;

    #[test]
    fn mandatory_bundle_entries_cannot_be_redirected_even_to_valid_internal_copies() {
        for (relative, label) in [
            ("Contents", "Contents"),
            ("Contents/Info.plist", "Info.plist"),
            ("Contents/MacOS", "MacOS"),
            ("Contents/MacOS/meowoo", EXPECTED_BUNDLE_EXECUTABLE),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let app = write_minimal_bundle(tmp.path(), "0.3.0");
            let entry = app.join(relative);
            fs::rename(&entry, entry.with_file_name("original")).unwrap();
            symlink("original", &entry).unwrap();
            validate_bundle_tree(&app).unwrap();
            let err =
                validate_unpacked_bundle(&app, "0.3.0", &BundleCodeSignPolicy::Skip).unwrap_err();
            assert!(
                matches!(err, VerifyError::InvalidBundleStructure(ref msg) if msg.contains(label)),
                "{relative}: {err}"
            );
        }
    }

    #[test]
    fn stored_symlinks_bound_both_sizes_before_reading_the_target() {
        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join("link.zip");
        let max = MAX_SYMLINK_TARGET_BYTES as usize;
        for (stored, declared) in [(max, max), (max, max + 1), (max + 1, max)] {
            let link = vec![b'x'; stored];
            let zip =
                build_synthetic_zip(&[("Meowoo.app/link", &link, 0o120777, Some(declared as u32))]);
            fs::write(&archive, zip).unwrap();
            let result = inspect_zip_archive_safety(&archive);
            if stored == max && declared == max {
                result.unwrap();
            } else {
                assert!(
                    matches!(result, Err(VerifyError::InvalidBundleStructure(msg))
                    if msg == "ZIP 符号链接条目格式异常: Meowoo.app/link")
                );
            }
        }
    }

    #[test]
    fn signature_decoder_requires_exact_size_after_base64_decoding() {
        let len = Signature::BYTE_SIZE;
        for size in [0, len - 1, len, len + 1, 8192] {
            let encoded = BASE64.encode(vec![17; size]);
            let result = parse_signature_base64(&format!(" {encoded}\n"));
            if size == len {
                assert_eq!(result.unwrap().to_bytes(), [17; Signature::BYTE_SIZE]);
            } else {
                assert!(matches!(result, Err(VerifyError::InvalidSignatureEncoding)));
            }
        }
    }

    #[test]
    fn end_record_requires_the_exact_comment_length_and_ignores_false_signatures() {
        for len in [0, 1, 22, 4074, 4075, u16::MAX] {
            let mut record = [0u8; 22];
            record[..4].copy_from_slice(&ZIP_EOCD_SIG);
            record[20..].copy_from_slice(&len.to_le_bytes());
            let mut file = tempfile::tempfile().unwrap();
            file.write_all(&record).unwrap();
            let mut comment = vec![0; usize::from(len)];
            if let Some(fake) = comment.last_chunk_mut::<22>() {
                fake[..4].copy_from_slice(&ZIP_EOCD_SIG);
                fake[20] = 2;
            }
            file.write_all(&comment).unwrap();
            let size = file.stream_position().unwrap();
            assert_eq!(
                locate_zip_central_directory(&file, size).unwrap(),
                (0, 0, 0)
            );
            file.write_all(&[1]).unwrap();
            assert!(locate_zip_central_directory(&file, size + 1).is_err());
        }
    }

    #[test]
    fn zip_records_reject_bad_ranges_and_invalid_local_headers() {
        let tmp = tempfile::tempfile().unwrap();
        tmp.set_len(30).unwrap();
        let mut file = tmp;
        for (offset, size, error) in [
            (u64::MAX, 0, "ZIP 本地文件头偏移越界"),
            (1, 0, "ZIP 本地文件头偏移越界"),
            (0, 0, "ZIP 本地文件头签名无效"),
        ] {
            assert!(matches!(read_stored_local_entry(&file, 30, offset, size),
                Err(VerifyError::InvalidBundleStructure(msg)) if msg == error));
        }
        file.rewind().unwrap();
        file.write_all(&ZIP_LOCAL_HEADER_SIG).unwrap();
        assert!(matches!(read_stored_local_entry(&file, 30, 0, 1),
            Err(VerifyError::InvalidBundleStructure(msg)) if msg == "ZIP 符号链接数据区越界"));
    }

    #[test]
    fn zip64_directory_uses_full_width_fields_and_rejects_split_or_out_of_range_records() {
        let parse = |disk: u32, offset: u64| {
            let mut record = [0u8; 56];
            record[..4].copy_from_slice(&ZIP64_EOCD_SIG);
            record[4..12].copy_from_slice(&44u64.to_le_bytes());
            record[16..20].copy_from_slice(&disk.to_le_bytes());
            record[24..32].copy_from_slice(&65536u64.to_le_bytes());
            record[32..40].copy_from_slice(&65536u64.to_le_bytes());
            record[40..48].copy_from_slice(&(1u64 << 33).to_le_bytes());
            record[48..56].copy_from_slice(&(1u64 << 34).to_le_bytes());
            let mut locator = [0u8; 20];
            locator[..4].copy_from_slice(&ZIP64_LOCATOR_SIG);
            locator[8..16].copy_from_slice(&offset.to_le_bytes());
            locator[16..20].copy_from_slice(&1u32.to_le_bytes());
            let mut end = [0u8; 22];
            end[..4].copy_from_slice(&ZIP_EOCD_SIG);
            end[10..12].copy_from_slice(&u16::MAX.to_le_bytes());
            let mut file = tempfile::tempfile().unwrap();
            file.write_all(&record).unwrap();
            file.write_all(&locator).unwrap();
            file.write_all(&end).unwrap();
            let len = file.stream_position().unwrap();
            locate_zip_central_directory(&file, len)
        };
        assert_eq!(parse(0, 0).unwrap(), (65536, 1 << 33, 1 << 34));
        for (disk, offset, error) in [
            (1, 0, "不支持分卷 ZIP 压缩包"),
            (0, u64::MAX, "ZIP64 中央目录偏移越界"),
        ] {
            assert!(
                matches!(parse(disk, offset), Err(VerifyError::InvalidBundleStructure(msg)) if msg == error)
            );
        }
    }

    fn complete_zip64() -> Vec<u8> {
        let name = b"Meowoo.app/Contents/example";
        let mut zip = build_synthetic_zip(&[(
            std::str::from_utf8(name).unwrap(),
            b"123456789",
            0o100644,
            None,
        )]);
        zip.truncate(zip.len() - 22);
        let mut central = zip.split_off(30 + name.len() + 9);
        let crc = 0xcbf43926u32.to_le_bytes();
        zip[4] = 45;
        zip[14..18].copy_from_slice(&crc);
        zip[18..26].fill(0xff);
        zip[28] = 20;
        let data = zip.split_off(30 + name.len());
        zip.extend([1, 0, 16, 0]);
        zip.extend(9u64.to_le_bytes());
        zip.extend(9u64.to_le_bytes());
        zip.extend(data);
        let cd_start = zip.len() as u64;

        central[6] = 45;
        central[16..20].copy_from_slice(&crc);
        central[20..28].fill(0xff);
        central[30] = 32;
        central[34..36].fill(0xff);
        central[42..46].fill(0xff);
        central.extend([1, 0, 28, 0]);
        central.extend(9u64.to_le_bytes());
        central.extend(9u64.to_le_bytes());
        central.extend(0u64.to_le_bytes());
        central.extend(0u32.to_le_bytes());
        zip.extend(&central);

        let record = zip.len() as u64;
        zip.extend(ZIP64_EOCD_SIG);
        zip.extend(44u64.to_le_bytes());
        zip.extend([45, 3, 45, 0]);
        zip.extend([0; 8]);
        zip.extend(1u64.to_le_bytes());
        zip.extend(1u64.to_le_bytes());
        zip.extend((central.len() as u64).to_le_bytes());
        zip.extend(cd_start.to_le_bytes());
        zip.extend(ZIP64_LOCATOR_SIG);
        zip.extend(0u32.to_le_bytes());
        zip.extend(record.to_le_bytes());
        zip.extend(1u32.to_le_bytes());
        zip.extend(ZIP_EOCD_SIG);
        zip.extend([0xff; 16]);
        zip.extend([0; 2]);
        zip
    }

    #[test]
    fn complete_zip64_accepts_single_volume_and_requires_every_sentinel() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("archive.zip");
        let valid = complete_zip64();
        let inspect = |bytes: &[u8]| {
            fs::write(&path, bytes).unwrap();
            inspect_zip_archive_safety(&path)
        };
        inspect(&valid).unwrap();
        let record = valid.len() - 22 - 20 - 56;
        let central = read_u64_le(&valid, record + 48).unwrap() as usize;
        let extra = record - 32;
        let local_extra = 30 + usize::from(read_u16_le(&valid, 26).unwrap());
        let mut partial = valid.clone();
        partial[central + 34..central + 36].fill(0);
        partial[central + 42..central + 46].fill(0);
        partial[extra + 2] = 16;
        partial[extra + 20..record].fill(0);
        let end = partial.len() - 22;
        partial[end + 4..end + 8].fill(0);
        partial[end + 8..end + 12].copy_from_slice(&[1, 0, 1, 0]);
        inspect(&partial).unwrap();
        for (index, value) in [
            (local_extra, 2),
            (local_extra + 2, 15),
            (28, 0),
            (record + 56, 0),
            (extra, 2),
            (extra + 2, 7),
            (extra + 2, 15),
            (extra + 2, 23),
            (extra + 2, 27),
            (record - 4, 1),
            (record + 4, 43),
            (record + 56 + 4, 1),
            (record + 56 + 16, 2),
            (central + 34, 1),
        ] {
            let mut broken = valid.clone();
            broken[index] = value;
            assert!(
                inspect(&broken).is_err(),
                "accepted invalid byte at {index}"
            );
        }
        let mut local_only = valid[..extra].to_vec();
        local_only[central + 20..central + 28].copy_from_slice(&[9, 0, 0, 0, 9, 0, 0, 0]);
        local_only[central + 30..central + 36].fill(0);
        local_only[central + 42..central + 46].fill(0);
        local_only.extend(ZIP_EOCD_SIG);
        local_only.extend([0, 0, 0, 0, 1, 0, 1, 0]);
        local_only.extend(((extra - central) as u32).to_le_bytes());
        local_only.extend((central as u32).to_le_bytes());
        local_only.extend([0, 0]);
        inspect(&local_only).unwrap();
        local_only[local_extra + 2] = 8;
        assert!(inspect(&local_only).is_err());

        local_only[central + 6] = 20;
        assert!(inspect(&local_only).is_err());
        local_only[local_extra + 2] = 16;
        inspect(&local_only).unwrap();

        let mut classic = build_synthetic_zip(&[("Meowoo.app/x", b"", 0o100644, None)]);
        let end = classic.len() - 22;
        classic[end + 8..end + 10].fill(0xff);
        assert!(inspect(&classic).is_err());
    }

    #[test]
    fn zip64_requires_all_and_only_sentinel_fields_in_order() {
        let sentinel = u64::from(u32::MAX);
        let parse = |extra: &[u8]| {
            let [size, compressed, offset] = parse_zip64_extra(extra, [sentinel, 17, sentinel], 0)?;
            Ok::<_, VerifyError>((size, compressed, offset))
        };
        let mut extra = vec![7, 0, 1, 0, 0, 1, 0, 16, 0];
        extra.extend_from_slice(&23u64.to_le_bytes());
        extra.extend_from_slice(&45u64.to_le_bytes());
        assert_eq!(parse(&extra).unwrap(), (23, 17, 45));
        for end in 0..extra.len() {
            assert!(parse(&extra[..end]).is_err());
        }
        extra[7] = 8;
        assert!(parse(&extra).is_err());
    }

    #[test]
    fn only_app_children_can_host_symlinks_and_failed_unpack_leaves_no_private_copy() {
        for path in [
            "../Meowoo.app",
            "D:/Meowoo.app",
            "unrelated/../x",
            "Meowoo.app/a//b",
        ] {
            assert!(matches!(
                zip_entry_parent_depth(path),
                Err(VerifyError::InvalidBundleStructure(msg)) if msg == format!("ZIP 包含路径遍历或非法段: {path}")
            ));
        }
        assert_eq!(zip_entry_parent_depth("Meowoo.app").unwrap(), None);
        assert_eq!(zip_entry_parent_depth("__MACOSX/a").unwrap(), None);
        assert_eq!(zip_entry_parent_depth("Meowoo.app/a").unwrap(), Some(0));
        assert_eq!(zip_entry_parent_depth("Meowoo.app/a/b").unwrap(), Some(1));
        assert!(validate_relative_symlink_within_bundle(0, "../escape").is_err());
        assert!(validate_relative_symlink_within_bundle(1, "../sibling").is_ok());
        let tmp = tempfile::tempdir().unwrap();
        let zip = tmp.path().join("bad.zip");
        fs::write(&zip, b"invalid").unwrap();
        let out = tmp.path().join("out");
        assert!(
            unpack_and_verify_app_bundle(&zip, &out, "1.0.0", &BundleCodeSignPolicy::Skip).is_err()
        );
        assert_eq!(fs::read_dir(out).unwrap().count(), 0);
        assert_eq!(fs::read(zip).unwrap(), b"invalid");
    }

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
        for invalid in [
            format!("{PEM_PUBLIC_KEY_BEGIN}\n{raw_b64}\n{PEM_PUBLIC_KEY_END}"),
            format!("junk\n{pem}"),
            format!("{pem}\njunk"),
        ] {
            assert!(matches!(
                parse_verifying_key_base64(&invalid),
                Err(VerifyError::InvalidPublicKey)
            ));
        }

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
