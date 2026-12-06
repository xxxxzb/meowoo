//! Synchronous Unix-socket IPC client and [`meowoo_ui::UiBridge`] adapter.
//!
//! Uses `std::os::unix::net::UnixStream` on lightweight background I/O threads so on-demand UI
//! window processes and ephemeral second-instance launchers do not need a Tokio runtime.

use std::io::{self, Write as _};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

use meowoo_ipc::{
    ClientRole, IpcError, IpcMessage, WindowTarget, into_welcome_state, read_frame,
    validate_welcome, write_frame,
};
use meowoo_model::{AppState, BackendEvent, Page, UiCommand};
use meowoo_ui::UiBridge;
use thiserror::Error;
use tracing::{debug, warn};

const COMMAND_CHANNEL_CAPACITY: usize = 128;
const EVENT_CHANNEL_CAPACITY: usize = 256;
const CONTROL_CHANNEL_CAPACITY: usize = 64;
const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const QUIT_FLUSH_WAIT_TIMEOUT: Duration = Duration::from_millis(250);

type WakeFn = Box<dyn Fn() + Send + Sync>;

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
    quit_flushed: Mutex<bool>,
    quit_cvar: Condvar,
}

impl ClientControl {
    fn disconnect_now(&self) {
        self.connected.store(false, Ordering::Release);
        let _ = self.stream.shutdown(Shutdown::Both);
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

    /// Closes the underlying Unix socket immediately, waking the reader thread and signaling EOF
    /// to the resident IPC server.
    pub fn disconnect(&self) {
        self.control.disconnect_now();
    }
}

/// Active IPC UI session ready to be wired straight into [`meowoo_ui::UiState::new`] or
/// [`meowoo_ui::run_app`] without modifying any UI page code.
pub struct IpcUiConnection {
    /// Full authoritative [`AppState`] snapshot returned in the `Welcome` handshake frame.
    pub initial_state: AppState,
    /// Standard [`UiBridge`] forwarding `UiCommand`s over IPC and delivering `BackendEvent`s.
    pub bridge: UiBridge,
    /// Out-of-band window control notifications (`OpenMainWindow`, `ActivateWindow`, `Shutdown`).
    pub control_rx: mpsc::Receiver<WindowControlMessage>,
    /// Connection lifecycle handle.
    pub handle: IpcClientHandle,
    reader_thread: Option<JoinHandle<()>>,
    writer_thread: Option<JoinHandle<()>>,
}

impl IpcUiConnection {
    /// Disconnects the IPC session, drops the bridge channels, and joins both I/O threads.
    pub fn disconnect_and_join(mut self) {
        self.handle.disconnect();
        drop(self.bridge);
        drop(self.control_rx);
        if let Some(handle) = self.writer_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.reader_thread.take() {
            let _ = handle.join();
        }
    }
}

/// Connects to `socket_path` as [`ClientRole::UiWindow`], performs the versioned handshake,
/// retrieves the initial [`AppState`] snapshot, and returns a [`UiBridge`] adapter.
///
/// # Errors
/// Returns [`IpcClientError`] if the socket cannot be reached, the handshake times out, or the
/// server rejects the protocol version / peer credentials.
pub fn connect_ui_bridge(socket_path: &Path) -> Result<IpcUiConnection, IpcClientError> {
    connect_ui_bridge_with_timeout(socket_path, DEFAULT_HANDSHAKE_TIMEOUT)
}

/// Connects to `socket_path` as [`ClientRole::UiWindow`] using an explicit handshake timeout.
///
/// # Errors
/// Returns [`IpcClientError`] if connecting or handshaking fails.
pub fn connect_ui_bridge_with_timeout(
    socket_path: &Path,
    handshake_timeout: Duration,
) -> Result<IpcUiConnection, IpcClientError> {
    let mut stream = UnixStream::connect(socket_path)?;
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

    // Blocking reads after handshake should wait indefinitely until an event or disconnect arrives.
    stream.set_read_timeout(None)?;
    stream.set_write_timeout(Some(DEFAULT_WRITE_TIMEOUT))?;

    let mut read_stream = stream.try_clone()?;
    let mut write_stream = stream.try_clone()?;
    let control = Arc::new(ClientControl {
        stream,
        connected: AtomicBool::new(true),
        quit_flushed: Mutex::new(false),
        quit_cvar: Condvar::new(),
    });

    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(COMMAND_CHANNEL_CAPACITY);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(EVENT_CHANNEL_CAPACITY);
    let (ctrl_tx, ctrl_rx) = mpsc::sync_channel::<WindowControlMessage>(CONTROL_CHANNEL_CAPACITY);

    let waker_slot: Arc<Mutex<Option<WakeFn>>> = Arc::new(Mutex::new(None));
    let pending_wake = Arc::new(AtomicBool::new(false));

    let reader_control = Arc::clone(&control);
    let reader_waker = Arc::clone(&waker_slot);
    let reader_pending = Arc::clone(&pending_wake);
    let reader_thread = std::thread::Builder::new()
        .name("meowoo-ipc-reader".into())
        .spawn(move || {
            loop {
                match read_frame(&mut read_stream) {
                    Ok(Some(IpcMessage::Event { event })) => {
                        match ev_tx.try_send(*event) {
                            Ok(()) => {}
                            Err(mpsc::TrySendError::Full(_)) => {
                                warn!("dropping ipc backend event: UI event channel is full");
                            }
                            Err(mpsc::TrySendError::Disconnected(_)) => break,
                        }
                        wake_ui(&reader_waker, &reader_pending);
                    }
                    Ok(Some(IpcMessage::OpenMainWindow { page })) => {
                        let _ = ctrl_tx.try_send(WindowControlMessage::OpenMainWindow { page });
                        wake_ui(&reader_waker, &reader_pending);
                    }
                    Ok(Some(IpcMessage::ActivateWindow { target })) => {
                        let _ = ctrl_tx.try_send(WindowControlMessage::ActivateWindow { target });
                        wake_ui(&reader_waker, &reader_pending);
                    }
                    Ok(Some(IpcMessage::Shutdown { reason })) => {
                        let _ = ctrl_tx.try_send(WindowControlMessage::Shutdown { reason });
                        wake_ui(&reader_waker, &reader_pending);
                        break;
                    }
                    Ok(Some(other)) => {
                        debug!(
                            kind = other.kind_name(),
                            "ignoring unexpected ipc frame from server"
                        );
                    }
                    Ok(None) => break,
                    Err(err) => {
                        if reader_control.connected.load(Ordering::Acquire) {
                            debug!(error = %err, "ipc reader terminated");
                        }
                        break;
                    }
                }
            }
            reader_control.connected.store(false, Ordering::Release);
            let _ = ctrl_tx.try_send(WindowControlMessage::Disconnected);
            wake_ui(&reader_waker, &reader_pending);
        })?;

    let writer_control = Arc::clone(&control);
    let writer_thread = std::thread::Builder::new()
        .name("meowoo-ipc-writer".into())
        .spawn(move || {
            while let Ok(cmd) = cmd_rx.recv() {
                let is_quit = matches!(cmd, UiCommand::Quit);
                let msg = IpcMessage::command(cmd);
                if let Err(err) = write_frame(&mut write_stream, &msg)
                    .and_then(|()| write_stream.flush().map_err(IpcError::Io))
                {
                    debug!(error = %err, "ipc writer terminated");
                    if is_quit {
                        writer_control.mark_quit_flushed();
                    }
                    break;
                }
                if is_quit {
                    writer_control.mark_quit_flushed();
                }
            }
            writer_control.disconnect_now();
        })?;

    let reg_waker = Arc::clone(&waker_slot);
    let reg_pending = Arc::clone(&pending_wake);
    let quit_control = Arc::clone(&control);

    let bridge = UiBridge {
        command_tx: cmd_tx,
        event_rx: ev_rx,
        on_waker_ready: Some(Box::new(move |wake| {
            if let Ok(mut guard) = reg_waker.lock() {
                *guard = Some(wake);
            }
            if reg_pending.swap(false, Ordering::AcqRel)
                && let Ok(guard) = reg_waker.lock()
                && let Some(w) = guard.as_ref()
            {
                w();
            }
        })),
        on_ready: None,
        on_quit: Some(Box::new(move || {
            quit_control.disconnect_after_quit_flush();
        })),
    };

    Ok(IpcUiConnection {
        initial_state,
        bridge,
        control_rx: ctrl_rx,
        handle: IpcClientHandle { control },
        reader_thread: Some(reader_thread),
        writer_thread: Some(writer_thread),
    })
}

/// Connects to `socket_path` as [`ClientRole::Launcher`], validates the versioned handshake,
/// sends [`IpcMessage::OpenMainWindow`], and waits for the server to finish handling the request.
///
/// # Errors
/// Returns [`IpcClientError`] if the socket is unreachable, the handshake fails or is rejected, or
/// the request cannot be delivered within `timeout`.
pub fn send_open_main_window(
    socket_path: &Path,
    page: Option<Page>,
    timeout: Duration,
) -> Result<(), IpcClientError> {
    let mut stream = UnixStream::connect(socket_path)?;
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
        Ok(None | Some(IpcMessage::Shutdown { .. })) => Ok(()),
        Ok(Some(_)) => Ok(()),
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

fn wake_ui(waker_slot: &Mutex<Option<WakeFn>>, pending_wake: &AtomicBool) {
    if let Ok(guard) = waker_slot.lock()
        && let Some(wake) = guard.as_ref()
    {
        wake();
        return;
    }
    pending_wake.store(true, Ordering::Release);
}
