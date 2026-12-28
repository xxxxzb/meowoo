//! Unix domain socket path resolution with macOS `sun_path` 104-byte limit safety.

use std::path::{Path, PathBuf};

use sha2::{Digest as _, Sha256};

/// Default filename for the resident-backend <-> UI IPC Unix domain socket.
pub const UI_SOCKET_FILENAME: &str = "ui.sock";

/// macOS `sockaddr_un.sun_path` fixed buffer size in bytes (including trailing NUL terminator).
pub const MACOS_SUN_PATH_LIMIT: usize = 104;

/// Maximum valid byte length for a Unix domain socket path on macOS (`sun_path` minus NUL byte).
pub const MAX_UNIX_SOCKET_PATH_BYTES: usize = MACOS_SUN_PATH_LIMIT - 1;

const FALLBACK_HASH_BYTES: usize = 8;

/// Returns the encoded OS-byte length of `path`.
#[must_use]
pub fn encoded_path_len(path: &Path) -> usize {
    path.as_os_str().as_encoded_bytes().len()
}

/// Resolves the IPC socket path for `data_dir`, defaulting to `<data_dir>/ui.sock`.
///
/// When `<data_dir>/ui.sock` exceeds macOS's 104-byte `sockaddr_un.sun_path` limit (103 path bytes
/// plus NUL terminator), falls back deterministically to a short SHA-256-hashed socket filename in
/// `std::env::temp_dir()` (or `/tmp` if the temp dir itself would overflow `sun_path`).
#[must_use]
pub fn resolve_ui_socket_path(data_dir: &Path) -> PathBuf {
    resolve_ui_socket_path_with_fallback_dir(data_dir, &std::env::temp_dir())
}

/// Deterministic variant of [`resolve_ui_socket_path`] with an explicit fallback directory.
///
/// Guarantees that on Unix the returned path is at most [`MAX_UNIX_SOCKET_PATH_BYTES`] (103 bytes)
/// so `UnixListener::bind` never fails with `ENAMETOOLONG` under deep `MEOWOO_DATA_DIR` paths.
/// Includes the current effective UID in the fallback filename to prevent naming collisions between users.
#[must_use]
pub fn resolve_ui_socket_path_with_fallback_dir(data_dir: &Path, fallback_dir: &Path) -> PathBuf {
    #[cfg(unix)]
    let uid = Some(nix::unistd::geteuid().as_raw());
    #[cfg(not(unix))]
    let uid = None;
    resolve_ui_socket_path_for_uid(data_dir, fallback_dir, uid)
}

fn resolve_ui_socket_path_for_uid(
    data_dir: &Path,
    fallback_dir: &Path,
    uid: Option<u32>,
) -> PathBuf {
    // Strip redundant separators without following symlinks or resolving "..".
    let normalized: PathBuf = data_dir.components().collect();
    let candidate = normalized.join(UI_SOCKET_FILENAME);
    if encoded_path_len(&candidate) <= MAX_UNIX_SOCKET_PATH_BYTES {
        return candidate;
    }

    let short_name = hashed_socket_filename(&normalized, uid);
    let mut fallback: PathBuf = fallback_dir.components().collect();
    fallback.push(&short_name);
    if encoded_path_len(&fallback) <= MAX_UNIX_SOCKET_PATH_BYTES {
        fallback
    } else {
        Path::new("/tmp").join(short_name)
    }
}

fn hashed_socket_filename(normalized_data_dir: &Path, uid: Option<u32>) -> String {
    let digest = Sha256::digest(normalized_data_dir.as_os_str().as_encoded_bytes());
    let short_hex = hex::encode(&digest[..FALLBACK_HASH_BYTES]);
    match uid {
        Some(uid) => format!("mw-{uid}-{short_hex}.sock"),
        None => format!("mw-{short_hex}.sock"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unicode_paths_keep_the_existing_normalized_socket_name() {
        let data = PathBuf::from(format!("/tmp//{}/", "猫".repeat(45)));
        let path = resolve_ui_socket_path_for_uid(&data, Path::new("/tmp//ipc/"), Some(501));
        assert_eq!(path.as_os_str(), "/tmp/ipc/mw-501-e3821252093784d8.sock");
        let fallback = resolve_ui_socket_path_for_uid(&data, &data, None);
        assert_eq!(fallback.as_os_str(), "/tmp/mw-e3821252093784d8.sock");
    }

    #[test]
    fn fallback_socket_path_includes_uid_and_stays_under_sun_path_limit() {
        let long_dir = PathBuf::from(format!("/tmp/{}", "a".repeat(120)));
        let uid_a = resolve_ui_socket_path_for_uid(&long_dir, Path::new("/tmp"), Some(501));
        let uid_b = resolve_ui_socket_path_for_uid(&long_dir, Path::new("/tmp"), Some(502));
        let uid_max = resolve_ui_socket_path_for_uid(&long_dir, Path::new("/tmp"), Some(u32::MAX));

        assert_ne!(uid_a, uid_b, "different UIDs must not collide in /tmp");
        assert!(
            uid_a
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|name| name.starts_with("mw-501-")),
            "expected uid prefix in fallback name, got {}",
            uid_a.display()
        );
        assert!(encoded_path_len(&uid_a) <= MAX_UNIX_SOCKET_PATH_BYTES);
        assert!(encoded_path_len(&uid_max) <= MAX_UNIX_SOCKET_PATH_BYTES);
    }
}
