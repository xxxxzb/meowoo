//! Synchronous Unix-socket IPC client for `ui.sock`.
//!
//! Uses `std::os::unix::net::UnixStream` on lightweight background I/O threads so on-demand UI
//! window processes (`meowoo-window`) and ephemeral second-instance launchers (`meowoo`) do not
//! need a Tokio runtime.

use std::fs;
use std::io::ErrorKind::{BrokenPipe, ConnectionReset, Interrupted, TimedOut, WouldBlock};
use std::io::{self, Read as _, Write as _};
use std::net::Shutdown;
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

use meowoo_model::{AppState, BackendEvent, Page, UiCommand};
use thiserror::Error;
use tracing::{debug, warn};

use crate::delivery::{EventQueue, WINDOW_EVENT_CAPACITY};
use crate::{
    ClientRole, FrameDecoder, IpcError, IpcMessage, WindowTarget, into_welcome_box, read_frame,
    write_frame,
};

const COMMAND_CHANNEL_CAPACITY: usize = 128;
const EVENT_BACKLOG_CAPACITY: usize = 256;
const EVENT_RETRY_INTERVAL: Duration = Duration::from_millis(20);
pub const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const QUIT_FLUSH_WAIT_TIMEOUT: Duration = Duration::from_millis(250);

/// Thread-safe UI waker callback registered by the window runtime.
pub type WakeCallback = Box<dyn Fn() + Send + Sync>;
/// One-shot callback registrar connecting the IPC reader thread to the UI waker.
pub type WakerRegistrar = Box<dyn FnOnce(WakeCallback) + Send>;
/// Callback invoked when the UI process requests quitting the resident app, flushing `UiCommand::Quit`.
pub type QuitFlushCallback = Box<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct WakerState {
    callback: OnceLock<WakeCallback>,
    pending: Mutex<bool>,
}

