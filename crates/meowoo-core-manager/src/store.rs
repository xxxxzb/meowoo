//! Versioned core binary store (`cores/<ver>/meow`), SHA-256 verification, safe archive unpacking,
//! atomic `current.json` pointer updates, rollback, and old-version pruning.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use flate2::read::GzDecoder;
use meowoo_model::{CompatibilityStatus, CoreVersion};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tar::{Archive, EntryType};
use thiserror::Error;

use crate::paths::{AppDirs, atomic_write_public};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CurrentCorePointer {
    pub version: String,
    pub sha256: String,
    pub previous: Option<String>,
}

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("invalid core version '{0}'")]
    InvalidVersion(String),
    #[error("core version {0} is below minimum supported version")]
    BelowMinimum(String),
    #[error("SHA-256 mismatch: expected {expected}, got {actual}")]
    ChecksumMismatch { expected: String, actual: String },
    #[error("archive entry rejected for security: {0}")]
    UnsafeArchiveEntry(String),
    #[error("archive did not contain a meow binary")]
    MissingBinaryInArchive,
    #[error("core binary not found at any resolution source")]
    NoCoreBinaryFound,
    #[error("no previous version available for rollback")]
    NoPreviousVersion,
    #[error("该内核已在使用中，无需重复安装")]
    AlreadyActive,
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Clone, Debug)]
pub struct CoreStore {
    dirs: AppDirs,
    bundled_binary: Option<PathBuf>,
}

impl CoreStore {
    #[must_use]
    pub fn new(dirs: AppDirs, bundled_binary: Option<PathBuf>) -> Self {
        Self {
            dirs,
            bundled_binary,
        }
    }

    pub fn read_pointer(&self) -> Result<Option<CurrentCorePointer>, StoreError> {
        if !self.dirs.current_json.exists() {
            return Ok(None);
        }
        let raw = fs::read_to_string(&self.dirs.current_json)?;
        Ok(Some(serde_json::from_str(&raw)?))
    }

    #[must_use]
    pub fn binary_path_for_version(&self, version: &str) -> PathBuf {
        let name = if cfg!(windows) { "meow.exe" } else { "meow" };
        self.dirs.cores_dir.join(sanitize_ver(version)).join(name)
    }

    #[must_use]
    pub fn archive_path_for_version(&self, version: &str, archive_name: &str) -> PathBuf {
        self.dirs
            .cores_dir
            .join(sanitize_ver(version))
            .join(archive_name)
    }

    /// Resolves the active core binary in priority order:
    /// `MEOWOO_CORE_BINARY` -> `MEOW_CORE_BINARY` (when unset/empty) -> `current.json` ->
    /// bundled binary -> `PATH` -> standard install paths.
    pub fn resolve_binary(&self) -> Result<PathBuf, StoreError> {
        if let Some(env_bin) = select_env_core_binary(
            std::env::var_os("MEOWOO_CORE_BINARY").as_deref(),
            std::env::var_os("MEOW_CORE_BINARY").as_deref(),
        ) {
            return Ok(env_bin);
        }
        if let Some(ptr) = self.read_pointer()? {
            let p = self.binary_path_for_version(&ptr.version);
            if p.is_file() {
                return Ok(p);
            }
        }
        if let Some(bundled) = &self.bundled_binary
            && bundled.is_file()
        {
            return Ok(bundled.clone());
        }
        if let Some(path_env) = std::env::var_os("PATH")
            && let Some(found) = find_in_path_list(&path_env, "meow")
        {
            return Ok(found);
        }
        for candidate in [
            "/opt/homebrew/bin/meow",
            "/usr/local/bin/meow",
            "/usr/bin/meow",
        ] {
            let p = PathBuf::from(candidate);
            if p.is_file() {
                return Ok(p);
            }
        }
        Err(StoreError::NoCoreBinaryFound)
    }

