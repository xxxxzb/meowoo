//! Versioned core binary store (`cores/<ver>/meow`), SHA-256 verification, safe archive unpacking,
//! atomic `current.json` pointer updates, rollback, and old-version pruning.

use std::ffi::OsStr;
use std::fs;
use std::io::{self, ErrorKind, Read};
use std::path::{Component, Path, PathBuf};

use flate2::read::GzDecoder;
use meowoo_model::{CompatibilityStatus, CoreVersion};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tar::{Archive, EntryType};
use thiserror::Error;

use crate::paths::{AppDirs, CoreFile, atomic_write_public, atomic_write_with_mode, if_present};
use StoreError::UnsafeArchiveEntry;

const MAX_POINTER_BYTES: u64 = 64 * 1024;
const MAX_EXTRACTED_BINARY_BYTES: u64 = 128 * 1024 * 1024;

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

type StoreResult<T = ()> = Result<T, StoreError>;

#[derive(Clone, Debug)]
pub struct CoreStore {
    cores_dir: PathBuf,
    current_json: PathBuf,
    bundled_binary: Option<PathBuf>,
}

enum Lookup {
    Installed,
    Staged,
}

impl CoreStore {
    #[must_use]
    pub fn new(dirs: AppDirs, bundled_binary: Option<PathBuf>) -> Self {
        Self {
            cores_dir: dirs.cores_dir,
            current_json: dirs.current_json,
            bundled_binary,
        }
    }

    fn publish(&self, pointer: &CurrentCorePointer) -> StoreResult {
        let bytes = serde_json::to_vec_pretty(pointer)?;
        Ok(atomic_write_public(&self.current_json, &bytes)?)
    }

    pub fn read_pointer(&self) -> StoreResult<Option<CurrentCorePointer>> {
        let Some((file, _)) = if_present(CoreFile::Store.open(&self.current_json))? else {
            return Ok(None);
        };
        let raw = crate::paths::read_prefix(file, MAX_POINTER_BYTES + 1)?;
        if raw.len() as u64 > MAX_POINTER_BYTES {
            return Err(io::Error::new(ErrorKind::InvalidData, "oversized core pointer").into());
        }
        Ok(Some(serde_json::from_slice(&raw)?))
    }

    #[must_use]
    pub fn binary_path_for_version(&self, version: &str) -> PathBuf {
        self.cores_dir
            .join(encode_version_dir_segment(version_segment(version)))
            .join(platform_binary_name())
    }

    pub fn archive_path_for_version(
        &self,
        version: &str,
        archive_name: &str,
    ) -> StoreResult<PathBuf> {
        let dir = archive_dir(version, archive_name)?;
        Ok(self.cores_dir.join(dir).join(archive_name))
    }

    /// Resolves the existing regular core binary on disk for `version`, checking the
    /// `@`-encoded directory first and falling back to an exact-case legacy directory.
    pub fn resolve_binary_for_version(&self, version: &str) -> StoreResult<Option<PathBuf>> {
        self.find_binary(version, Lookup::Installed)
    }

    fn find_binary(&self, version: &str, lookup: Lookup) -> StoreResult<Option<PathBuf>> {
        let normalized = version_segment(version);
        let encoded = encode_version_dir_segment(normalized);
        let strict = matches!(lookup, Lookup::Staged);
        let legacy: Option<String> = (!strict && encoded.contains('@'))
            .then(|| normalized.chars().map(safe_version_char).collect());
        let mut legacy_match = None;
        for entry in self.core_entries()? {
            let entry = entry?;
            let name = entry.file_name();
            let is_encoded = name == encoded.as_str();
            if !is_encoded && legacy.as_deref().is_none_or(|old| name != old) {
                continue;
            }
            if !is_version_dir(&entry, strict)? {
                continue;
            }
            let bin = entry.path().join(platform_binary_name());
            match fs::symlink_metadata(&bin) {
                Ok(meta) if meta.is_file() && is_encoded => return Ok(Some(bin)),
                Ok(meta) if meta.is_file() => legacy_match = Some(bin),
                _ if !strict => {}
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e.into()),
                Ok(_) => {
                    return Err(invalid_entry(
                        "target core binary is not a regular file",
                        &bin,
                    ));
                }
            }
        }
        Ok(legacy_match)
    }

    fn core_entries(&self) -> io::Result<impl Iterator<Item = io::Result<fs::DirEntry>>> {
        Ok(if_present(fs::read_dir(&self.cores_dir))?
            .into_iter()
            .flatten())
    }

    fn migrate_case_colliding_legacy_dirs(&self, target_dir_name: &str) -> StoreResult {
        let mut encoded = Vec::new();
        let mut colliding = Vec::new();
        for entry in self.core_entries()? {
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let is_dir = is_version_dir(&entry, name == target_dir_name)?;
            if name != target_dir_name && name.eq_ignore_ascii_case(target_dir_name) {
                if !is_dir || !is_safe_release_tag(&name) {
                    return Err(invalid_entry(
                        "refused case-colliding core entry",
                        &entry.path(),
                    ));
                }
                colliding.push(name);
            } else if name.contains('@') {
                encoded.push(name);
            }
        }

        for existing_name in colliding {
            let migrated = encode_version_dir_segment(&existing_name);
            let dst = self.cores_dir.join(&migrated);
            // An unchanged legacy spelling still collides. Every other destination contains '@'.
            if migrated.eq_ignore_ascii_case(target_dir_name)
                || encoded
                    .iter()
                    .any(|other| other.eq_ignore_ascii_case(&migrated))
                || if_present(fs::symlink_metadata(&dst))?.is_some()
            {
                return Err(StoreError::Io(io::Error::new(
                    ErrorKind::AlreadyExists,
                    format!(
                        "cannot migrate legacy core directory '{existing_name}' to '{migrated}': destination already exists"
                    ),
                )));
            }
            fs::rename(self.cores_dir.join(existing_name), dst)?;
            encoded.push(migrated);
        }

        Ok(())
    }

    /// Returns the explicit core binary override from `MEOWOO_CORE_BINARY` / `MEOW_CORE_BINARY`, if any.
    #[must_use]
    pub fn env_override_binary() -> Option<PathBuf> {
        select_env_core_binary(
            std::env::var_os("MEOWOO_CORE_BINARY").as_deref(),
            std::env::var_os("MEOW_CORE_BINARY").as_deref(),
        )
    }

    /// Resolves the active core binary in priority order:
    /// `MEOWOO_CORE_BINARY` -> `MEOW_CORE_BINARY` (when unset/empty) -> `current.json` ->
    /// bundled binary -> `PATH` -> standard install paths.
    pub fn resolve_binary(&self) -> StoreResult<PathBuf> {
        if let Some(env_bin) = Self::env_override_binary() {
            return Ok(env_bin);
        }
        if let Some((_, path)) = self.active_binary()? {
            return Ok(path);
        }
        let bundled = self.bundled_binary.as_deref().filter(|p| p.is_file());
        let system = [
            "/opt/homebrew/bin/meow",
            "/usr/local/bin/meow",
            "/usr/bin/meow",
        ];
        let installed = || system.into_iter().map(Path::new).find(|p| p.is_file());
        bundled
            .map(Path::to_owned)
            .or_else(|| find_in_path_list(&std::env::var_os("PATH")?, "meow"))
            .or_else(|| installed().map(Path::to_owned))
            .ok_or(StoreError::NoCoreBinaryFound)
    }

    fn active_binary(&self) -> StoreResult<Option<(String, PathBuf)>> {
        let Some(ptr) = self.read_pointer()? else {
            return Ok(None);
        };
        let path = self.resolve_binary_for_version(&ptr.version)?;
        Ok(path.map(|bin| (ptr.version, bin)))
    }

    /// Verifies SHA-256 of an archive BEFORE unpacking, rejects symlinks and path traversal,
    /// stores the original `.tar.gz` beside the extracted binary, and returns the binary path.
    pub fn stage_verified_archive(
        &self,
        version: &str,
        archive_name: &str,
        archive_bytes: &[u8],
        expected_sha256: &str,
    ) -> StoreResult<PathBuf> {
        let storage_version =
            storage_pointer(version, expected_sha256, Some(archive_bytes))?.version;
        let target_dir_name = archive_dir(&storage_version, archive_name)?;
        let dir = self.cores_dir.join(&target_dir_name);
        let archive_dst = dir.join(archive_name);
        let bin_dst = dir.join(platform_binary_name());
        if let Some((version, current_bin)) = self.active_binary()?
            && (version == storage_version || current_bin == bin_dst)
        {
            return Err(StoreError::AlreadyActive);
        }
        self.migrate_case_colliding_legacy_dirs(&target_dir_name)?;
        extract_meow_binary_safely(
            archive_bytes,
            &bin_dst,
            &archive_dst,
            MAX_EXTRACTED_BINARY_BYTES,
        )?;
        Ok(bin_dst)
    }

    /// Atomically switches `current.json` to `version`, recording the prior version as `previous`,
    /// and prunes older versions from `cores/` so only `current` and `previous` remain.
    pub fn commit_version(&self, version: &str, sha256: &str) -> StoreResult<CurrentCorePointer> {
        let mut next = storage_pointer(version, sha256, None)?;
        let staged = self.find_binary(&next.version, Lookup::Staged)?;
        let current = staged.ok_or(StoreError::NoCoreBinaryFound)?;
        next.previous = match self.read_pointer()? {
            Some(old) if old.version == next.version => old.previous,
            old => old.map(|ptr| ptr.version),
        };
        self.publish(&next)?;
        if let Err(err) = self.prune_old_versions(&current, next.previous.as_deref()) {
            tracing::warn!(error = %err, "failed to prune old core versions");
        }
        Ok(next)
    }

    /// Reverts `current.json` to its recorded `previous` version.
    pub fn rollback(&self) -> StoreResult<PathBuf> {
        use StoreError::NoPreviousVersion;
        let mut pointer = self.read_pointer()?.ok_or(NoPreviousVersion)?;
        pointer.version = pointer.previous.take().ok_or(NoPreviousVersion)?;
        drop(pointer.sha256);
        let bin = self
            .resolve_binary_for_version(&pointer.version)?
            .ok_or(NoPreviousVersion)?;
        pointer.sha256 = if_present(hash_store_file(&bin))?.ok_or(NoPreviousVersion)?;
        self.publish(&pointer)?;
        Ok(bin)
    }

    fn prune_old_versions(&self, current: &Path, previous: Option<&str>) -> StoreResult {
        let previous_bin = if let Some(v) = previous {
            let installed = self.resolve_binary_for_version(v)?;
            Some(installed.unwrap_or_else(|| self.binary_path_for_version(v)))
        } else {
            None
        };
        let keep = [
            current.parent(),
            previous_bin.as_deref().and_then(Path::parent),
        ];
        for entry in self.core_entries()? {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type()?.is_dir() && !keep.contains(&Some(path.as_path())) {
                let _ = fs::remove_dir_all(path);
            }
        }
        Ok(())
    }
}

