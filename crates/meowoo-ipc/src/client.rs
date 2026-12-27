//! Synchronous Unix-socket IPC client for `ui.sock`.
//!
//! Uses `std::os::unix::net::UnixStream` on lightweight background I/O threads so on-demand UI
//! window processes (`meowoo-window`) and ephemeral second-instance launchers (`meowoo`) do not
//! need a Tokio runtime.

use std::fs;
use std::io::{self, Read as _, Write as _};
use std::net::Shutdown;
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

use meowoo_model::{AppState, BackendEvent, Page, UiCommand};
use thiserror::Error;
use tracing::{debug, warn};

use crate::delivery::{EventQueue, WINDOW_EVENT_CAPACITY};
use crate::{
    ClientRole, FrameDecoder, IpcError, IpcMessage, WindowTarget, into_welcome_state, read_frame,
    validate_welcome, write_frame,
};

const COMMAND_CHANNEL_CAPACITY: usize = 128;
const EVENT_BACKLOG_CAPACITY: usize = 256;
const EVENT_RETRY_INTERVAL: Duration = Duration::from_millis(20);
const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const QUIT_FLUSH_WAIT_TIMEOUT: Duration = Duration::from_millis(250);

type SharedWakeFn = Arc<dyn Fn() + Send + Sync>;

/// Thread-safe UI waker callback registered by the window runtime.
pub type WakeCallback = Box<dyn Fn() + Send + Sync>;
/// One-shot callback registrar connecting the IPC reader thread to the UI waker.
pub type WakerRegistrar = Box<dyn FnOnce(WakeCallback) + Send>;
/// Callback invoked when the UI process requests quitting the resident app, flushing `UiCommand::Quit`.
pub type QuitFlushCallback = Box<dyn Fn() + Send + Sync>;

struct WakerState {
    wake: Option<SharedWakeFn>,
    pending: bool,
}

impl WakerState {
    const fn new() -> Self {
        Self {
            wake: None,
            pending: false,
        }
    }
}

/// Control notifications pushed by the resident backend over `ui.sock` outside [`BackendEvent`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WindowControlMessage {
    /// Resident daemon requested bringing the main window to the foreground (optionally on `page`).
    OpenMainWindow { page: Option<Page> },
    /// Resident daemon requested activating a specific window surface.
    ActivateWindow { target: Option<WindowTarget> },
    /// Resident daemon initiated a coordinated shutdown.
    Shutdown { reason: Option<String> },
    /// The underlying IPC connection closed.
    Disconnected,
}

/// Errors produced while connecting, handshaking, or sending requests to `ui.sock`.
#[derive(Debug, Error)]
pub enum IpcClientError {
    #[error("refused unsafe ipc socket path {}: {reason}", path.display())]
    UnsafeSocketPath { path: PathBuf, reason: String },
    #[error("ipc client io error: {0}")]
    Io(#[from] io::Error),
    #[error("ipc protocol error: {0}")]
    Protocol(#[from] IpcError),
    #[error("ipc server closed the connection before completing handshake")]
    HandshakeClosed,
    #[error("ipc server rejected handshake: {}", reason.as_deref().unwrap_or("no reason given"))]
    HandshakeRejected { reason: Option<String> },
}

struct ClientControl {
    stream: UnixStream,
    connected: AtomicBool,
    wake_cmd_tx: Weak<mpsc::SyncSender<UiCommand>>,
    quit_flushed: Mutex<bool>,
    quit_cvar: Condvar,
}

impl ClientControl {
    fn disconnect_now(&self) {
        if self.connected.swap(false, Ordering::SeqCst) {
            let _ = self.stream.shutdown(Shutdown::Both);
            if let Some(tx) = self.wake_cmd_tx.upgrade() {
                // The writer checks connected again before forwarding the command.
                let _ = tx.try_send(UiCommand::Quit);
            }
        }
    }

    fn disconnect_after_quit_flush(&self) {
        if let Ok(guard) = self.quit_flushed.lock()
            && !*guard
        {
            let _ = self
                .quit_cvar
                .wait_timeout_while(guard, QUIT_FLUSH_WAIT_TIMEOUT, |flushed| !*flushed);
        }
        self.disconnect_now();
    }

    fn mark_quit_flushed(&self) {
        if let Ok(mut guard) = self.quit_flushed.lock() {
            *guard = true;
            self.quit_cvar.notify_all();
        }
    }
}

/// Thread-safe handle to observe or terminate an active IPC UI window connection.
#[derive(Clone)]
pub struct IpcClientHandle {
    control: Arc<ClientControl>,
    // Only session handles keep the wake sender alive, so dropping them can close cmd_rx.
    _wake_cmd_tx: Arc<mpsc::SyncSender<UiCommand>>,
}

impl std::fmt::Debug for IpcClientHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IpcClientHandle")
            .field("connected", &self.is_connected())
            .finish()
    }
}