    /// Verifies SHA-256 of an archive BEFORE unpacking, rejects symlinks and path traversal,
    /// stores the original `.tar.gz` beside the extracted binary, and returns the binary path.
    pub fn stage_verified_archive(
        &self,
        version: &str,
        archive_name: &str,
        archive_bytes: &[u8],
        expected_sha256: &str,
    ) -> Result<PathBuf, StoreError> {
        match version.parse::<CoreVersion>() {
            Ok(parsed) => {
                if parsed.compatibility() == CompatibilityStatus::BelowMinimum {
                    return Err(StoreError::BelowMinimum(version.to_string()));
                }
            }
            // Alpha 通道使用滚动标签（如 `Prerelease-Alpha`），非 semver，仅要求目录名安全。
            Err(_) if is_safe_release_tag(version) => {}
            Err(_) => return Err(StoreError::InvalidVersion(version.to_string())),
        }

        let actual = compute_sha256_hex(archive_bytes);
        let expected_norm = expected_sha256.trim().to_ascii_lowercase();
        if actual != expected_norm {
            return Err(StoreError::ChecksumMismatch {
                expected: expected_norm,
                actual,
            });
        }

        let storage_version = storage_version(version, &actual);
        let bin_dst = self.binary_path_for_version(&storage_version);
        if let Some(current) = self.read_pointer()?
            && self.binary_path_for_version(&current.version) == bin_dst
            && bin_dst.is_file()
        {
            return Err(StoreError::AlreadyActive);
        }
        let ver_dir = self.dirs.cores_dir.join(sanitize_ver(&storage_version));
        fs::create_dir_all(&ver_dir)?;

        // Keep the original archive beside the unpacked binary for privileged helper verification.
        let safe_archive_name = Path::new(archive_name)
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| StoreError::UnsafeArchiveEntry(archive_name.to_string()))?;
        let archive_dst = ver_dir.join(safe_archive_name);
        fs::write(&archive_dst, archive_bytes)?;

        extract_meow_binary_safely(archive_bytes, &bin_dst)?;
        Ok(bin_dst)
    }

    /// Atomically switches `current.json` to `version`, recording the prior version as `previous`,
    /// and prunes older versions from `cores/` so only `current` and `previous` remain.
    pub fn commit_version(
        &self,
        version: &str,
        sha256: &str,
    ) -> Result<CurrentCorePointer, StoreError> {
        let sha256 = sha256.trim().to_ascii_lowercase();
        let version = storage_version(version, &sha256);
        let previous = match self.read_pointer()? {
            Some(current) if current.version == version => current.previous,
            current => current.map(|ptr| ptr.version),
        };
        let next = CurrentCorePointer {
            version,
            sha256,
            previous,
        };
        let bytes = serde_json::to_vec_pretty(&next)?;
        atomic_write_public(&self.dirs.current_json, &bytes)?;
        if let Err(err) = self.prune_old_versions(&next.version, next.previous.as_deref()) {
            tracing::warn!(error = %err, "failed to prune old core versions");
        }
        Ok(next)
    }

    /// Reverts `current.json` to its recorded `previous` version.
    pub fn rollback(&self) -> Result<PathBuf, StoreError> {
        let current = self.read_pointer()?.ok_or(StoreError::NoPreviousVersion)?;
        let prev = current.previous.ok_or(StoreError::NoPreviousVersion)?;
        let prev_bin = self.binary_path_for_version(&prev);
        if !prev_bin.is_file() {
            return Err(StoreError::NoPreviousVersion);
        }
        let next = CurrentCorePointer {
            version: prev,
            sha256: String::new(),
            previous: None,
        };
        let bytes = serde_json::to_vec_pretty(&next)?;
        atomic_write_public(&self.dirs.current_json, &bytes)?;
        Ok(prev_bin)
    }

    fn prune_old_versions(
        &self,
        keep_current: &str,
        keep_previous: Option<&str>,
    ) -> io::Result<()> {
        if !self.dirs.cores_dir.exists() {
            return Ok(());
        }
        let cur = sanitize_ver(keep_current);
        let prev = keep_previous.map(sanitize_ver);
        for entry in fs::read_dir(&self.dirs.cores_dir)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str == cur || prev.as_deref() == Some(name_str.as_ref()) {
                continue;
            }
            let _ = fs::remove_dir_all(entry.path());
        }
        Ok(())
    }
}

/// Computes lowercase hex SHA-256 over a byte slice.
#[must_use]
pub fn compute_sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// Computes lowercase hex SHA-256 of a regular file (rejecting symlinks via `symlink_metadata`).
pub fn compute_plain_file_sha256(path: &Path) -> Result<String, StoreError> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(StoreError::UnsafeArchiveEntry(format!(
            "refused non-regular file {}",
            path.display()
        )));
    }
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn storage_version(version: &str, digest: &str) -> String {
    if version.parse::<CoreVersion>().is_ok() {
        version.to_owned()
    } else {
        format!("{version}-{digest}")
    }
}