fn is_version_dir(entry: &fs::DirEntry, strict: bool) -> StoreResult<bool> {
    let dir = entry.file_type()?.is_dir();
    if strict && !dir {
        return Err(invalid_entry(
            "target core version directory is not a regular directory",
            &entry.path(),
        ));
    }
    Ok(dir)
}

fn invalid_entry(reason: &str, path: &Path) -> StoreError {
    UnsafeArchiveEntry(format!("{reason}: {}", path.display()))
}

/// Computes lowercase hex SHA-256 over a byte slice.
#[must_use]
pub fn compute_sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Computes the lowercase SHA-256 digest of a regular file in the core store.
pub fn compute_plain_file_sha256(path: &Path) -> StoreResult<String> {
    Ok(hash_store_file(path)?)
}

fn hash_store_file(path: &Path) -> io::Result<String> {
    let (mut file, _) = CoreFile::Store.open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    while let n @ 1.. = file.read(&mut buf)? {
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn platform_binary_name() -> &'static str {
    if cfg!(windows) { "meow.exe" } else { "meow" }
}

fn storage_pointer(
    version: &str,
    sha256: &str,
    archive: Option<&[u8]>,
) -> StoreResult<CurrentCorePointer> {
    let tag = validated_version(version)?;
    let rolling = match tag.parse::<CoreVersion>() {
        Ok(v) if archive.is_some() && v.compatibility() == CompatibilityStatus::BelowMinimum => {
            return Err(StoreError::BelowMinimum(tag.into()));
        }
        parsed => parsed.is_err(),
    };
    let expected = sha256.trim().to_ascii_lowercase();
    if let Some(bytes) = archive {
        let actual = compute_sha256_hex(bytes);
        if actual != expected {
            return Err(StoreError::ChecksumMismatch { expected, actual });
        }
    }
    let version = if rolling {
        format!("{tag}-{expected}")
    } else {
        tag.into()
    };
    Ok(CurrentCorePointer {
        version,
        sha256: expected,
        previous: None,
    })
}

fn version_segment(version: &str) -> &str {
    let trimmed = version.trim();
    trimmed.strip_prefix('v').unwrap_or(trimmed)
}

fn validated_version(version: &str) -> StoreResult<&str> {
    let normalized = version_segment(version);
    is_safe_release_tag(normalized)
        .then_some(normalized)
        .ok_or_else(|| StoreError::InvalidVersion(version.to_owned()))
}

fn archive_dir(version: &str, archive_name: &str) -> StoreResult<String> {
    let dir = encode_version_dir_segment(validated_version(version)?);
    let path = Path::new(archive_name);
    if archive_name != archive_name.trim()
        || archive_name.starts_with('.')
        || archive_name.contains(['/', '\\'])
        || archive_name.contains("..")
        || archive_name.chars().any(char::is_control)
        || path.file_name() != Some(path.as_os_str())
    {
        return Err(UnsafeArchiveEntry(archive_name.to_string()));
    }
    Ok(dir)
}

pub(crate) fn is_safe_release_tag(tag: &str) -> bool {
    is_release_name(tag)
        && tag.split_once('+').is_none_or(|(base, build)| {
            !base.is_empty() && CoreVersion::is_valid_build_metadata(build)
        })
}

pub(crate) fn is_release_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && !name.contains("..")
        && name.chars().all(is_release_char)
}