impl IpcClientHandle {
    /// Returns `true` while the IPC reader/writer loop has not observed disconnect.
    #[must_use]
    pub fn is_connected(&self) -> bool {
        self.control.connected.load(Ordering::Acquire)
    }

    /// Closes the underlying Unix socket immediately, waking both reader and writer threads and
    /// signaling EOF to the resident IPC server.
    pub fn disconnect(&self) {
        self.control.disconnect_now();
    }
}

/// Active UI-agnostic IPC session over `ui.sock`.
///
/// UI binaries (such as `meowoo-window`) adapt these channels into `meowoo_ui::UiBridge`.
pub struct IpcUiSession {
    /// Full authoritative [`AppState`] snapshot returned in the `Welcome` handshake frame.
    pub initial_state: AppState,
    /// Outbound command channel forwarded to the resident backend over `ui.sock`.
    pub command_tx: mpsc::SyncSender<UiCommand>,
    /// Inbound backend event channel received from the resident backend over `ui.sock`.
    pub event_rx: mpsc::Receiver<BackendEvent>,
    /// Out-of-band window control notifications (`OpenMainWindow`, `ActivateWindow`, `Shutdown`).
    pub control_rx: mpsc::Receiver<WindowControlMessage>,
    /// Registrar wiring the UI loop waker so incoming events/control messages wake rendering immediately.
    pub on_waker_ready: Option<WakerRegistrar>,
    /// Quit hook waiting briefly for a queued `UiCommand::Quit` frame to flush before disconnecting.
    pub on_quit_flush: Option<QuitFlushCallback>,
    /// Connection lifecycle handle.
    pub handle: IpcClientHandle,
    reader_thread: Option<JoinHandle<()>>,
    writer_thread: Option<JoinHandle<()>>,
}

/// Join handles for background IPC I/O threads after moving channels into a UI runtime.
pub struct IpcSessionThreads {
    handle: IpcClientHandle,
    reader_thread: Option<JoinHandle<()>>,
    writer_thread: Option<JoinHandle<()>>,
}

impl IpcSessionThreads {
    /// Disconnects the IPC socket immediately and joins both background I/O threads.
    pub fn disconnect_and_join(mut self) {
        self.handle.disconnect();
        if let Some(handle) = self.writer_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.reader_thread.take() {
            let _ = handle.join();
        }
    }
}

impl IpcUiSession {
    /// Splits out the background thread joiner so the caller can move channels into a UI runtime
    /// and cleanly join the I/O threads once the runtime exits.
    #[must_use]
    pub fn take_threads(&mut self) -> IpcSessionThreads {
        IpcSessionThreads {
            handle: self.handle.clone(),
            reader_thread: self.reader_thread.take(),
            writer_thread: self.writer_thread.take(),
        }
    }

