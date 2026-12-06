//! Unix domain socket path resolution with macOS `sun_path` 104-byte limit safety.

use std::path::{Path, PathBuf};

use sha2::{Digest as _, Sha256};

/// Default filename for the resident-backend <-> UI IPC Unix domain socket.
pub const UI_SOCKET_FILENAME: &str = "ui.sock";

/// macOS `sockaddr_un.sun_path` fixed buffer size in bytes (including trailing NUL terminator).
pub const MACOS_SUN_PATH_LIMIT: usize = 104;

/// Maximum valid byte length for a Unix domain socket path on macOS (`sun_path` minus NUL byte).
pub const MAX_UNIX_SOCKET_PATH_BYTES: usize = MACOS_SUN_PATH_LIMIT - 1;

const FALLBACK_HASH_HEX_LEN: usize = 16;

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
#[must_use]
pub fn resolve_ui_socket_path_with_fallback_dir(data_dir: &Path, fallback_dir: &Path) -> PathBuf {
    let normalized_dir = normalize_path_components(data_dir);
    let candidate = normalized_dir.join(UI_SOCKET_FILENAME);
    if encoded_path_len(&candidate) <= MAX_UNIX_SOCKET_PATH_BYTES {
        return candidate;
    }

    let short_name = hashed_socket_filename(&normalized_dir);
    let normalized_fallback = normalize_path_components(fallback_dir);
    let in_fallback = normalized_fallback.join(&short_name);
    if encoded_path_len(&in_fallback) <= MAX_UNIX_SOCKET_PATH_BYTES {
        return in_fallback;
    }

    Path::new("/tmp").join(short_name)
}

fn normalize_path_components(path: &Path) -> PathBuf {
    // Rebuilding from `components()` strips redundant trailing/duplicate separators so
    // `/a/b/c/` and `/a/b/c` hash identically without touching the filesystem.
    path.components().collect()
}

fn hashed_socket_filename(normalized_data_dir: &Path) -> String {
    let digest = Sha256::digest(normalized_data_dir.as_os_str().as_encoded_bytes());
    let full_hex = hex::encode(digest);
    let short_hex = &full_hex[..FALLBACK_HASH_HEX_LEN];
    format!("mw-{short_hex}.sock")
}