// Encodes uppercase ASCII as `@<lower>` so case-distinct SemVer identifiers never collide on
// case-insensitive APFS while leaving plain lowercase directory names unchanged.
fn encode_version_dir_segment(normalized: &str) -> String {
    let mut out = String::with_capacity(normalized.len());
    for c in normalized.chars().map(safe_version_char) {
        if c.is_ascii_uppercase() {
            out.push('@');
        }
        out.push(c.to_ascii_lowercase());
    }
    out
}

fn is_release_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '+')
}

fn safe_version_char(c: char) -> char {
    if is_release_char(c) { c } else { '_' }
}

fn extract_meow_binary_safely(
    archive_bytes: &[u8],
    dest: &Path,
    archive_dst: &Path,
    max_binary_bytes: u64,
) -> StoreResult {
    if fs::symlink_metadata(dest).is_ok_and(|meta| meta.is_symlink()) {
        return Err(UnsafeArchiveEntry(format!(
            "refused symlink destination {}",
            dest.display()
        )));
    }
    atomic_write_with_mode(dest, 0o755, |file| {
        let mut archive = Archive::new(GzDecoder::new(archive_bytes));
        let mut found_binary = false;
        let expected_name = platform_binary_name();
        for entry in archive.entries()? {
            let entry = entry?;
            let entry_type = entry.header().entry_type();
            let rel_path = entry.path()?;
            let path = rel_path.display();
            if !rel_path
                .components()
                .all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
            {
                return Err(UnsafeArchiveEntry(format!(
                    "path traversal in archive entry {path}"
                )));
            }
            if !matches!(entry_type, EntryType::Directory | EntryType::Regular) {
                return Err(UnsafeArchiveEntry(format!(
                    "disallowed entry type {entry_type:?} at {path}"
                )));
            }
            if entry_type.is_dir() || rel_path.file_name() != Some(OsStr::new(expected_name)) {
                continue;
            }
            if found_binary {
                return Err(UnsafeArchiveEntry(format!(
                    "duplicate {expected_name} binary entry at {path}"
                )));
            }
            let oversize = |source: &str| {
                UnsafeArchiveEntry(format!(
                    "{expected_name} {source} exceeds decompressed size limit of {max_binary_bytes} bytes"
                ))
            };
            if entry.header().size().unwrap_or(0) > max_binary_bytes {
                return Err(oversize("entry"));
            }
            let mut source = entry.take(max_binary_bytes.saturating_add(1));
            if io::copy(&mut source, file)? > max_binary_bytes {
                return Err(oversize("stream"));
            }
            found_binary = true;
        }
        if !found_binary {
            return Err(StoreError::MissingBinaryInArchive);
        }
        // Keep the original for helper verification only after validating every entry.
        Ok(atomic_write_public(archive_dst, archive_bytes)?)
    })
}

fn select_env_core_binary(
    meowoo_core_binary: Option<&OsStr>,
    meow_core_binary: Option<&OsStr>,
) -> Option<PathBuf> {
    [meowoo_core_binary, meow_core_binary]
        .into_iter()
        .flatten()
        .find(|v| !v.to_string_lossy().trim().is_empty())
        .map(Path::new)
        .filter(|p| p.is_file())
        .map(Path::to_owned)
}

fn find_in_path_list(path_list: &OsStr, binary_name: &str) -> Option<PathBuf> {
    std::env::split_paths(path_list)
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| dir.join(binary_name))
        .find(|path| is_executable_file(path))
}