    /// Disconnects the IPC session, drops the channels, and joins both I/O threads.
    pub fn disconnect_and_join(mut self) {
        let threads = self.take_threads();
        drop(self);
        threads.disconnect_and_join();
    }
}

/// Connects to `socket_path` as [`ClientRole::UiWindow`], performs the versioned handshake,
/// retrieves the initial [`AppState`] snapshot, and starts background reader/writer threads.
///
/// # Errors
/// Returns [`IpcClientError`] if the socket path is unsafe or unreachable, the handshake times
/// out, or the server rejects the protocol version / peer credentials.
pub fn connect_ui_session(socket_path: &Path) -> Result<IpcUiSession, IpcClientError> {
    connect_ui_session_with_timeout(socket_path, DEFAULT_HANDSHAKE_TIMEOUT)
}

/// Connects to `socket_path` as [`ClientRole::UiWindow`] using an explicit handshake timeout.
///
/// # Errors
/// Returns [`IpcClientError`] if connecting or handshaking fails.
pub fn connect_ui_session_with_timeout(
    socket_path: &Path,
    handshake_timeout: Duration,
) -> Result<IpcUiSession, IpcClientError> {
    let mut stream = connect_owned_socket(socket_path)?;
    stream.set_read_timeout(Some(handshake_timeout))?;
    stream.set_write_timeout(Some(handshake_timeout))?;

    write_frame(&mut stream, &IpcMessage::hello(ClientRole::UiWindow))?;
    stream.flush()?;

    let welcome_msg = match read_frame(&mut stream)? {
        Some(IpcMessage::Shutdown { reason }) => {
            return Err(IpcClientError::HandshakeRejected { reason });
        }
        Some(msg) => msg,
        None => return Err(IpcClientError::HandshakeClosed),
    };
    let initial_state = into_welcome_state(welcome_msg)?;

    stream.set_read_timeout(None)?;
    stream.set_write_timeout(Some(DEFAULT_WRITE_TIMEOUT))?;

    let read_stream = stream.try_clone()?;
    let mut write_stream = stream.try_clone()?;
    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(COMMAND_CHANNEL_CAPACITY);
    let wake_cmd_tx = Arc::new(cmd_tx.clone());
    let control = Arc::new(ClientControl {
        wake_cmd_tx: Arc::downgrade(&wake_cmd_tx),
        stream,
        connected: AtomicBool::new(true),
        quit_flushed: Mutex::new(false),
        quit_cvar: Condvar::new(),
    });

    let (writer_done, writer_closed) = mpsc::channel();
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(WINDOW_EVENT_CAPACITY);
    let (ctrl_tx, ctrl_rx) = mpsc::channel::<WindowControlMessage>();

    let waker_state = Arc::new(Mutex::new(WakerState::new()));

    let reader_control = Arc::clone(&control);
    let reader_waker = Arc::clone(&waker_state);
    let reader_thread = std::thread::Builder::new()
        .name("meowoo-ipc-reader".into())
        .spawn(move || {
            if let Err(err) = read_messages(read_stream, ev_tx, &ctrl_tx, &reader_waker)
                && reader_control.connected.load(Ordering::Acquire)
            {
                debug!(error = %err, "ipc reader terminated");
            }
            reader_control.disconnect_now();
            // Disconnected promises even cloned command senders can no longer enqueue.
            let _ = writer_closed.recv();
            let _ = ctrl_tx.send(WindowControlMessage::Disconnected);
            wake_ui(&reader_waker);
        })?;

    let writer_control = Arc::clone(&control);
    let writer_thread = match std::thread::Builder::new()
        .name("meowoo-ipc-writer".into())
        .spawn(move || {
            while writer_control.connected.load(Ordering::SeqCst) {
                // A raw command sender can outlive every handle and its wake sender.
                let cmd = match cmd_rx.recv_timeout(Duration::from_secs(1)) {
                    Ok(cmd) => cmd,
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                };
                if !writer_control.connected.load(Ordering::SeqCst) {
                    break;
                }
                let is_quit = matches!(cmd, UiCommand::Quit);
                let msg = IpcMessage::command(cmd);
                if let Err(err) = write_frame(&mut write_stream, &msg)
                    .and_then(|()| write_stream.flush().map_err(IpcError::Io))
                {
                    debug!(error = %err, "ipc writer terminated");
                    break;
                }
                if is_quit {
                    writer_control.mark_quit_flushed();
                }
            }
            drop(cmd_rx);
            let _ = writer_done.send(());
            // Always wake any `on_quit` waiter when the writer exits (even after an earlier I/O
            // error) so teardown never stalls for `QUIT_FLUSH_WAIT_TIMEOUT`.
            writer_control.mark_quit_flushed();
            writer_control.disconnect_now();
        }) {
        Ok(handle) => handle,
        Err(err) => {
            control.disconnect_now();
            let _ = reader_thread.join();
            return Err(IpcClientError::Io(err));
        }
    };

    let reg_waker = Arc::clone(&waker_state);
    let quit_control = Arc::clone(&control);

    Ok(IpcUiSession {
        initial_state,
        command_tx: cmd_tx,
        event_rx: ev_rx,
        control_rx: ctrl_rx,
        on_waker_ready: Some(Box::new(move |wake| {
            let shared_wake: SharedWakeFn = Arc::from(wake);
            let pending_wake = if let Ok(mut guard) = reg_waker.lock() {
                guard.wake = Some(Arc::clone(&shared_wake));
                std::mem::take(&mut guard.pending)
            } else {
                false
            };
            if pending_wake {
                shared_wake();
            }
        })),
        on_quit_flush: Some(Box::new(move || {
            quit_control.disconnect_after_quit_flush();
        })),
        handle: IpcClientHandle {
            control,
            _wake_cmd_tx: wake_cmd_tx,
        },
        reader_thread: Some(reader_thread),
        writer_thread: Some(writer_thread),
    })
}