/// Coalesces notifications before registration, then invokes the immutable callback directly.
pub fn ui_waker(upstream: Option<WakerRegistrar>) -> (impl Fn() + Send + Sync, WakerRegistrar) {
    let state = Arc::new(WakerState::default());
    let slot = Arc::clone(&state);
    let notify = move || {
        if slot.callback.get().is_none()
            && let Ok(mut pending) = slot.pending.lock()
            && slot.callback.get().is_none()
        {
            *pending = true;
            return;
        }
        slot.callback.wait()();
    };
    let register = move |wake: WakeCallback| {
        let _ = state.callback.set(wake);
        if state.pending.lock().is_ok_and(|pending| *pending) {
            state.callback.wait()();
        }
        if let Some(reg) = upstream {
            reg(Box::new(move || state.callback.wait()()));
        }
    };
    (notify, Box::new(register))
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
pub struct IpcUiSession<C = WindowControlMessage> {
    /// Full authoritative [`AppState`] snapshot returned in the `Welcome` handshake frame.
    pub initial_state: AppState,
    /// Outbound command channel forwarded to the resident backend over `ui.sock`.
    pub command_tx: mpsc::SyncSender<UiCommand>,
    /// Inbound backend event channel received from the resident backend over `ui.sock`.
    pub event_rx: mpsc::Receiver<BackendEvent>,
    /// Out-of-band window control notifications (`OpenMainWindow`, `ActivateWindow`, `Shutdown`).
    pub control_rx: mpsc::Receiver<C>,
    /// Registrar wiring the UI loop waker so incoming events/control messages wake rendering immediately.
    pub on_waker_ready: Option<WakerRegistrar>,
    /// Quit hook waiting briefly for a queued `UiCommand::Quit` frame to flush before disconnecting.
    pub on_quit_flush: Option<QuitFlushCallback>,
    /// Connection lifecycle handle.
    pub handle: IpcClientHandle,
    reader: Option<JoinHandle<()>>,
}

/// Join handles for background IPC I/O threads after moving channels into a UI runtime.
pub struct IpcSessionThreads {
    handle: IpcClientHandle,
    reader: Option<JoinHandle<()>>,
}

impl IpcSessionThreads {
    /// Disconnects the IPC socket immediately and joins both background I/O threads.
    pub fn disconnect_and_join(self) {
        self.handle.disconnect();
        if let Some(reader) = self.reader {
            let _ = reader.join();
        }
    }
}

impl<C> IpcUiSession<C> {
    /// Splits out the background thread joiner so the caller can move channels into a UI runtime
    /// and cleanly join the I/O threads once the runtime exits.
    #[must_use]
    pub fn take_threads(&mut self) -> IpcSessionThreads {
        IpcSessionThreads {
            handle: self.handle.clone(),
            reader: self.reader.take(),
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
    connect_ui_session_with_controls(socket_path, handshake_timeout, Some)
}

/// Projects controls on the IPC reader before waking the UI. The projection must not block.
/// The last notification is always Disconnected, including after an explicit Shutdown.
pub fn connect_ui_session_with_controls<C: Send + 'static>(
    socket_path: &Path,
    handshake_timeout: Duration,
    mut project: impl FnMut(WindowControlMessage) -> Option<C> + Send + 'static,
) -> Result<IpcUiSession<C>, IpcClientError> {
    let (stream, initial_state) = handshake(socket_path, ClientRole::UiWindow, handshake_timeout)?;
    stream.set_read_timeout(None)?;
    stream.set_write_timeout(Some(DEFAULT_WRITE_TIMEOUT))?;

    let (command_tx, cmd_rx) = mpsc::sync_channel(COMMAND_CHANNEL_CAPACITY);
    let wake_cmd_tx = Arc::new(command_tx.clone());
    let control = Arc::new(ClientControl {
        wake_cmd_tx: Arc::downgrade(&wake_cmd_tx),
        stream,
        connected: AtomicBool::new(true),
    });

    let (flushed, quit) = mpsc::sync_channel::<()>(0);
    let quit = Mutex::new(quit);
    let writer_control = Arc::clone(&control);
    let writer = std::thread::Builder::new()
        .name("meowoo-ipc-writer".into())
        .spawn(move || {
            let mut flushed = Some(flushed);
            let mut stream = &writer_control.stream;
            while writer_control.connected.load(Ordering::Acquire) {
                // A raw command sender can outlive every handle and its wake sender.
                let cmd = match cmd_rx.recv_timeout(Duration::from_secs(1)) {
                    Ok(cmd) if writer_control.connected.load(Ordering::Acquire) => cmd,
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    _ => break,
                };
                let is_quit = matches!(cmd, UiCommand::Quit);
                if let Err(err) = write_frame(&mut stream, &IpcMessage::command(cmd))
                    .and_then(|()| stream.flush().map_err(IpcError::Io))
                {
                    debug!(error = %err, "ipc writer terminated");
                    break;
                }
                if is_quit {
                    drop(flushed.take());
                }
            }
            writer_control.disconnect_now();
        })?;
    let (ev_tx, event_rx) = mpsc::sync_channel(WINDOW_EVENT_CAPACITY);
    let (ctrl_tx, control_rx) = mpsc::channel();

    let (wake, register) = ui_waker(None);

    let reader_control = Arc::clone(&control);
    let reader = std::thread::Builder::new()
        .name("meowoo-ipc-reader".into())
        .spawn(move || {
            let mut deliver = |message| {
                if let Some(control) = project(message) {
                    let _ = ctrl_tx.send(control);
                }
            };
            // Even a panicking UI callback must not leave the command writer running.
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                read_messages(&reader_control.stream, ev_tx, &mut deliver, &wake)
            }));
            if let Ok(Err(err)) = &result
                && reader_control.connected.load(Ordering::Acquire)
            {
                debug!(error = %err, "ipc reader terminated");
            }
            reader_control.disconnect_now();
            // Disconnected promises even cloned command senders can no longer enqueue.
            let _ = writer.join();
            deliver(WindowControlMessage::Disconnected);
            wake();
            if let Err(panic) = result {
                std::panic::resume_unwind(panic);
            }
        })
        .inspect_err(|_| control.disconnect_now())?;

    let quit_control = Arc::clone(&control);

    Ok(IpcUiSession {
        initial_state: *initial_state,
        command_tx,
        event_rx,
        control_rx,
        on_waker_ready: Some(register),
        on_quit_flush: Some(Box::new(move || {
            // Dropping the sender signals either a flushed Quit or writer termination.
            if let Ok(quit) = quit.lock() {
                let _ = quit.recv_timeout(QUIT_FLUSH_WAIT_TIMEOUT);
            }
            quit_control.disconnect_now();
        })),
        handle: IpcClientHandle {
            control,
            _wake_cmd_tx: wake_cmd_tx,
        },
        reader: Some(reader),
    })
}