fn is_safe_release_tag(tag: &str) -> bool {
    !tag.is_empty()
        && !tag.starts_with('.')
        && !tag.contains("..")
        && tag
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

fn sanitize_ver(version: &str) -> String {
    version
        .trim()
        .trim_start_matches('v')
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn extract_meow_binary_safely(archive_bytes: &[u8], dest: &Path) -> Result<(), StoreError> {
    let gz = GzDecoder::new(archive_bytes);
    let mut archive = Archive::new(gz);
    let mut found_binary: Option<Vec<u8>> = None;

    for entry in archive.entries()? {
        let mut entry = entry?;
        let entry_type = entry.header().entry_type();
        let rel_path = entry.path()?.into_owned();

        // Reject absolute paths and `..` traversal in EVERY entry.
        for comp in rel_path.components() {
            match comp {
                Component::Normal(_) | Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(StoreError::UnsafeArchiveEntry(format!(
                        "path traversal in archive entry {}",
                        rel_path.display()
                    )));
                }
            }
        }

        // Reject symlinks, hardlinks, FIFOs, and device nodes unconditionally.
        match entry_type {
            EntryType::Regular | EntryType::Directory => {}
            other => {
                return Err(StoreError::UnsafeArchiveEntry(format!(
                    "disallowed entry type {:?} at {}",
                    other,
                    rel_path.display()
                )));
            }
        }

        if entry_type == EntryType::Regular
            && let Some(fname) = rel_path.file_name().and_then(|s| s.to_str())
            && (fname == "meow" || fname == "meow.exe")
        {
            let mut data = Vec::new();
            entry.read_to_end(&mut data)?;
            found_binary = Some(data);
        }
    }

    let bytes = found_binary.ok_or(StoreError::MissingBinaryInArchive)?;
    let tmp = dest.with_extension("staging");
    fs::write(&tmp, &bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755))?;
    }
    fs::rename(&tmp, dest)?;
    Ok(())
}

fn select_env_core_binary(
    meowoo_core_binary: Option<&OsStr>,
    meow_core_binary: Option<&OsStr>,
) -> Option<PathBuf> {
    let chosen = meowoo_core_binary
        .filter(|v| !v.to_string_lossy().trim().is_empty())
        .or_else(|| meow_core_binary.filter(|v| !v.to_string_lossy().trim().is_empty()))?;
    let path = PathBuf::from(chosen);
    path.is_file().then_some(path)
}

