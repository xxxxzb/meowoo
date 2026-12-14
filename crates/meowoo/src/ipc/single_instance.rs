//! `flock` + `ui.sock` liveness-probe single-instance lock independent of `rune::single_instance`.
//!
//! - The primary resident instance holds an exclusive advisory `flock` on `<data_dir>/meowoo.lock`
//!   for its entire lifetime. Keeping the lock file on disk (never unlinking it on drop) prevents
//!   the classic POSIX inode-replacement race.
//! - A secondary launch observes `TryLockError::WouldBlock`, probes `ui.sock`, delivers
//!   [`meowoo_ipc::IpcMessage::OpenMainWindow`], and exits immediately.
//! - If a crashed primary left behind a stale `ui.sock`, the new primary verifies the socket is
//!   unreachable, removes the stale socket file safely (refusing symlinks/non-sockets), and takes
//!   ownership.

use std::fs::{self, File, OpenOptions, Permissions, TryLockError};
use std::io::{self, Seek as _, SeekFrom, Write as _};
use std::os::unix::fs::{FileTypeExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use meowoo_ipc::{IpcClientError, IpcError, resolve_ui_socket_path, send_open_main_window};
use meowoo_model::Page;
use thiserror::Error;
use tracing::{debug, info, warn};

/// Lock file created inside `data_dir` to coordinate the single resident Meowoo instance.
pub const LOCK_FILENAME: &str = "meowoo.lock";

const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_millis(1500);
const STALE_SOCKET_PROBE_TIMEOUT: Duration = Duration::from_millis(250);
const PROBE_RETRY_INTERVAL: Duration = Duration::from_millis(25);
const MAX_SINGLE_PROBE_ATTEMPT: Duration = Duration::from_millis(300);

/// Darwin `O_NOFOLLOW` flag (`<sys/fcntl.h>`) so `open(2)` atomically refuses symlinks (`ELOOP`).
#[cfg(target_os = "macos")]
const O_NOFOLLOW: i32 = 0x0100;

/// Guard holding the exclusive `flock` for the primary resident Meowoo instance.
///
/// Dropping the guard closes the underlying file descriptor and atomically releases the lock.
#[derive(Debug)]
pub struct SingleInstanceGuard {
    _lock_file: File,
    lock_path: PathBuf,
}

impl SingleInstanceGuard {
    /// Returns the path of the held lock file.
    #[must_use]
    pub fn lock_path(&self) -> &Path {
        &self.lock_path
    }
}

/// Result of attempting to become the primary Meowoo instance.
#[derive(Debug)]
pub enum SingleInstanceOutcome {
    /// Exclusive lock acquired; caller is the primary resident instance.
    Acquired(SingleInstanceGuard),
    /// Another live instance is running and has already received `OpenMainWindow`; caller should exit.
    NotifiedExisting,
}

/// Errors returned by [`acquire_single_instance`] or [`acquire_single_instance_with_socket`].
#[derive(Debug, Error)]
pub enum SingleInstanceError {
    #[error("refused symlink lock file path: {}", .0.display())]
    SymlinkLockPath(PathBuf),
    #[error("refused non-socket or symlink ipc socket path: {}", .0.display())]
    InvalidSocketPath(PathBuf),
    #[error("failed to notify existing instance via ipc: {0}")]
    NotifyFailed(#[from] IpcClientError),
    #[error(
        "another instance holds the lock, but {} remained unreachable: {reason}",
        socket_path.display()
    )]
    AlreadyRunningUnreachable {
        socket_path: PathBuf,
        reason: String,
    },
    #[error("single-instance lock io error: {0}")]
    Io(#[from] io::Error),
}

/// Acquires the single-instance lock for `data_dir` using its resolved `ui.sock` path, or forwards
/// `OpenMainWindow { page }` to the already-running primary instance.
///
/// # Errors
/// Returns [`SingleInstanceError`] on unsafe paths, I/O errors, protocol rejection, or when
/// another instance holds the lock without a reachable `ui.sock`.
pub fn acquire_single_instance(
    data_dir: &Path,
    page: Option<Page>,
) -> Result<SingleInstanceOutcome, SingleInstanceError> {
    let socket_path = resolve_ui_socket_path(data_dir);
    acquire_single_instance_with_socket(data_dir, &socket_path, page, DEFAULT_PROBE_TIMEOUT)
}

/// Acquires the single-instance lock for `data_dir` against an explicit `socket_path` and
/// liveness-probe timeout.
///
/// # Errors
/// Returns [`SingleInstanceError`] on unsafe paths, I/O errors, protocol rejection, or when
/// another instance holds the lock without a reachable `ui.sock`.
pub fn acquire_single_instance_with_socket(
    data_dir: &Path,
    socket_path: &Path,
    page: Option<Page>,
    probe_timeout: Duration,
) -> Result<SingleInstanceOutcome, SingleInstanceError> {
    fs::create_dir_all(data_dir)?;
    let lock_path = data_dir.join(LOCK_FILENAME);
    let lock_file = open_private_lock_file(&lock_path)?;

    match lock_file.try_lock() {
        Ok(()) => finalize_primary_lock(lock_file, lock_path, socket_path, page),
        Err(TryLockError::WouldBlock) => {
            notify_existing_or_takeover(lock_file, lock_path, socket_path, page, probe_timeout)
        }
        Err(TryLockError::Error(err)) => Err(SingleInstanceError::Io(err)),
    }
}

fn finalize_primary_lock(
    mut lock_file: File,
    lock_path: PathBuf,
    socket_path: &Path,
    page: Option<Page>,
) -> Result<SingleInstanceOutcome, SingleInstanceError> {
    match fs::symlink_metadata(socket_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_socket() {
                return Err(SingleInstanceError::InvalidSocketPath(
                    socket_path.to_path_buf(),
                ));
            }
            match send_open_main_window(socket_path, page, STALE_SOCKET_PROBE_TIMEOUT) {
                Ok(()) => {
                    info!(
                        socket = %socket_path.display(),
                        "discovered live ui.sock during lock probe; forwarded OpenMainWindow"
                    );
                    return Ok(SingleInstanceOutcome::NotifiedExisting);
                }
                Err(
                    err @ (IpcClientError::HandshakeRejected { .. }
                    | IpcClientError::UnsafeSocketPath { .. }
                    | IpcClientError::Protocol(IpcError::VersionMismatch { .. })),
                ) => {
                    return Err(SingleInstanceError::NotifyFailed(err));
                }
                Err(err) if is_definitively_stale_socket_error(&err) => {
                    debug!(
                        socket = %socket_path.display(),
                        error = %err,
                        "removing stale ui.sock left by previous crashed instance"
                    );
                    if let Err(remove_err) = fs::remove_file(socket_path)
                        && remove_err.kind() != io::ErrorKind::NotFound
                    {
                        return Err(SingleInstanceError::Io(remove_err));
                    }
                }
                Err(err) => {
                    warn!(
                        socket = %socket_path.display(),
                        error = %err,
                        "existing ui.sock did not reject connection cleanly; refusing to unlink"
                    );
                    return Err(SingleInstanceError::AlreadyRunningUnreachable {
                        socket_path: socket_path.to_path_buf(),
                        reason: err.to_string(),
                    });
                }
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(SingleInstanceError::Io(err)),
    }

    write_lock_pid(&mut lock_file);
    Ok(SingleInstanceOutcome::Acquired(SingleInstanceGuard {
        _lock_file: lock_file,
        lock_path,
    }))
}

fn is_definitively_stale_socket_error(err: &IpcClientError) -> bool {
    let (IpcClientError::Io(io_err) | IpcClientError::Protocol(IpcError::Io(io_err))) = err else {
        return false;
    };
    matches!(
        io_err.kind(),
        io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
    )
}

fn notify_existing_or_takeover(
    lock_file: File,
    lock_path: PathBuf,
    socket_path: &Path,
    page: Option<Page>,
    probe_timeout: Duration,
) -> Result<SingleInstanceOutcome, SingleInstanceError> {
    let deadline = Instant::now() + probe_timeout;

    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let attempt_timeout = remaining
            .min(MAX_SINGLE_PROBE_ATTEMPT)
            .max(Duration::from_millis(50));

        let last_reason = match send_open_main_window(socket_path, page, attempt_timeout) {
            Ok(()) => {
                info!(
                    socket = %socket_path.display(),
                    "forwarded OpenMainWindow to already-running primary instance"
                );
                return Ok(SingleInstanceOutcome::NotifiedExisting);
            }
            Err(
                err @ (IpcClientError::HandshakeRejected { .. }
                | IpcClientError::UnsafeSocketPath { .. }
                | IpcClientError::Protocol(IpcError::VersionMismatch { .. })),
            ) => {
                return Err(SingleInstanceError::NotifyFailed(err));
            }
            Err(err) => err.to_string(),
        };

        // If the previous primary exited while we were probing, take over cleanly.
        match lock_file.try_lock() {
            Ok(()) => return finalize_primary_lock(lock_file, lock_path, socket_path, page),
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(err)) => return Err(SingleInstanceError::Io(err)),
        }

        let now = Instant::now();
        if now >= deadline {
            warn!(
                socket = %socket_path.display(),
                reason = %last_reason,
                "single-instance lock is held but ui.sock is unreachable"
            );
            return Err(SingleInstanceError::AlreadyRunningUnreachable {
                socket_path: socket_path.to_path_buf(),
                reason: last_reason,
            });
        }

        thread::sleep(PROBE_RETRY_INTERVAL.min(deadline.saturating_duration_since(now)));
    }
}

fn open_private_lock_file(path: &Path) -> Result<File, SingleInstanceError> {
    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        return Err(SingleInstanceError::SymlinkLockPath(path.to_path_buf()));
    }

    let mut opts = OpenOptions::new();
    opts.create(true).read(true).write(true).mode(0o600);
    #[cfg(target_os = "macos")]
    opts.custom_flags(O_NOFOLLOW);

    let file = opts.open(path).map_err(|err| {
        #[cfg(target_os = "macos")]
        if err.raw_os_error() == Some(62) {
            // Darwin ELOOP when O_NOFOLLOW encounters a symlink race.
            return SingleInstanceError::SymlinkLockPath(path.to_path_buf());
        }
        SingleInstanceError::Io(err)
    })?;
    file.set_permissions(Permissions::from_mode(0o600))?;
    Ok(file)
}

fn write_lock_pid(file: &mut File) {
    let _ = file.seek(SeekFrom::Start(0));
    let _ = file.set_len(0);
    let _ = writeln!(file, "{}", std::process::id());
    let _ = file.flush();
}