fn read_messages(
    mut stream: &UnixStream,
    events: mpsc::SyncSender<BackendEvent>,
    mut control: impl FnMut(WindowControlMessage),
    waker: &impl Fn(),
) -> Result<(), IpcError> {
    use IpcMessage::*;
    use WindowControlMessage as Control;

    let mut pending = EventQueue::new(1, EVENT_BACKLOG_CAPACITY);
    let mut decoder = FrameDecoder::new();
    let mut chunk = [0; 8192];
    let mut retrying = false;
    let mut wake = false;
    loop {
        while let Some(mut event) = pending.pop() {
            match events.try_send(*event) {
                Ok(()) => wake = true,
                Err(mpsc::TrySendError::Disconnected(_)) => return Ok(()),
                Err(mpsc::TrySendError::Full(value)) => {
                    *event = value;
                    pending.restore_front(event);
                    break;
                }
            }
        }
        if std::mem::take(&mut wake) {
            waker();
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
                Err(err) if err.kind() == Interrupted => {}
                Err(err) if retrying && matches!(err.kind(), WouldBlock | TimedOut) => {}
                Err(err) => return Err(err.into()),
            }
            continue;
        };
        match msg {
            Event { event } => {
                if pending.push(event).is_err() {
                    warn!("disconnecting UI after reliable IPC event backlog overflow");
                    return Ok(());
                }
            }
            OpenMainWindow { page } => control(Control::OpenMainWindow { page }),
            ActivateWindow { target } => control(Control::ActivateWindow { target }),
            Shutdown { reason } => {
                control(Control::Shutdown { reason });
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
    let (mut stream, _) = handshake(socket_path, ClientRole::Launcher, timeout)?;
    write_frame(&mut stream, &IpcMessage::OpenMainWindow { page })?;
    stream.flush()?;
    let _ = stream.shutdown(Shutdown::Write);

    // Wait for the server to read `OpenMainWindow`, dispatch it, and close the launcher stream.
    match read_frame(&mut stream) {
        Ok(_) => Ok(()),
        Err(IpcError::Io(err)) if matches!(err.kind(), ConnectionReset | BrokenPipe) => Ok(()),
        Err(err) => Err(IpcClientError::Protocol(err)),
    }
}

fn handshake(
    path: &Path,
    role: ClientRole,
    timeout: Duration,
) -> Result<(UnixStream, Box<AppState>), IpcClientError> {
    let mut stream = connect_owned_socket(path)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    write_frame(&mut stream, &IpcMessage::hello(role))?;
    stream.flush()?;
    match read_frame(&mut stream)? {
        Some(IpcMessage::Shutdown { reason }) => Err(IpcClientError::HandshakeRejected { reason }),
        Some(msg) => Ok((stream, into_welcome_box(msg)?)),
        None => Err(IpcClientError::HandshakeClosed),
    }
}

fn connect_owned_socket(socket_path: &Path) -> Result<UnixStream, IpcClientError> {
    let meta = fs::symlink_metadata(socket_path)?;
    let expected_uid = nix::unistd::geteuid().as_raw();
    let unsafe_path = |reason| IpcClientError::UnsafeSocketPath {
        path: socket_path.to_path_buf(),
        reason,
    };
    if meta.file_type().is_symlink() {
        return Err(unsafe_path("path is a symlink".into()));
    }
    if !meta.file_type().is_socket() {
        return Err(unsafe_path("path is not a Unix domain socket".into()));
    }
    if meta.uid() != expected_uid {
        return Err(unsafe_path(format!(
            "socket owned by uid {}, expected uid {expected_uid}",
            meta.uid()
        )));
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

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixListener;

    use super::*;

    #[test]
    fn nested_wakers_replay_pending_notifications_and_allow_reentry() {
        let (reader, register_reader) = ui_waker(None);
        let (forward, register) = ui_waker(Some(register_reader));
        let forward = Arc::new(forward);
        let callback_forward = Arc::downgrade(&forward);
        let (tx, rx) = mpsc::channel();
        let reentered = AtomicBool::new(false);
        reader();
        forward();
        forward();
        register(Box::new(move || {
            tx.send(()).unwrap();
            if !reentered.swap(true, Ordering::SeqCst) {
                callback_forward.upgrade().unwrap()();
            }
        }));
        assert_eq!(rx.try_iter().count(), 3);
        reader();
        forward();
        assert_eq!(rx.try_iter().count(), 2);
    }

    #[test]
    fn racing_registration_never_loses_a_wake_or_replays_it_twice() {
        use std::sync::{Barrier, atomic::AtomicUsize};
        for _ in 0..64 {
            let (notify, register) = ui_waker(None);
            let calls = Arc::new(AtomicUsize::new(0));
            let counter = Arc::clone(&calls);
            let start = Barrier::new(2);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    start.wait();
                    notify();
                });
                start.wait();
                register(Box::new(move || {
                    counter.fetch_add(1, Ordering::Relaxed);
                }));
            });
            assert_eq!(calls.load(Ordering::Relaxed), 1);
            notify();
            assert_eq!(calls.load(Ordering::Relaxed), 2);
        }
    }

    #[test]
    fn both_roles_reject_symlinks_and_wrong_file_types_before_handshake() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let link = dir.path().join("link");
        fs::write(&path, []).unwrap();
        std::os::unix::fs::symlink(&path, &link).unwrap();
        for role in [ClientRole::Launcher, ClientRole::UiWindow] {
            for (path, expected) in [
                (&path, "path is not a Unix domain socket"),
                (&link, "path is a symlink"),
            ] {
                assert!(matches!(handshake(path, role, DEFAULT_HANDSHAKE_TIMEOUT),
                    Err(IpcClientError::UnsafeSocketPath { path: refused, reason }) if refused == *path && reason == expected));
            }
        }
    }

    #[test]
    fn launcher_half_closes_after_forwarding_the_page() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ui.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let page = Some(Page::Rules);
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(DEFAULT_HANDSHAKE_TIMEOUT))
                .unwrap();
            assert_eq!(
                read_frame(&mut stream).unwrap(),
                Some(IpcMessage::hello(ClientRole::Launcher))
            );
            write_frame(&mut stream, &IpcMessage::welcome(AppState::default())).unwrap();
            assert_eq!(
                read_frame(&mut stream).unwrap(),
                Some(IpcMessage::OpenMainWindow { page })
            );
            assert_eq!(read_frame(&mut stream).unwrap(), None);
        });
        send_open_main_window(&path, page, DEFAULT_HANDSHAKE_TIMEOUT).unwrap();
        server.join().unwrap();
    }

    #[test]
    fn handshake_preserves_rejection_and_eof_for_both_roles() {
        for role in [ClientRole::Launcher, ClientRole::UiWindow] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("ui.sock");
            let listener = UnixListener::bind(&path).unwrap();
            let server = std::thread::spawn(move || {
                for reject in [true, false] {
                    let (mut stream, _) = listener.accept().unwrap();
                    stream
                        .set_read_timeout(Some(DEFAULT_HANDSHAKE_TIMEOUT))
                        .unwrap();
                    assert_eq!(
                        read_frame(&mut stream).unwrap(),
                        Some(IpcMessage::hello(role))
                    );
                    if reject {
                        write_frame(
                            &mut stream,
                            &IpcMessage::Shutdown {
                                reason: Some("denied".into()),
                            },
                        )
                        .unwrap();
                    }
                }
            });
            assert!(matches!(handshake(&path, role, DEFAULT_HANDSHAKE_TIMEOUT),
                Err(IpcClientError::HandshakeRejected { reason: Some(s) }) if s == "denied"));
            assert!(matches!(
                handshake(&path, role, DEFAULT_HANDSHAKE_TIMEOUT),
                Err(IpcClientError::HandshakeClosed)
            ));
            server.join().unwrap();
        }
    }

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