fn find_in_path_list(path_list: &OsStr, binary_name: &str) -> Option<PathBuf> {
    for dir in std::env::split_paths(path_list) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(binary_name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use tar::Header;

    fn build_tar_gz(entries: &[(&str, EntryType, &[u8])]) -> Vec<u8> {
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        {
            let mut builder = tar::Builder::new(&mut enc);
            for &(path, kind, content) in entries {
                let mut hdr = Header::new_gnu();
                hdr.set_entry_type(kind);
                hdr.set_size(content.len() as u64);
                hdr.set_mode(0o755);
                if kind == EntryType::Symlink {
                    builder.append_link(&mut hdr, path, "/etc/passwd").unwrap();
                } else {
                    hdr.set_cksum();
                    builder.append_data(&mut hdr, path, content).unwrap();
                }
            }
            builder.finish().unwrap();
        }
        enc.finish().unwrap()
    }

    #[test]
    fn rolling_releases_keep_the_active_binary_until_commit_and_support_rollback() {
        let tmp = tempfile::tempdir().unwrap();
        let store = CoreStore::new(AppDirs::from_root(tmp.path().into()), None);
        let tag = "Prerelease-Alpha";
        let stage = |body: &[u8]| {
            let archive = build_tar_gz(&[("meow", EntryType::Regular, body)]);
            let sha = compute_sha256_hex(&archive);
            let path = store
                .stage_verified_archive(tag, "meow.tar.gz", &archive, &sha)
                .unwrap();
            (path, sha)
        };
        let (old, first) = stage(b"first");
        let active = store.commit_version(tag, &first).unwrap();
        let (new, second) = stage(b"second");
        assert_ne!(old, new);
        assert_eq!(fs::read(&old).unwrap(), b"first");
        assert_eq!(store.read_pointer().unwrap().unwrap(), active);
        assert_eq!(store.binary_path_for_version(&active.version), old);
        store.commit_version(tag, &second).unwrap();
        assert_eq!(store.rollback().unwrap(), old);
    }

    #[test]
    fn rejects_checksum_mismatch_symlinks_and_path_traversal() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = AppDirs::from_root(tmp.path().to_path_buf());
        dirs.ensure_layout().unwrap();
        let store = CoreStore::new(dirs, None);

        // 1. Checksum mismatch rejected before extraction
        let good_tar = build_tar_gz(&[("meow", EntryType::Regular, b"#!/bin/sh\necho ok\n")]);
        let err = store
            .stage_verified_archive("0.30.0", "meow.tar.gz", &good_tar, "deadbeef")
            .unwrap_err();
        assert!(matches!(err, StoreError::ChecksumMismatch { .. }));

        // 1b. Rolling alpha tag is accepted, path-traversal-like tags are not
        let sha_ok = compute_sha256_hex(&good_tar);
        assert!(
            store
                .stage_verified_archive("Prerelease-Alpha", "meow.tar.gz", &good_tar, &sha_ok)
                .is_ok()
        );
        assert!(matches!(
            store
                .stage_verified_archive("../evil", "meow.tar.gz", &good_tar, &sha_ok)
                .unwrap_err(),
            StoreError::InvalidVersion(_)
        ));

        // 2. Symlink entry rejected
        let sym_tar = build_tar_gz(&[
            ("evil", EntryType::Symlink, b""),
            ("meow", EntryType::Regular, b"bin"),
        ]);
        let sha = compute_sha256_hex(&sym_tar);
        let err = store
            .stage_verified_archive("0.30.0", "meow.tar.gz", &sym_tar, &sha)
            .unwrap_err();
        assert!(matches!(err, StoreError::UnsafeArchiveEntry(_)));

        // 3. Valid archive extracts, commits, prunes to current + previous, and rolls back
        let sha_good = compute_sha256_hex(&good_tar);
        for ver in ["0.30.0", "0.30.1", "0.30.2"] {
            let bin = store
                .stage_verified_archive(ver, "meow.tar.gz", &good_tar, &sha_good)
                .unwrap();
            assert!(bin.is_file());
            store.commit_version(ver, &sha_good).unwrap();
        }
        assert!(!store.binary_path_for_version("0.30.0").exists());
        assert!(store.binary_path_for_version("0.30.1").exists());
        assert!(store.binary_path_for_version("0.30.2").exists());

        let rolled = store.rollback().unwrap();
        assert_eq!(rolled, store.binary_path_for_version("0.30.1"));
    }

    #[test]
    fn find_in_path_list_discovers_executable_and_skips_non_executable() {
        let tmp = tempfile::tempdir().unwrap();
        let dir_a = tmp.path().join("bin-a");
        let dir_b = tmp.path().join("bin-b");
        fs::create_dir_all(&dir_a).unwrap();
        fs::create_dir_all(&dir_b).unwrap();

        let non_exec = dir_a.join("meow");
        fs::write(&non_exec, b"not executable").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&non_exec, fs::Permissions::from_mode(0o644)).unwrap();
        }

        let exec_bin = dir_b.join("meow");
        fs::write(&exec_bin, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&exec_bin, fs::Permissions::from_mode(0o755)).unwrap();
        }

        let joined = std::env::join_paths([&dir_a, &dir_b]).unwrap();
        let found = find_in_path_list(&joined, "meow").expect("find executable on PATH");
        #[cfg(unix)]
        assert_eq!(found, exec_bin);
        #[cfg(not(unix))]
        assert_eq!(found, non_exec);
    }

    #[test]
    fn env_core_binary_prefers_meowoo_and_falls_back_to_meow_when_unset_or_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let primary = tmp.path().join("meow-primary");
        let legacy = tmp.path().join("meow-legacy");
        let missing = tmp.path().join("meow-missing");
        fs::write(&primary, b"primary").unwrap();
        fs::write(&legacy, b"legacy").unwrap();

        assert_eq!(
            select_env_core_binary(Some(primary.as_os_str()), Some(legacy.as_os_str())),
            Some(primary.clone()),
            "MEOWOO_CORE_BINARY must take precedence over MEOW_CORE_BINARY"
        );
        assert_eq!(
            select_env_core_binary(None, Some(legacy.as_os_str())),
            Some(legacy.clone()),
            "MEOW_CORE_BINARY must act as fallback when MEOWOO_CORE_BINARY is unset"
        );
        assert_eq!(
            select_env_core_binary(Some(OsStr::new("")), Some(legacy.as_os_str())),
            Some(legacy.clone()),
            "MEOW_CORE_BINARY must act as fallback when MEOWOO_CORE_BINARY is empty"
        );
        assert_eq!(
            select_env_core_binary(Some(OsStr::new("   ")), Some(legacy.as_os_str())),
            Some(legacy.clone()),
            "MEOW_CORE_BINARY must act as fallback when MEOWOO_CORE_BINARY is blank"
        );
        assert_eq!(
            select_env_core_binary(Some(missing.as_os_str()), Some(legacy.as_os_str())),
            None,
            "explicit non-empty MEOWOO_CORE_BINARY pointing to missing file must not silently fall back to MEOW_CORE_BINARY"
        );
        assert_eq!(select_env_core_binary(None, None), None);
    }
}
