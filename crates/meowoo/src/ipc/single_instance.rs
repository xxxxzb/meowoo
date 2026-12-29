//! `flock` + `ui.sock` liveness-probe single-instance lock independent of `rune::single_instance`.
//!
//! - The primary resident instance holds an exclusive advisory `flock` on `<data_dir>/meowoo.lock`
//!   for its entire lifetime. Keeping the lock file on disk (never unlinking it on drop) prevents
//!   the classic POSIX inode-replacement race.
//! - A secondary background launch without a page exits quietly. Other secondary launches
//!   probe `ui.sock` and deliver [`meowoo_ipc::IpcMessage::OpenMainWindow`].
//! - If a crashed primary left behind a stale `ui.sock`, the new primary verifies the socket is
//!   unreachable, removes the stale socket file safely (refusing symlinks/non-sockets), and takes
//!   ownership.

use std::fs::{File, TryLockError};
use std::io::{self, Write as _};
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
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

/// Returns no guard when an existing instance handles this launch.
///
/// # Errors
/// Returns [`SingleInstanceError`] for unsafe paths, I/O failures or a failed foreground handoff.
pub fn acquire_for_launch(
    data_dir: &Path,
    page: Option<Page>,
    background: bool,
) -> Result<Option<SingleInstanceGuard>, SingleInstanceError> {
    let socket_path = resolve_ui_socket_path(data_dir);
    acquire(
        data_dir,
        &socket_path,
        page,
        DEFAULT_PROBE_TIMEOUT,
        background,
    )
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
    Ok(
        match acquire(data_dir, socket_path, page, probe_timeout, false)? {
            Some(guard) => SingleInstanceOutcome::Acquired(guard),
            None => SingleInstanceOutcome::NotifiedExisting,
        },
    )
}

fn acquire(
    data_dir: &Path,
    socket_path: &Path,
    page: Option<Page>,
    probe_timeout: Duration,
    background: bool,
) -> Result<Option<SingleInstanceGuard>, SingleInstanceError> {
    meowoo_core_manager::paths::ensure_owned_dir(data_dir)?;
    let lock_path = data_dir.join(LOCK_FILENAME);
    let mut file = match crate::private_file::open_lock(&lock_path) {
        Err(err) if err.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) => {
            return Err(SingleInstanceError::SymlinkLockPath(lock_path));
        }
        result => result?,
    };
    let try_lock = || match file.try_lock() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(err)) => Err(SingleInstanceError::Io(err)),
    };
    let mut primary = try_lock()?;
    if background && page.is_none() && !primary {
        return Ok(None);
    }
    let start = Instant::now();
    let remaining = || probe_timeout.saturating_sub(start.elapsed());
    loop {
        let (stale_candidate, wait) = if primary {
            let Some(meta) = crate::private_file::metadata_if_present(socket_path)? else {
                break;
            };
            if !meta.file_type().is_socket() {
                return Err(SingleInstanceError::InvalidSocketPath(socket_path.into()));
            }
            (Some((meta.dev(), meta.ino())), STALE_SOCKET_PROBE_TIMEOUT)
        } else {
            let wait = remaining().clamp(Duration::from_millis(50), MAX_SINGLE_PROBE_ATTEMPT);
            (None, wait)
        };
        let err = match send_open_main_window(socket_path, page, wait) {
            Ok(()) => {
                info!(socket = %socket_path.display(), "forwarded OpenMainWindow to existing instance");
                return Ok(None);
            }
            Err(
                err @ (IpcClientError::HandshakeRejected { .. }
                | IpcClientError::UnsafeSocketPath { .. }
                | IpcClientError::Protocol(IpcError::VersionMismatch { .. })),
            ) => return Err(err.into()),
            Err(err) => err,
        };
        if let Some(identity) = stale_candidate {
            if is_definitively_stale_socket_error(&err) {
                debug!(socket = %socket_path.display(), error = %err, "removing stale ui.sock");
                super::remove_same_socket(socket_path, identity)?;
                break;
            }
        } else {
            primary = try_lock()?;
            if primary {
                continue;
            }
            let delay = PROBE_RETRY_INTERVAL.min(remaining());
            if !delay.is_zero() {
                thread::sleep(delay);
                continue;
            }
        }
        warn!(
            socket = %socket_path.display(), error = %err,
            "existing ui.sock unreachable; refusing to unlink"
        );
        return Err(SingleInstanceError::AlreadyRunningUnreachable {
            socket_path: socket_path.into(),
            reason: err.to_string(),
        });
    }
    // This descriptor was freshly opened at offset zero. Never unlink the locked inode.
    let _ = file.set_len(0);
    let _ = writeln!(file, "{}", std::process::id());
    let _ = file.flush();
    Ok(Some(SingleInstanceGuard {
        _lock_file: file,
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