fn read_messages(
    mut stream: UnixStream,
    events: mpsc::SyncSender<BackendEvent>,
    controls: &mpsc::Sender<WindowControlMessage>,
    waker: &Mutex<WakerState>,
) -> Result<(), IpcError> {
    let mut pending = EventQueue::new(1, EVENT_BACKLOG_CAPACITY);
    let mut decoder = FrameDecoder::new();
    let mut chunk = [0; 8192];
    let mut retrying = false;
    let mut wake = false;
    loop {
        while let Some(event) = pending.pop() {
            match events.try_send(*event) {
                Ok(()) => wake = true,
                Err(mpsc::TrySendError::Disconnected(_)) => return Ok(()),
                Err(mpsc::TrySendError::Full(event)) => {
                    pending.restore_front(event);
                    break;
                }
            }
        }
        if std::mem::take(&mut wake) {
            wake_ui(waker);
        }
        let Some(msg) = decoder.next_frame()? else {
            // Retry even on an idle socket. A timeout mid-frame must preserve the prefix.
            let needs_retry = !pending.is_empty();
            if needs_retry != retrying {
                stream.set_read_timeout(needs_retry.then_some(EVENT_RETRY_INTERVAL))?;
                retrying = needs_retry;
            }
            match stream.read(&mut chunk) {
                Ok(0) if decoder.is_empty() => return Ok(()),
                Ok(0) => return Err(IpcError::UnexpectedEof),
                Ok(n) => decoder.push(&chunk[..n]),
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err)
                    if retrying
                        && matches!(
                            err.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                        ) => {}
                Err(err) => return Err(err.into()),
            }
            continue;
        };
        match msg {
            IpcMessage::Event { event } => {
                if pending.push(event).is_err() {
                    warn!("disconnecting UI after reliable IPC event backlog overflow");
                    return Ok(());
                }
            }
            IpcMessage::OpenMainWindow { page } => {
                let _ = controls.send(WindowControlMessage::OpenMainWindow { page });
            }
            IpcMessage::ActivateWindow { target } => {
                let _ = controls.send(WindowControlMessage::ActivateWindow { target });
            }
            IpcMessage::Shutdown { reason } => {
                let _ = controls.send(WindowControlMessage::Shutdown { reason });
                return Ok(());
            }
            other => {
                debug!(
                    kind = other.kind_name(),
                    "ignoring unexpected ipc frame from server"
                );
                continue;
            }
        }
        wake = true;
    }
}

