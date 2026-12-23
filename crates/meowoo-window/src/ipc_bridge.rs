//! Adapts `meowoo_ipc::client::IpcUiSession` into `meowoo_ui::UiBridge` + `WindowControl`.

use std::path::Path;
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Duration;

use meowoo_ipc::{
    IpcClientError, IpcClientHandle, IpcSessionThreads, WindowControlMessage, connect_ui_session,
    connect_ui_session_with_timeout,
};
use meowoo_model::AppState;
use meowoo_ui::{UiBridge, WindowControl};

/// Join handle for all background threads owned by a connected `meowoo-window` IPC session.
pub struct WindowBridgeShutdown {
    threads: IpcSessionThreads,
    control_forwarder: Option<JoinHandle<()>>,
}

impl WindowBridgeShutdown {
    /// Disconnects the IPC socket and joins reader, writer, and control-forwarder threads.
    pub fn disconnect_and_join(mut self) {
        self.threads.disconnect_and_join();
        if let Some(handle) = self.control_forwarder.take() {
            let _ = handle.join();
        }
    }
}

/// Connected IPC session ready to pass directly into [`meowoo_ui::run_window_app_with_args`].
pub struct ConnectedWindowBridge {
    pub initial_state: AppState,
    pub bridge: UiBridge,
    pub control_rx: mpsc::Receiver<WindowControl>,
    #[allow(dead_code)]
    pub handle: IpcClientHandle,
    threads: IpcSessionThreads,
    control_forwarder: Option<JoinHandle<()>>,
}

impl ConnectedWindowBridge {
    /// Splits the connected session into inputs for `run_window_app_with_args` and a shutdown joiner.
    #[must_use]
    pub fn into_parts(
        self,
    ) -> (
        AppState,
        UiBridge,
        mpsc::Receiver<WindowControl>,
        WindowBridgeShutdown,
    ) {
        (
            self.initial_state,
            self.bridge,
            self.control_rx,
            WindowBridgeShutdown {
                threads: self.threads,
                control_forwarder: self.control_forwarder,
            },
        )
    }
}

/// Connects to `ui.sock` and builds a [`ConnectedWindowBridge`] for `meowoo-ui`.
///
/// # Errors
/// Returns [`IpcClientError`] if connecting or completing the versioned handshake fails.
pub fn connect_ui_bridge(socket_path: &Path) -> Result<ConnectedWindowBridge, IpcClientError> {
    let session = connect_ui_session(socket_path)?;
    Ok(adapt_session(session))
}

/// Connects to `ui.sock` with an explicit handshake timeout.
///
/// # Errors
/// Returns [`IpcClientError`] if connecting or completing the versioned handshake fails.
#[allow(dead_code)]
pub fn connect_ui_bridge_with_timeout(
    socket_path: &Path,
    timeout: Duration,
) -> Result<ConnectedWindowBridge, IpcClientError> {
    let session = connect_ui_session_with_timeout(socket_path, timeout)?;
    Ok(adapt_session(session))
}

type WakeFn = std::sync::Arc<dyn Fn() + Send + Sync>;

struct ForwarderWakeState {
    wake: Option<WakeFn>,
    pending: bool,
}

impl ForwarderWakeState {
    const fn new() -> Self {
        Self {
            wake: None,
            pending: false,
        }
    }
}

type SharedWakeSlot = std::sync::Arc<std::sync::Mutex<ForwarderWakeState>>;