fn is_executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    path.is_file()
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

    #[cfg(unix)]
    #[test]
    fn core_pointer_accepts_installer_backups_but_refuses_untrusted_and_oversized_files() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        let tmp = tempfile::tempdir().unwrap();
        let store = CoreStore::new(AppDirs::from_root(tmp.path().into()), None);
        let pointer = &store.current_json;
        let backup = tmp.path().join("current.previous.json");
        assert!(store.read_pointer().unwrap().is_none());
        atomic_write_public(&backup, br#"{"version":"1.0.0","sha256":"test"}"#).unwrap();
        symlink(&backup, pointer).unwrap();
        assert!(store.read_pointer().is_err());
        assert!(compute_plain_file_sha256(pointer).is_err());
        fs::remove_file(pointer).unwrap();
        fs::hard_link(&backup, pointer).unwrap();
        assert_eq!(store.read_pointer().unwrap().unwrap().version, "1.0.0");
        fs::set_permissions(pointer, fs::Permissions::from_mode(0o664)).unwrap();
        assert!(store.read_pointer().is_err());
        let mut large = fs::read(&backup).unwrap();
        large.resize(MAX_POINTER_BYTES as usize + 1, b' ');
        atomic_write_public(pointer, &large).unwrap();
        assert!(
            matches!(store.read_pointer(), Err(StoreError::Io(e)) if e.kind() == io::ErrorKind::InvalidData)
        );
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

        let good_tar = build_tar_gz(&[("meow", EntryType::Regular, b"#!/bin/sh\necho ok\n")]);
        let err = store
            .stage_verified_archive("0.30.0", "meow.tar.gz", &good_tar, "deadbeef")
            .unwrap_err();
        assert!(matches!(err, StoreError::ChecksumMismatch { .. }));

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

        let sym_tar = build_tar_gz(&[
            ("evil", EntryType::Symlink, b""),
            ("meow", EntryType::Regular, b"bin"),
        ]);
        let sha = compute_sha256_hex(&sym_tar);
        let err = store
            .stage_verified_archive("0.30.0", "meow.tar.gz", &sym_tar, &sha)
            .unwrap_err();
        assert!(matches!(err, StoreError::UnsafeArchiveEntry(_)));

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

    #[test]
    fn extraction_enforces_size_limit_platform_filename_and_rejects_duplicates() {
        let tmp = tempfile::tempdir().unwrap();
        let dst = tmp.path().join("meow");

        let archive = tmp.path().join("core.tar.gz");
        let oversized = vec![0x41u8; 4096];
        let bomb = build_tar_gz(&[(platform_binary_name(), EntryType::Regular, &oversized)]);
        let err = extract_meow_binary_safely(&bomb, &dst, &archive, 1024)
            .expect_err("oversized decompressed binary must fail");
        assert!(matches!(err, StoreError::UnsafeArchiveEntry(_)));
        assert!(!dst.exists());

        let dup = build_tar_gz(&[
            (
                &format!("a/{}", platform_binary_name()),
                EntryType::Regular,
                b"first",
            ),
            (
                &format!("b/{}", platform_binary_name()),
                EntryType::Regular,
                b"second",
            ),
        ]);
        let dup_err = extract_meow_binary_safely(&dup, &dst, &archive, MAX_EXTRACTED_BINARY_BYTES)
            .expect_err("duplicate binary entries must be rejected");
        assert!(matches!(dup_err, StoreError::UnsafeArchiveEntry(_)));

        let wrong_name = if cfg!(windows) { "meow" } else { "meow.exe" };
        let wrong_platform = build_tar_gz(&[(wrong_name, EntryType::Regular, b"wrong")]);
        let miss_err =
            extract_meow_binary_safely(&wrong_platform, &dst, &archive, MAX_EXTRACTED_BINARY_BYTES)
                .expect_err("wrong-platform binary must not be accepted");
        assert!(matches!(miss_err, StoreError::MissingBinaryInArchive));
    }

    #[test]
    fn archive_path_validates_segments_commit_checks_binary_and_v_prefix_and_rollback_preserves_sha()
     {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = AppDirs::from_root(tmp.path().to_path_buf());
        dirs.ensure_layout().unwrap();
        let store = CoreStore::new(dirs, None);

        for bad_ver in [
            "",
            ".",
            "..",
            "../evil",
            "0.30.0/foo",
            "0.30.0\\bar",
            ".hidden",
        ] {
            assert!(
                matches!(
                    store.archive_path_for_version(bad_ver, "meow.tar.gz"),
                    Err(StoreError::InvalidVersion(_))
                ),
                "bad version {bad_ver:?} must be rejected"
            );
        }
        for bad_archive in [
            "",
            ".",
            "..",
            ".hidden.tar.gz",
            "../evil.tar.gz",
            "sub/meow.tar.gz",
            "sub\\meow.tar.gz",
            "a\0b.tar.gz",
        ] {
            assert!(
                matches!(
                    store.archive_path_for_version("0.30.0", bad_archive),
                    Err(StoreError::UnsafeArchiveEntry(_))
                ),
                "bad archive_name {bad_archive:?} must be rejected"
            );
        }
        assert_eq!(
            store
                .archive_path_for_version("v0.30.0", "meow.tar.gz")
                .unwrap(),
            store
                .archive_path_for_version("0.30.0", "meow.tar.gz")
                .unwrap()
        );

        assert!(matches!(
            store.commit_version("0.30.9", "deadbeef"),
            Err(StoreError::NoCoreBinaryFound)
        ));

        let tar1 = build_tar_gz(&[(platform_binary_name(), EntryType::Regular, b"bin-v1")]);
        let sha1 = compute_sha256_hex(&tar1);
        store
            .stage_verified_archive("v0.30.0", "meow-v0.30.0.tar.gz", &tar1, &sha1)
            .unwrap();
        let ptr1 = store.commit_version("v0.30.0", &sha1).unwrap();
        assert_eq!(ptr1.version, "0.30.0");

        assert!(matches!(
            store.stage_verified_archive("0.30.0", "meow-0.30.0.tar.gz", &tar1, &sha1),
            Err(StoreError::AlreadyActive)
        ));

        let tar2 = build_tar_gz(&[(platform_binary_name(), EntryType::Regular, b"bin-v2")]);
        let sha2 = compute_sha256_hex(&tar2);
        store
            .stage_verified_archive("0.30.1", "meow-0.30.1.tar.gz", &tar2, &sha2)
            .unwrap();
        store.commit_version("0.30.1", &sha2).unwrap();

        let rolled_bin = store.rollback().unwrap();
        assert_eq!(rolled_bin, store.binary_path_for_version("0.30.0"));
        let after_rollback = store.read_pointer().unwrap().unwrap();
        assert_eq!(after_rollback.version, "0.30.0");
        assert_eq!(after_rollback.sha256, compute_sha256_hex(b"bin-v1"));
        assert!(!after_rollback.sha256.is_empty());
    }

    #[test]
    fn semver_build_metadata_isolates_directories_prevents_false_already_active_and_supports_rollback()
     {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = AppDirs::from_root(tmp.path().to_path_buf());
        dirs.ensure_layout().unwrap();
        let store = CoreStore::new(dirs, None);

        for invalid in [
            "0.31.2+",
            "0.31.2+.e82adf4",
            "0.31.2+e82adf4.",
            "0.31.2+a..b",
            "0.31.2+a+b",
            "0.31.2+bad_char",
        ] {
            let tar = build_tar_gz(&[(platform_binary_name(), EntryType::Regular, b"bin")]);
            let sha = compute_sha256_hex(&tar);
            assert!(
                matches!(
                    store.stage_verified_archive(invalid, "meow.tar.gz", &tar, &sha),
                    Err(StoreError::InvalidVersion(_))
                ),
                "invalid build version {invalid:?} must be rejected"
            );
        }

        let tar_a = build_tar_gz(&[(platform_binary_name(), EntryType::Regular, b"build-a")]);
        let sha_a = compute_sha256_hex(&tar_a);
        let ver_a = "v0.31.2-alpha+e82adf4";
        let bin_a = store
            .stage_verified_archive(ver_a, "meow-a.tar.gz", &tar_a, &sha_a)
            .expect("stage first +sha build");
        let archive_a = store
            .archive_path_for_version(ver_a, "meow-a.tar.gz")
            .expect("archive path for +sha build");
        assert_eq!(
            bin_a.parent(),
            archive_a.parent(),
            "binary and archive for +build version must share one directory"
        );
        let ptr_a = store.commit_version(ver_a, &sha_a).unwrap();
        assert_eq!(ptr_a.version, "0.31.2-alpha+e82adf4");

        assert!(matches!(
            store.stage_verified_archive("0.31.2-alpha+e82adf4", "meow-a.tar.gz", &tar_a, &sha_a),
            Err(StoreError::AlreadyActive)
        ));

        let tar_b = build_tar_gz(&[(platform_binary_name(), EntryType::Regular, b"build-b")]);
        let sha_b = compute_sha256_hex(&tar_b);
        let ver_b = "0.31.2-alpha+f93bcf5";
        let bin_b = store
            .stage_verified_archive(ver_b, "meow-b.tar.gz", &tar_b, &sha_b)
            .expect("stage second +sha build");
        assert_ne!(bin_a, bin_b);
        assert_eq!(fs::read(&bin_a).unwrap(), b"build-a");
        assert_eq!(fs::read(&bin_b).unwrap(), b"build-b");

        let ptr_b = store.commit_version(ver_b, &sha_b).unwrap();
        assert_eq!(ptr_b.version, "0.31.2-alpha+f93bcf5");
        assert_eq!(ptr_b.previous.as_deref(), Some("0.31.2-alpha+e82adf4"));

        let tar_c = build_tar_gz(&[(platform_binary_name(), EntryType::Regular, b"build-c")]);
        let sha_c = compute_sha256_hex(&tar_c);
        let ver_c = "0.31.2-alpha+9999aaa";
        let bin_c = store
            .stage_verified_archive(ver_c, "meow-c.tar.gz", &tar_c, &sha_c)
            .expect("stage third +sha build");
        store.commit_version(ver_c, &sha_c).unwrap();
        assert!(!bin_a.exists(), "oldest +sha build must be pruned");
        assert!(
            bin_b.exists(),
            "previous +sha build must remain for rollback"
        );
        assert!(bin_c.exists(), "current +sha build must remain active");

        let rolled = store.rollback().unwrap();
        assert_eq!(rolled, bin_b);
        assert_eq!(
            store.read_pointer().unwrap().unwrap().version,
            "0.31.2-alpha+f93bcf5"
        );
    }

    #[test]
    fn case_distinct_build_and_prerelease_versions_isolate_on_case_insensitive_fs_and_keep_legacy_dirs_readable()
     {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = AppDirs::from_root(tmp.path().to_path_buf());
        dirs.ensure_layout().unwrap();
        let store = CoreStore::new(dirs, None);

        for spoofed in ["0.31.2-alpha+@a@b@c", "0.31.2-@alpha+1"] {
            assert!(matches!(
                store.archive_path_for_version(spoofed, "meow.tar.gz"),
                Err(StoreError::InvalidVersion(_))
            ));
        }

        let lower_tar =
            build_tar_gz(&[(platform_binary_name(), EntryType::Regular, b"lower-build")]);
        let lower_sha = compute_sha256_hex(&lower_tar);
        let lower_ver = "0.31.2-alpha+abc";
        let lower_bin = store
            .stage_verified_archive(lower_ver, "meow-lower.tar.gz", &lower_tar, &lower_sha)
            .expect("stage lowercase +build");
        assert_eq!(
            lower_bin.parent().unwrap().file_name().unwrap(),
            OsStr::new("0.31.2-alpha+abc")
        );
        let ptr_lower = store.commit_version(lower_ver, &lower_sha).unwrap();
        assert_eq!(ptr_lower.version, lower_ver);

        let upper_tar =
            build_tar_gz(&[(platform_binary_name(), EntryType::Regular, b"upper-build")]);
        let upper_sha = compute_sha256_hex(&upper_tar);
        let upper_ver = "0.31.2-alpha+ABC";
        let upper_bin = store
            .stage_verified_archive(upper_ver, "meow-upper.tar.gz", &upper_tar, &upper_sha)
            .expect("stage uppercase +build without colliding with active lowercase build");
        let upper_archive = store
            .archive_path_for_version(upper_ver, "meow-upper.tar.gz")
            .unwrap();
        assert_eq!(upper_bin.parent(), upper_archive.parent());

        let lower_dir_name = lower_bin
            .parent()
            .unwrap()
            .file_name()
            .unwrap()
            .to_string_lossy();
        let upper_dir_name = upper_bin
            .parent()
            .unwrap()
            .file_name()
            .unwrap()
            .to_string_lossy();
        assert!(
            !lower_dir_name.eq_ignore_ascii_case(&upper_dir_name),
            "directories must remain distinct under APFS case-folding: {lower_dir_name} vs {upper_dir_name}"
        );
        assert_eq!(fs::read(&lower_bin).unwrap(), b"lower-build");
        assert_eq!(fs::read(&upper_bin).unwrap(), b"upper-build");

        let ptr_upper = store.commit_version(upper_ver, &upper_sha).unwrap();
        assert_eq!(ptr_upper.version, upper_ver);
        assert_eq!(ptr_upper.previous.as_deref(), Some(lower_ver));
        assert!(matches!(
            store.stage_verified_archive(upper_ver, "meow-upper.tar.gz", &upper_tar, &upper_sha),
            Err(StoreError::AlreadyActive)
        ));
        assert_eq!(fs::read(&lower_bin).unwrap(), b"lower-build");
        assert_eq!(fs::read(&upper_bin).unwrap(), b"upper-build");

        let rolled_lower = store.rollback().unwrap();
        assert_eq!(rolled_lower, lower_bin);
        assert_eq!(fs::read(&rolled_lower).unwrap(), b"lower-build");
        assert_eq!(store.read_pointer().unwrap().unwrap().version, lower_ver);

        let pre_upper_tar =
            build_tar_gz(&[(platform_binary_name(), EntryType::Regular, b"upper-pre")]);
        let pre_upper_sha = compute_sha256_hex(&pre_upper_tar);
        let pre_upper_ver = "0.31.2-Alpha+1";
        let pre_upper_bin = store
            .stage_verified_archive(
                pre_upper_ver,
                "meow-pre-u.tar.gz",
                &pre_upper_tar,
                &pre_upper_sha,
            )
            .expect("stage uppercase prerelease");
        store.commit_version(pre_upper_ver, &pre_upper_sha).unwrap();

        let pre_lower_tar =
            build_tar_gz(&[(platform_binary_name(), EntryType::Regular, b"lower-pre")]);
        let pre_lower_sha = compute_sha256_hex(&pre_lower_tar);
        let pre_lower_ver = "0.31.2-alpha+1";
        let pre_lower_bin = store
            .stage_verified_archive(
                pre_lower_ver,
                "meow-pre-l.tar.gz",
                &pre_lower_tar,
                &pre_lower_sha,
            )
            .expect("stage lowercase prerelease");
        assert!(
            !pre_upper_bin
                .parent()
                .unwrap()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .eq_ignore_ascii_case(
                    &pre_lower_bin
                        .parent()
                        .unwrap()
                        .file_name()
                        .unwrap()
                        .to_string_lossy()
                )
        );
        assert_eq!(fs::read(&pre_upper_bin).unwrap(), b"upper-pre");
        assert_eq!(fs::read(&pre_lower_bin).unwrap(), b"lower-pre");
        let ptr_pre_lower = store.commit_version(pre_lower_ver, &pre_lower_sha).unwrap();
        assert_eq!(ptr_pre_lower.version, pre_lower_ver);
        assert_eq!(ptr_pre_lower.previous.as_deref(), Some(pre_upper_ver));
        let rolled_pre_upper = store.rollback().unwrap();
        assert_eq!(rolled_pre_upper, pre_upper_bin);
        assert_eq!(fs::read(&rolled_pre_upper).unwrap(), b"upper-pre");

        let legacy_tmp = tempfile::tempdir().unwrap();
        let legacy_dirs = AppDirs::from_root(legacy_tmp.path().to_path_buf());
        legacy_dirs.ensure_layout().unwrap();
        let legacy_store = CoreStore::new(legacy_dirs.clone(), None);

        let legacy_lower_dir = legacy_dirs.cores_dir.join("0.31.2-alpha+e82adf4");
        fs::create_dir_all(&legacy_lower_dir).unwrap();
        let legacy_lower_bin = legacy_lower_dir.join(platform_binary_name());
        fs::write(&legacy_lower_bin, b"legacy-lower").unwrap();

        let legacy_rolling_ver = "Prerelease-Alpha-0123456789abcdef";
        let legacy_rolling_dir = legacy_dirs.cores_dir.join(legacy_rolling_ver);
        fs::create_dir_all(&legacy_rolling_dir).unwrap();
        let legacy_rolling_bin = legacy_rolling_dir.join(platform_binary_name());
        fs::write(&legacy_rolling_bin, b"legacy-rolling").unwrap();

        let ptr_bytes = serde_json::to_vec_pretty(&CurrentCorePointer {
            version: legacy_rolling_ver.to_string(),
            sha256: "0123456789abcdef".to_string(),
            previous: Some("0.31.2-alpha+e82adf4".to_string()),
        })
        .unwrap();
        atomic_write_public(&legacy_dirs.current_json, &ptr_bytes).unwrap();

        let next_tar = build_tar_gz(&[(platform_binary_name(), EntryType::Regular, b"next-313")]);
        let next_sha = compute_sha256_hex(&next_tar);
        legacy_store
            .stage_verified_archive("0.31.3", "meow-313.tar.gz", &next_tar, &next_sha)
            .unwrap();
        legacy_store.commit_version("0.31.3", &next_sha).unwrap();
        assert!(
            !legacy_lower_bin.exists(),
            "oldest legacy dir must be pruned"
        );
        assert!(
            legacy_rolling_bin.exists(),
            "legacy uppercase previous dir must be preserved for rollback"
        );
        let rolled_legacy_rolling = legacy_store.rollback().unwrap();
        assert_eq!(rolled_legacy_rolling, legacy_rolling_bin);
        assert_eq!(fs::read(&rolled_legacy_rolling).unwrap(), b"legacy-rolling");

        fs::create_dir_all(&legacy_lower_dir).unwrap();
        fs::write(&legacy_lower_bin, b"legacy-lower").unwrap();
        let ptr_lower_legacy = serde_json::to_vec_pretty(&CurrentCorePointer {
            version: "0.31.2-alpha+e82adf4".to_string(),
            sha256: compute_sha256_hex(b"legacy-lower"),
            previous: None,
        })
        .unwrap();
        atomic_write_public(&legacy_dirs.current_json, &ptr_lower_legacy).unwrap();
        assert_eq!(
            legacy_store.binary_path_for_version("0.31.2-alpha+e82adf4"),
            legacy_lower_bin
        );
        assert!(
            !legacy_store
                .binary_path_for_version("0.31.2-alpha+E82ADF4")
                .exists()
        );
        let upper_legacy_tar =
            build_tar_gz(&[(platform_binary_name(), EntryType::Regular, b"upper-legacy")]);
        let upper_legacy_sha = compute_sha256_hex(&upper_legacy_tar);
        let upper_legacy_bin = legacy_store
            .stage_verified_archive(
                "0.31.2-alpha+E82ADF4",
                "meow-upper-legacy.tar.gz",
                &upper_legacy_tar,
                &upper_legacy_sha,
            )
            .expect("uppercase build must not collide with legacy lowercase dir");
        assert_eq!(fs::read(&legacy_lower_bin).unwrap(), b"legacy-lower");
        assert_eq!(fs::read(&upper_legacy_bin).unwrap(), b"upper-legacy");
        legacy_store
            .commit_version("0.31.2-alpha+E82ADF4", &upper_legacy_sha)
            .unwrap();
        let rolled_legacy = legacy_store.rollback().unwrap();
        assert_eq!(rolled_legacy, legacy_lower_bin);
        assert_eq!(fs::read(&rolled_legacy).unwrap(), b"legacy-lower");
    }

    #[test]
    fn reverse_apfs_legacy_uppercase_active_not_overwritten_by_staging_lowercase() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = AppDirs::from_root(tmp.path().to_path_buf());
        dirs.ensure_layout().unwrap();
        let store = CoreStore::new(dirs.clone(), None);

        let upper_ver = "0.31.2-alpha+ABC";
        let lower_ver = "0.31.2-alpha+abc";
        let legacy_dir = dirs.cores_dir.join(upper_ver);
        fs::create_dir_all(&legacy_dir).unwrap();
        fs::write(
            legacy_dir.join(platform_binary_name()),
            b"legacy-upper-binary",
        )
        .unwrap();
        let ptr_bytes = serde_json::to_vec_pretty(&CurrentCorePointer {
            version: upper_ver.to_string(),
            sha256: compute_sha256_hex(b"legacy-upper-binary"),
            previous: None,
        })
        .unwrap();
        atomic_write_public(&dirs.current_json, &ptr_bytes).unwrap();

        let lower_tar = build_tar_gz(&[(
            platform_binary_name(),
            EntryType::Regular,
            b"new-lower-binary",
        )]);
        let lower_sha = compute_sha256_hex(&lower_tar);
        let staged_bin = store
            .stage_verified_archive(lower_ver, "meow-lower.tar.gz", &lower_tar, &lower_sha)
            .expect("staging lowercase variant alongside legacy uppercase dir must succeed");

        let active_bin = store
            .resolve_binary_for_version(upper_ver)
            .unwrap()
            .expect("active legacy uppercase binary must still resolve after staging lowercase");
        assert_eq!(
            fs::read(&active_bin).unwrap(),
            b"legacy-upper-binary",
            "staging lowercase must not overwrite active legacy uppercase binary"
        );
        assert_eq!(
            store.resolve_binary_for_version(lower_ver).unwrap(),
            Some(staged_bin.clone())
        );
        assert_eq!(fs::read(&staged_bin).unwrap(), b"new-lower-binary");
        assert_ne!(active_bin, staged_bin);
        assert_eq!(store.read_pointer().unwrap().unwrap().version, upper_ver);
    }

    #[test]
    fn reverse_apfs_legacy_uppercase_previous_survives_commit_prune_for_lowercase() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = AppDirs::from_root(tmp.path().to_path_buf());
        dirs.ensure_layout().unwrap();
        let store = CoreStore::new(dirs.clone(), None);

        let v311_dir = dirs.cores_dir.join("0.31.1");
        fs::create_dir_all(&v311_dir).unwrap();
        fs::write(v311_dir.join(platform_binary_name()), b"v311-binary").unwrap();

        let upper_ver = "0.31.2-alpha+ABC";
        let lower_ver = "0.31.2-alpha+abc";
        let legacy_dir = dirs.cores_dir.join(upper_ver);
        fs::create_dir_all(&legacy_dir).unwrap();
        fs::write(
            legacy_dir.join(platform_binary_name()),
            b"legacy-upper-binary",
        )
        .unwrap();

        let ptr_bytes = serde_json::to_vec_pretty(&CurrentCorePointer {
            version: "0.31.1".to_string(),
            sha256: compute_sha256_hex(b"v311-binary"),
            previous: Some(upper_ver.to_string()),
        })
        .unwrap();
        atomic_write_public(&dirs.current_json, &ptr_bytes).unwrap();

        let lower_tar = build_tar_gz(&[(
            platform_binary_name(),
            EntryType::Regular,
            b"new-lower-binary",
        )]);
        let lower_sha = compute_sha256_hex(&lower_tar);
        store
            .stage_verified_archive(lower_ver, "meow-lower.tar.gz", &lower_tar, &lower_sha)
            .unwrap();
        let committed = store.commit_version(lower_ver, &lower_sha).unwrap();
        assert_eq!(committed.version, lower_ver);
        assert_eq!(committed.previous.as_deref(), Some("0.31.1"));

        let active_bin = store
            .resolve_binary_for_version(lower_ver)
            .unwrap()
            .expect("newly committed lowercase binary must not be deleted by prune");
        assert_eq!(fs::read(&active_bin).unwrap(), b"new-lower-binary");
        let prev_bin = store
            .resolve_binary_for_version("0.31.1")
            .unwrap()
            .expect("previous 0.31.1 must remain for rollback");
        assert_eq!(fs::read(&prev_bin).unwrap(), b"v311-binary");
        assert!(
            store
                .resolve_binary_for_version(upper_ver)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn reverse_apfs_legacy_uppercase_active_commit_lowercase_then_next_and_rollback() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = AppDirs::from_root(tmp.path().to_path_buf());
        dirs.ensure_layout().unwrap();
        let store = CoreStore::new(dirs.clone(), None);

        let upper_ver = "0.31.2-alpha+ABC";
        let lower_ver = "0.31.2-alpha+abc";
        let legacy_dir = dirs.cores_dir.join(upper_ver);
        fs::create_dir_all(&legacy_dir).unwrap();
        fs::write(
            legacy_dir.join(platform_binary_name()),
            b"legacy-upper-binary",
        )
        .unwrap();
        let ptr_bytes = serde_json::to_vec_pretty(&CurrentCorePointer {
            version: upper_ver.to_string(),
            sha256: compute_sha256_hex(b"legacy-upper-binary"),
            previous: None,
        })
        .unwrap();
        atomic_write_public(&dirs.current_json, &ptr_bytes).unwrap();

        let lower_tar = build_tar_gz(&[(
            platform_binary_name(),
            EntryType::Regular,
            b"new-lower-binary",
        )]);
        let lower_sha = compute_sha256_hex(&lower_tar);
        store
            .stage_verified_archive(lower_ver, "meow-lower.tar.gz", &lower_tar, &lower_sha)
            .unwrap();
        store.commit_version(lower_ver, &lower_sha).unwrap();
        assert_eq!(
            fs::read(
                store
                    .resolve_binary_for_version(upper_ver)
                    .unwrap()
                    .expect("migrated legacy uppercase dir must stay available as previous")
            )
            .unwrap(),
            b"legacy-upper-binary"
        );

        let next_tar =
            build_tar_gz(&[(platform_binary_name(), EntryType::Regular, b"v313-binary")]);
        let next_sha = compute_sha256_hex(&next_tar);
        store
            .stage_verified_archive("0.31.3", "meow-313.tar.gz", &next_tar, &next_sha)
            .unwrap();
        store.commit_version("0.31.3", &next_sha).unwrap();

        let rolled = store
            .rollback()
            .expect("rollback to 0.31.2-alpha+abc must succeed");
        assert_eq!(store.read_pointer().unwrap().unwrap().version, lower_ver);
        assert_eq!(fs::read(&rolled).unwrap(), b"new-lower-binary");
        assert_eq!(
            store.resolve_binary_for_version(lower_ver).unwrap(),
            Some(rolled)
        );
    }

    #[test]
    fn commit_lowercase_fails_when_only_legacy_uppercase_dir_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = AppDirs::from_root(tmp.path().to_path_buf());
        dirs.ensure_layout().unwrap();
        let store = CoreStore::new(dirs.clone(), None);

        let legacy_dir = dirs.cores_dir.join("0.31.2-alpha+ABC");
        fs::create_dir_all(&legacy_dir).unwrap();
        fs::write(
            legacy_dir.join(platform_binary_name()),
            b"legacy-upper-binary",
        )
        .unwrap();

        let err = store
            .commit_version(
                "0.31.2-alpha+abc",
                &compute_sha256_hex(b"legacy-upper-binary"),
            )
            .expect_err("unstaged lowercase version must not commit via legacy uppercase dir");
        assert!(matches!(err, StoreError::NoCoreBinaryFound));
        assert!(
            store
                .resolve_binary_for_version("0.31.2-alpha+abc")
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .resolve_binary_for_version("0.31.2-alpha+ABC")
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn migration_refuses_to_clobber_existing_encoded_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = AppDirs::from_root(tmp.path().to_path_buf());
        dirs.ensure_layout().unwrap();
        let store = CoreStore::new(dirs.clone(), None);

        let legacy_dir = dirs.cores_dir.join("0.31.2-alpha+ABC");
        let encoded_dir = dirs.cores_dir.join("0.31.2-alpha+@a@b@c");
        fs::create_dir_all(&legacy_dir).unwrap();
        fs::create_dir_all(&encoded_dir).unwrap();
        let legacy_bin = legacy_dir.join(platform_binary_name());
        let encoded_bin = encoded_dir.join(platform_binary_name());
        fs::write(&legacy_bin, b"legacy-upper").unwrap();
        fs::write(&encoded_bin, b"encoded-upper").unwrap();

        let lower_tar = build_tar_gz(&[(
            platform_binary_name(),
            EntryType::Regular,
            b"new-lower-binary",
        )]);
        let lower_sha = compute_sha256_hex(&lower_tar);
        let err = store
            .stage_verified_archive(
                "0.31.2-alpha+abc",
                "meow-lower.tar.gz",
                &lower_tar,
                &lower_sha,
            )
            .expect_err("staging must fail instead of clobbering existing encoded directory");
        assert!(
            matches!(err, StoreError::Io(ref io_err) if io_err.kind() == io::ErrorKind::AlreadyExists),
            "expected AlreadyExists error, got {err:?}"
        );
        assert_eq!(fs::read(&encoded_bin).unwrap(), b"encoded-upper");
        assert_eq!(fs::read(&legacy_bin).unwrap(), b"legacy-upper");
    }

    #[cfg(unix)]
    #[test]
    fn linked_version_and_linked_binary_cannot_replace_committed_pointer() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let store = CoreStore::new(AppDirs::from_root(tmp.path().join("app")), None);
        let archive = build_tar_gz(&[(platform_binary_name(), EntryType::Regular, b"first")]);
        let sha = compute_sha256_hex(&archive);
        let first = store
            .stage_verified_archive("0.30.1", "meow.tar.gz", &archive, &sha)
            .unwrap();
        let pointer = store.commit_version("0.30.1", &sha).unwrap();
        let target = store.binary_path_for_version("0.30.2");
        let dir = target.parent().unwrap();
        symlink(first.parent().unwrap(), dir).unwrap();
        assert!(matches!(
            store.commit_version("0.30.2", &sha),
            Err(StoreError::UnsafeArchiveEntry(_))
        ));
        assert!(
            store
                .resolve_binary_for_version("0.30.2")
                .unwrap()
                .is_none()
        );
        fs::remove_file(dir).unwrap();
        fs::create_dir(dir).unwrap();
        symlink(&first, &target).unwrap();
        assert!(matches!(
            store.commit_version("0.30.2", &sha),
            Err(StoreError::UnsafeArchiveEntry(_))
        ));
        assert!(
            store
                .resolve_binary_for_version("0.30.2")
                .unwrap()
                .is_none()
        );
        assert_eq!(store.read_pointer().unwrap(), Some(pointer));
        assert_eq!(fs::read(first).unwrap(), b"first");
    }

    #[test]
    fn missing_previous_binary_does_not_advance_pointer_on_rollback() {
        let tmp = tempfile::tempdir().unwrap();
        let store = CoreStore::new(AppDirs::from_root(tmp.path().into()), None);
        let archive = build_tar_gz(&[(platform_binary_name(), EntryType::Regular, b"binary")]);
        let sha = compute_sha256_hex(&archive);
        for version in ["0.30.1", "0.30.2"] {
            store
                .stage_verified_archive(version, "meow.tar.gz", &archive, &sha)
                .unwrap();
            store.commit_version(version, &sha).unwrap();
        }
        let pointer = fs::read(&store.current_json).unwrap();
        fs::remove_file(store.binary_path_for_version("0.30.1")).unwrap();
        assert!(matches!(
            store.rollback(),
            Err(StoreError::NoPreviousVersion)
        ));
        assert_eq!(fs::read(&store.current_json).unwrap(), pointer);
        assert_eq!(
            fs::read(store.binary_path_for_version("0.30.2")).unwrap(),
            b"binary"
        );
    }

    #[test]
    fn recommit_and_late_duplicate_preserve_previous_binary_and_rollback() {
        let temp = tempfile::tempdir().unwrap();
        let store = CoreStore::new(AppDirs::from_root(temp.path().into()), None);
        let name = platform_binary_name();
        let previous = "0.30.1+Build";
        let current = "0.30.1+build";
        for version in [previous, current] {
            let bytes = build_tar_gz(&[(name, EntryType::Regular, version.as_bytes())]);
            let sha = compute_sha256_hex(&bytes);
            store
                .stage_verified_archive(version, "core.tar.gz", &bytes, &sha)
                .unwrap();
            store.commit_version(version, &sha).unwrap();
            store
                .commit_version(version, &sha.to_ascii_uppercase())
                .unwrap();
        }
        let pointer = fs::read(&store.current_json).unwrap();
        let backup = store
            .archive_path_for_version(previous, "core.tar.gz")
            .unwrap();
        let original = fs::read(&backup).unwrap();
        let archive = build_tar_gz(&[
            (name, EntryType::Regular, &[7; 1024 * 256]),
            (&format!("nested/{name}"), EntryType::Regular, b"second"),
        ]);
        let sha = compute_sha256_hex(&archive);
        let err = store
            .stage_verified_archive(previous, "core.tar.gz", &archive, &sha)
            .unwrap_err();
        assert!(
            matches!(err, StoreError::UnsafeArchiveEntry(message) if message.contains("duplicate"))
        );
        assert_eq!(fs::read(&store.current_json).unwrap(), pointer);
        assert_eq!(
            fs::read(store.binary_path_for_version(current)).unwrap(),
            current.as_bytes()
        );
        assert_eq!(fs::read(backup).unwrap(), original);
        let restored = store.rollback().unwrap();
        assert_eq!(fs::read(&restored).unwrap(), previous.as_bytes());
        let dir = restored.parent().unwrap();
        assert!(
            fs::read_dir(dir).unwrap().all(|p| !p
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains(".tmp."))
        );
    }
    #[test]
    fn staged_lookup_requires_encoded_regular_file_but_installed_can_fall_back() {
        let tmp = tempfile::tempdir().unwrap();
        let store = CoreStore::new(AppDirs::from_root(tmp.path().into()), None);
        let tag = "0.31.2-Rc+Build";
        let old = store.cores_dir.join(tag).join(platform_binary_name());
        let new = store.binary_path_for_version(tag);
        fs::create_dir_all(old.parent().unwrap()).unwrap();
        fs::write(&old, b"legacy").unwrap();
        fs::create_dir_all(&new).unwrap();
        assert_eq!(
            store.resolve_binary_for_version(tag).unwrap(),
            Some(old.clone())
        );
        assert!(matches!(
            store.commit_version(tag, "a"),
            Err(StoreError::UnsafeArchiveEntry(_))
        ));
        fs::remove_dir(&new).unwrap();
        assert!(matches!(
            store.commit_version(tag, "a"),
            Err(StoreError::NoCoreBinaryFound)
        ));
        assert!(store.read_pointer().unwrap().is_none());
        fs::write(&new, b"encoded").unwrap();
        assert_eq!(store.resolve_binary_for_version(tag).unwrap(), Some(new));
        assert_eq!(fs::read(old).unwrap(), b"legacy");
    }

    #[test]
    fn migration_rejects_case_alias_of_encoded_destination_even_on_case_sensitive_disks() {
        let tmp = tempfile::tempdir().unwrap();
        let store = CoreStore::new(AppDirs::from_root(tmp.path().into()), None);
        let legacy = store.cores_dir.join("0.31.2+Ab");
        let alias = store.cores_dir.join("0.31.2+@AB");
        fs::create_dir_all(&legacy).unwrap();
        fs::write(&alias, b"occupied").unwrap();
        let err = store
            .migrate_case_colliding_legacy_dirs("0.31.2+ab")
            .unwrap_err();
        assert!(matches!(err, StoreError::Io(e) if e.kind() == ErrorKind::AlreadyExists));
        assert!(legacy.is_dir());
        assert_eq!(fs::read(alias).unwrap(), b"occupied");
    }

    #[test]
    fn verified_rolling_version_and_multiblock_hash_agree_with_commit() {
        let tmp = tempfile::tempdir().unwrap();
        let store = CoreStore::new(AppDirs::from_root(tmp.path().into()), None);
        let binary = vec![b'x'; 128 * 1024 + 7];
        let bytes = build_tar_gz(&[(platform_binary_name(), EntryType::Regular, &binary)]);
        let sha = compute_sha256_hex(&bytes);
        let expected = format!("  {}\n", sha.to_ascii_uppercase());
        assert!(matches!(
            store.stage_verified_archive("0.1.0", "a.tar.gz", &bytes, "bad"),
            Err(StoreError::BelowMinimum(_))
        ));
        let path = store
            .stage_verified_archive("vRolling", "a.tar.gz", &bytes, &expected)
            .unwrap();
        let pointer = store.commit_version("vRolling", &expected).unwrap();
        assert_eq!(pointer.version, format!("Rolling-{sha}"));
        assert_eq!(pointer.sha256, sha);
        assert_eq!(path, store.binary_path_for_version(&pointer.version));
        assert_eq!(
            compute_plain_file_sha256(&path).unwrap(),
            compute_sha256_hex(&binary)
        );
    }

    #[test]
    fn recommit_preserves_previous_and_rollback_rehashes_all_chunks_once() {
        let tmp = tempfile::tempdir().unwrap();
        let store = CoreStore::new(AppDirs::from_root(tmp.path().into()), None);
        let old = store.binary_path_for_version("0.30.0");
        let bytes = vec![0x51; 2 * 64 * 1024 + 1];
        atomic_write_public(&old, &bytes).unwrap();
        store.commit_version("0.30.0", "old-archive").unwrap();
        let new = store.binary_path_for_version("0.30.1");
        atomic_write_public(&new, b"next").unwrap();
        let current = store.commit_version("v0.30.1", " ABCD ").unwrap();
        assert_eq!(current.previous.as_deref(), Some("0.30.0"));
        assert_eq!(current.sha256, "abcd");
        assert_eq!(store.commit_version("0.30.1", "abcd").unwrap(), current);
        assert_eq!(
            fs::read(&store.current_json).unwrap(),
            serde_json::to_vec_pretty(&current).unwrap()
        );
        assert_eq!(store.rollback().unwrap(), old);
        let restored = store.read_pointer().unwrap().unwrap();
        assert_eq!(restored.version, "0.30.0");
        assert_eq!(restored.sha256, compute_sha256_hex(&bytes));
        assert!(restored.previous.is_none());
        assert!(matches!(
            store.rollback(),
            Err(StoreError::NoPreviousVersion)
        ));
        assert_eq!(store.read_pointer().unwrap(), Some(restored));
    }
}