/// Connects to `socket_path` as [`ClientRole::Launcher`], validates the versioned handshake,
/// sends [`IpcMessage::OpenMainWindow`], and waits for the server to finish handling the request.
///
/// # Errors
/// Returns [`IpcClientError`] if the socket path is unsafe or unreachable, the handshake fails or
/// is rejected, or the request cannot be delivered within `timeout`.
pub fn send_open_main_window(
    socket_path: &Path,
    page: Option<Page>,
    timeout: Duration,
) -> Result<(), IpcClientError> {
    let mut stream = connect_owned_socket(socket_path)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;

    write_frame(&mut stream, &IpcMessage::hello(ClientRole::Launcher))?;
    stream.flush()?;

    match read_frame(&mut stream)? {
        Some(IpcMessage::Shutdown { reason }) => {
            return Err(IpcClientError::HandshakeRejected { reason });
        }
        Some(msg) => {
            validate_welcome(&msg)?;
        }
        None => return Err(IpcClientError::HandshakeClosed),
    }

    write_frame(&mut stream, &IpcMessage::OpenMainWindow { page })?;
    stream.flush()?;
    let _ = stream.shutdown(Shutdown::Write);

    // Wait for the server to read `OpenMainWindow`, dispatch it, and close the launcher stream.
    match read_frame(&mut stream) {
        Ok(_) => Ok(()),
        Err(IpcError::Io(err))
            if matches!(
                err.kind(),
                io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe
            ) =>
        {
            Ok(())
        }
        Err(err) => Err(IpcClientError::Protocol(err)),
    }
}

fn connect_owned_socket(socket_path: &Path) -> Result<UnixStream, IpcClientError> {
    let meta = fs::symlink_metadata(socket_path)?;
    if meta.file_type().is_symlink() {
        return Err(IpcClientError::UnsafeSocketPath {
            path: socket_path.to_path_buf(),
            reason: "path is a symlink".to_string(),
        });
    }
    if !meta.file_type().is_socket() {
        return Err(IpcClientError::UnsafeSocketPath {
            path: socket_path.to_path_buf(),
            reason: "path is not a Unix domain socket".to_string(),
        });
    }
    let expected_uid = nix::unistd::geteuid().as_raw();
    if meta.uid() != expected_uid {
        return Err(IpcClientError::UnsafeSocketPath {
            path: socket_path.to_path_buf(),
            reason: format!(
                "socket owned by uid {}, expected uid {expected_uid}",
                meta.uid()
            ),
        });
    }
    let stream = UnixStream::connect(socket_path)?;
    verify_server_uid(&stream, socket_path, expected_uid)?;
    Ok(stream)
}

fn verify_server_uid(
    stream: &UnixStream,
    path: &Path,
    expected_uid: u32,
) -> Result<(), IpcClientError> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let uid = nix::sys::socket::getsockopt(stream, nix::sys::socket::sockopt::PeerCredentials)
        .map_err(io::Error::from)?
        .uid();
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let uid = nix::unistd::getpeereid(stream)
        .map_err(io::Error::from)?
        .0
        .as_raw();
    if uid != expected_uid {
        return Err(IpcClientError::UnsafeSocketPath {
            path: path.to_path_buf(),
            reason: format!("server uid {uid}, expected uid {expected_uid}"),
        });
    }
    Ok(())
}