fn wake_forwarder(slot: &SharedWakeSlot) {
    let wake = if let Ok(mut guard) = slot.lock() {
        if let Some(w) = guard.wake.as_ref() {
            Some(std::sync::Arc::clone(w))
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

fn make_waker_registrar(
    shared_wake: SharedWakeSlot,
    inner_registrar: Option<meowoo_ipc::WakerRegistrar>,
) -> meowoo_ipc::WakerRegistrar {
    Box::new(move |wake| {
        let wake_arc: WakeFn = std::sync::Arc::from(wake);
        let pending_wake = if let Ok(mut guard) = shared_wake.lock() {
            guard.wake = Some(std::sync::Arc::clone(&wake_arc));
            std::mem::take(&mut guard.pending)
        } else {
            false
        };
        if pending_wake {
            wake_arc();
        }
        if let Some(reg) = inner_registrar {
            reg(Box::new(move || wake_arc()));
        }
    })
}

fn spawn_control_forwarder(
    raw_ctrl_rx: mpsc::Receiver<WindowControlMessage>,
    forwarder_wake: SharedWakeSlot,
) -> (mpsc::Receiver<WindowControl>, Option<JoinHandle<()>>) {
    let (ui_ctrl_tx, ui_ctrl_rx) = mpsc::channel::<WindowControl>();
    let handle = std::thread::Builder::new()
        .name("meowoo-window-ctrl".into())
        .spawn(move || {
            let mut sent_shutdown = false;
            while let Ok(msg) = raw_ctrl_rx.recv() {
                let translated = match msg {
                    WindowControlMessage::OpenMainWindow { page } => {
                        WindowControl::FocusMain { page }
                    }
                    WindowControlMessage::ActivateWindow { .. } => {
                        WindowControl::FocusMain { page: None }
                    }
                    WindowControlMessage::Shutdown { .. } | WindowControlMessage::Disconnected => {
                        WindowControl::ShutdownWindow
                    }
                };
                let is_shutdown = matches!(translated, WindowControl::ShutdownWindow);
                let sent = ui_ctrl_tx.send(translated).is_ok();
                if is_shutdown {
                    sent_shutdown = true;
                }
                wake_forwarder(&forwarder_wake);
                if !sent || is_shutdown {
                    break;
                }
            }
            if !sent_shutdown {
                let _ = ui_ctrl_tx.send(WindowControl::ShutdownWindow);
                wake_forwarder(&forwarder_wake);
            }
        })
        .ok();
    (ui_ctrl_rx, handle)
}

fn adapt_session(mut session: meowoo_ipc::IpcUiSession) -> ConnectedWindowBridge {
    let threads = session.take_threads();
    let raw_ctrl_rx = session.control_rx;

    let shared_wake: SharedWakeSlot =
        std::sync::Arc::new(std::sync::Mutex::new(ForwarderWakeState::new()));
    let forwarder_wake = std::sync::Arc::clone(&shared_wake);
    let inner_registrar = session.on_waker_ready.take();
    let wrapped_registrar = make_waker_registrar(shared_wake, inner_registrar);

    let (ui_ctrl_rx, control_forwarder) = spawn_control_forwarder(raw_ctrl_rx, forwarder_wake);

    let bridge = UiBridge {
        command_tx: session.command_tx,
        event_rx: session.event_rx,
        on_waker_ready: Some(wrapped_registrar),
        on_ready: None,
        on_quit: session.on_quit_flush,
    };

    ConnectedWindowBridge {
        initial_state: session.initial_state,
        bridge,
        control_rx: ui_ctrl_rx,
        handle: session.handle,
        threads,
        control_forwarder,
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;
    use std::os::unix::net::UnixListener;
    use std::time::{Duration, Instant};

    use meowoo_ipc::{
        ClientRole, IpcMessage, PROTOCOL_VERSION, read_frame, validate_hello, write_frame,
    };
    use meowoo_model::{
        AppState, BackendEvent, CoreStatus, OutboundMode, Page, Port, ThemePreference, UiCommand,
    };
    use meowoo_ui::UiState;

    use super::*;

    #[test]
    fn ipc_bridge_wires_directly_into_real_ui_state_and_translates_control_messages() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sock_path = tmp.path().join("ui.sock");
        let listener = UnixListener::bind(&sock_path).expect("bind test ui.sock");

        let server_thread = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept client");
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .expect("set read timeout");
            let hello = read_frame(&mut stream)
                .expect("read hello")
                .expect("hello frame");
            assert_eq!(
                validate_hello(&hello).expect("valid hello"),
                ClientRole::UiWindow
            );

            let mut initial = AppState::demo_fixture(ThemePreference::Dark, false);
            initial.mode = OutboundMode::Global;
            initial.active_port = Some(Port::try_new(18890).expect("valid port"));
            initial.core_status = CoreStatus::Upgrading {
                previous: meowoo_model::PreUpgradeCore::Alive(
                    initial.core_status.live_session().expect("demo core"),
                ),
                from_version: "0.30.0".into(),
                to_version: "0.31.0".into(),
                stage: meowoo_model::UpgradeStage::Authorizing,
            };
            write_frame(&mut stream, &IpcMessage::welcome(initial)).expect("send welcome");
            stream.flush().expect("flush welcome");

            // Push live BackendEvent + OpenMainWindow + Shutdown after reading one command.
            let cmd_frame = read_frame(&mut stream)
                .expect("read command")
                .expect("command frame");
            assert_eq!(cmd_frame, IpcMessage::command(UiCommand::ToggleSystemProxy));

            write_frame(
                &mut stream,
                &IpcMessage::event(BackendEvent::CoreStatus(CoreStatus::Running {
                    version: "v0.30.0".into(),
                    pid: Some(1234),
                    started_at_unix: 1_700_000_000,
                    under_helper: false,
                })),
            )
            .expect("send event");
            write_frame(
                &mut stream,
                &IpcMessage::OpenMainWindow {
                    page: Some(Page::Rules),
                },
            )
            .expect("send open main");
            write_frame(
                &mut stream,
                &IpcMessage::Shutdown {
                    reason: Some("test update".into()),
                },
            )
            .expect("send shutdown");
            stream.flush().expect("flush server frames");
            assert_eq!(PROTOCOL_VERSION, 2);
        });

        let conn = connect_ui_bridge_with_timeout(&sock_path, Duration::from_secs(2))
            .expect("connect ui bridge");
        assert_eq!(conn.initial_state.mode, OutboundMode::Global);
        assert!(conn.initial_state.core_is_serving());
        assert!(matches!(
            conn.initial_state.core_status,
            CoreStatus::Upgrading {
                stage: meowoo_model::UpgradeStage::Authorizing,
                ..
            }
        ));
        assert_eq!(
            conn.initial_state.active_port,
            Some(Port::try_new(18890).expect("port"))
        );

        let control_rx = conn.control_rx;
        let threads = conn.threads;
        let forwarder = conn.control_forwarder;
        let mut ui = UiState::new(conn.initial_state, Some(conn.bridge));
        ui.dispatch(UiCommand::ToggleSystemProxy);

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut saw_running = false;
        while Instant::now() < deadline {
            if ui.drain_backend_events() && matches!(ui.app.core_status, CoreStatus::Running { .. })
            {
                saw_running = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            saw_running,
            "UiState must receive live BackendEvent over IPC"
        );

        assert_eq!(
            control_rx.recv_timeout(Duration::from_secs(2)).ok(),
            Some(WindowControl::FocusMain {
                page: Some(Page::Rules),
            })
        );
        assert_eq!(
            control_rx.recv_timeout(Duration::from_secs(2)).ok(),
            Some(WindowControl::ShutdownWindow)
        );

        drop(ui);
        drop(control_rx);
        threads.disconnect_and_join();
        if let Some(handle) = forwarder {
            let _ = handle.join();
        }
        server_thread.join().expect("server thread");
    }

    #[test]
    fn control_forwarder_emits_fallback_shutdown_and_wakes_ui_on_unexpected_channel_close() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (raw_tx, raw_rx) = mpsc::channel::<WindowControlMessage>();
        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_cb = Arc::clone(&wakes);
        let wake_slot: SharedWakeSlot = Arc::new(std::sync::Mutex::new(ForwarderWakeState::new()));
        let registrar = make_waker_registrar(Arc::clone(&wake_slot), None);
        registrar(Box::new(move || {
            wakes_cb.fetch_add(1, Ordering::SeqCst);
        }));
        assert_eq!(wakes.load(Ordering::SeqCst), 0);

        let (ui_ctrl_rx, forwarder) = spawn_control_forwarder(raw_rx, wake_slot);
        drop(raw_tx);

        assert_eq!(
            ui_ctrl_rx.recv_timeout(Duration::from_secs(2)).ok(),
            Some(WindowControl::ShutdownWindow),
            "unexpected raw_ctrl_rx closure must emit fallback ShutdownWindow"
        );
        forwarder
            .expect("control forwarder thread")
            .join()
            .expect("join forwarder");
        assert!(
            wakes.load(Ordering::SeqCst) >= 1,
            "fallback ShutdownWindow must wake UI loop"
        );
    }

    #[test]
    fn control_forwarder_replays_pending_fallback_shutdown_wake_on_waker_registration() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (raw_tx, raw_rx) = mpsc::channel::<WindowControlMessage>();
        let wake_slot: SharedWakeSlot = Arc::new(std::sync::Mutex::new(ForwarderWakeState::new()));
        let registrar = make_waker_registrar(Arc::clone(&wake_slot), None);

        let (ui_ctrl_rx, forwarder) = spawn_control_forwarder(raw_rx, wake_slot);
        drop(raw_tx);

        assert_eq!(
            ui_ctrl_rx.recv_timeout(Duration::from_secs(2)).ok(),
            Some(WindowControl::ShutdownWindow),
            "unexpected raw_ctrl_rx closure must emit fallback ShutdownWindow"
        );
        forwarder
            .expect("control forwarder thread")
            .join()
            .expect("join forwarder");

        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_cb = Arc::clone(&wakes);
        registrar(Box::new(move || {
            wakes_cb.fetch_add(1, Ordering::SeqCst);
        }));
        assert_eq!(
            wakes.load(Ordering::SeqCst),
            1,
            "registering UI waker after fallback ShutdownWindow must replay pending wake"
        );
    }
}