fn wake_ui(waker_state: &Mutex<WakerState>) {
    let wake = if let Ok(mut guard) = waker_state.lock() {
        if let Some(w) = guard.wake.as_ref() {
            Some(Arc::clone(w))
        } else {
            guard.pending = true;
            None
        }
    } else {
        None
    };
    if let Some(wake) = wake {
        wake();
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixListener;

    use super::*;

    #[test]
    fn connected_socket_must_have_the_expected_server_uid() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("ui.sock");
        let _listener = UnixListener::bind(&path).unwrap();
        let stream = connect_owned_socket(&path).unwrap();
        let other = nix::unistd::geteuid().as_raw() ^ 1;
        assert!(matches!(
            verify_server_uid(&stream, &path, other),
            Err(IpcClientError::UnsafeSocketPath { .. })
        ));
    }

    #[test]
    fn disconnect_and_join_does_not_deadlock_while_command_tx_clone_is_alive() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sock = tmp.path().join("ui.sock");
        let listener = UnixListener::bind(&sock).expect("bind");

        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let _ = read_frame(&mut stream);
            write_frame(&mut stream, &IpcMessage::welcome(AppState::default())).expect("welcome");
            stream.flush().expect("flush");
            // Keep server open until client closes; confirm no spurious Quit command is written.
            let frame = read_frame(&mut stream).ok().flatten();
            assert!(
                frame.is_none(),
                "disconnect wakeup must not write sentinel command, got {frame:?}"
            );
        });

        let mut session = connect_ui_session_with_timeout(&sock, Duration::from_secs(2))
            .expect("connect ui session");
        let leaked_cmd_tx = session.command_tx.clone();
        let threads = session.take_threads();

        let (done_tx, done_rx) = mpsc::channel();
        let joiner = std::thread::spawn(move || {
            threads.disconnect_and_join();
            let _ = done_tx.send(());
        });

        done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("disconnect_and_join must not deadlock while command_tx clone is alive");
        joiner.join().expect("joiner");
        drop(leaked_cmd_tx);
        drop(session);
        server.join().expect("server");
    }

    #[test]
    fn shutdown_and_disconnected_are_never_dropped_after_control_burst() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sock = tmp.path().join("ui.sock");
        let listener = UnixListener::bind(&sock).expect("bind");

        let (done_tx, done_rx) = mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let _ = read_frame(&mut stream);
            write_frame(&mut stream, &IpcMessage::welcome(AppState::default())).expect("welcome");
            for _ in 0..100 {
                write_frame(&mut stream, &IpcMessage::OpenMainWindow { page: None })
                    .expect("open main");
            }
            write_frame(
                &mut stream,
                &IpcMessage::Shutdown {
                    reason: Some("upgrade".into()),
                },
            )
            .expect("shutdown");
            stream.flush().expect("flush");
            let _ = done_rx.recv_timeout(Duration::from_secs(2));
        });

        let session = connect_ui_session_with_timeout(&sock, Duration::from_secs(2))
            .expect("connect ui session");

        let mut open_count = 0usize;
        let mut saw_shutdown = false;
        let mut saw_disconnected = false;
        while let Ok(msg) = session.control_rx.recv_timeout(Duration::from_secs(2)) {
            match msg {
                WindowControlMessage::OpenMainWindow { .. } => open_count += 1,
                WindowControlMessage::Shutdown { reason } => {
                    assert_eq!(reason.as_deref(), Some("upgrade"));
                    saw_shutdown = true;
                }
                WindowControlMessage::Disconnected => {
                    saw_disconnected = true;
                    break;
                }
                WindowControlMessage::ActivateWindow { .. } => {}
            }
        }
        assert_eq!(open_count, 100);
        assert!(saw_shutdown, "Shutdown must never be dropped");
        assert!(saw_disconnected, "Disconnected must never be dropped");
        let _ = done_tx.send(());
        session.disconnect_and_join();
        server.join().expect("server");
    }
}
