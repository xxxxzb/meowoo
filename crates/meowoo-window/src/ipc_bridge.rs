//! Adapts `meowoo_ipc::client::IpcUiSession` into `meowoo_ui::UiBridge` + `WindowControl`.

use std::sync::mpsc;

use meowoo_ipc::{IpcUiSession, WindowControlMessage};
use meowoo_model::AppState;
use meowoo_ui::{UiBridge, WindowControl};

pub fn window_controls() -> impl FnMut(WindowControlMessage) -> Option<WindowControl> {
    use WindowControlMessage::*;
    let mut closed = false;
    move |msg| {
        if closed {
            return None;
        }
        Some(match msg {
            OpenMainWindow { page } => WindowControl::FocusMain { page },
            ActivateWindow { .. } => WindowControl::FocusMain { page: None },
            Shutdown { .. } | Disconnected => {
                closed = true;
                WindowControl::ShutdownWindow
            }
        })
    }
}

pub fn with_ui_bridge<T>(
    mut session: IpcUiSession<WindowControl>,
    run: impl FnOnce(AppState, UiBridge, mpsc::Receiver<WindowControl>) -> T,
) -> T {
    let shutdown = session.take_threads();
    drop(session.handle);
    let bridge = UiBridge {
        command_tx: session.command_tx,
        event_rx: session.event_rx,
        on_waker_ready: session.on_waker_ready,
        on_ready: None,
        on_quit: session.on_quit_flush,
    };
    let result = run(session.initial_state, bridge, session.control_rx);
    shutdown.disconnect_and_join();
    result
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;
    use std::os::unix::net::UnixListener;
    use std::time::{Duration, Instant};

    use meowoo_ipc::client::connect_ui_session_with_controls;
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
            assert_eq!(PROTOCOL_VERSION, 4);
        });

        let conn =
            connect_ui_session_with_controls(&sock_path, Duration::from_secs(2), window_controls())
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

        with_ui_bridge(conn, |initial_state, bridge, control_rx| {
            let mut ui = UiState::new(initial_state, Some(bridge));
            ui.dispatch(UiCommand::ToggleSystemProxy);

            let deadline = Instant::now() + Duration::from_secs(2);
            let mut saw_running = false;
            while Instant::now() < deadline {
                if ui.drain_backend_events()
                    && matches!(ui.app.core_status, CoreStatus::Running { .. })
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
        });
        server_thread.join().expect("server thread");
    }

    fn test_session() -> (std::os::unix::net::UnixStream, IpcUiSession<WindowControl>) {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("ui.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = std::thread::spawn(move || {
            let (mut peer, _) = listener.accept().unwrap();
            peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            assert_eq!(
                read_frame(&mut peer).unwrap(),
                Some(IpcMessage::hello(ClientRole::UiWindow))
            );
            write_frame(&mut peer, &IpcMessage::welcome(AppState::default())).unwrap();
            peer
        });
        let bridge = connect_ui_session_with_controls(
            &socket,
            meowoo_ipc::client::DEFAULT_HANDSHAKE_TIMEOUT,
            window_controls(),
        )
        .unwrap();
        (server.join().unwrap(), bridge)
    }

    #[test]
    fn returning_from_window_joins_the_reader_even_with_a_retained_command_sender() {
        let (mut peer, session) = test_session();
        let (commands, controls) = with_ui_bridge(session, |_, bridge, controls| {
            assert!(bridge.on_ready.is_none());
            assert!(bridge.on_quit.is_some());
            (bridge.command_tx, controls)
        });
        assert!(matches!(
            commands.try_send(UiCommand::Quit),
            Err(mpsc::TrySendError::Disconnected(_))
        ));
        assert_eq!(controls.try_recv(), Ok(WindowControl::ShutdownWindow));
        assert_eq!(controls.try_recv(), Err(mpsc::TryRecvError::Disconnected));
        assert_eq!(read_frame(&mut peer).unwrap(), None);
    }

    #[test]
    fn partial_control_at_eof_never_focuses_or_duplicates_shutdown() {
        let (mut peer, session) = test_session();
        let (controls, rx) = with_ui_bridge(session, |_, mut bridge, controls| {
            let frame = meowoo_ipc::encode_frame(&IpcMessage::OpenMainWindow {
                page: Some(Page::Settings),
            })
            .unwrap();
            peer.write_all(&frame[..frame.len() - 1]).unwrap();
            drop(peer);
            let (wakes, rx) = mpsc::channel();
            bridge.on_waker_ready.take().unwrap()(Box::new(move || wakes.send(()).unwrap()));
            rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_eq!(controls.try_recv().unwrap(), WindowControl::ShutdownWindow);
            (controls, rx)
        });
        assert_eq!(controls.try_recv(), Err(mpsc::TryRecvError::Disconnected));
        assert_eq!(rx.try_iter().count(), 0);
    }

    #[test]
    fn controls_keep_focus_order_and_stop_at_first_shutdown() {
        let (mut peer, session) = test_session();
        let (controls, notifications) = with_ui_bridge(session, |_, mut bridge, controls| {
            let (wakes, notifications) = mpsc::channel();
            bridge.on_waker_ready.take().unwrap()(Box::new(move || wakes.send(()).unwrap()));
            for msg in [
                IpcMessage::OpenMainWindow {
                    page: Some(Page::Rules),
                },
                IpcMessage::ActivateWindow {
                    target: Some(meowoo_ipc::WindowTarget::Main),
                },
                IpcMessage::Shutdown {
                    reason: Some("upgrade".into()),
                },
            ] {
                write_frame(&mut peer, &msg).unwrap();
            }
            for _ in 0..3 {
                notifications.recv_timeout(Duration::from_secs(2)).unwrap();
            }
            (controls, notifications)
        });
        assert_eq!(
            controls.into_iter().collect::<Vec<_>>(),
            [
                WindowControl::FocusMain {
                    page: Some(Page::Rules)
                },
                WindowControl::FocusMain { page: None },
                WindowControl::ShutdownWindow,
            ]
        );
        assert_eq!(notifications.try_iter().count(), 0);
        let mut project = window_controls();
        assert_eq!(
            project(WindowControlMessage::Shutdown { reason: None }),
            Some(WindowControl::ShutdownWindow)
        );
        assert_eq!(project(WindowControlMessage::Disconnected), None);
        assert_eq!(
            project(WindowControlMessage::OpenMainWindow { page: None }),
            None
        );
    }

    #[test]
    fn explicit_shutdown_does_not_trigger_a_second_fallback() {
        let (peer, session) = test_session();
        let controls = with_ui_bridge(session, |_, _, controls| {
            drop(peer);
            assert_eq!(
                controls.recv_timeout(Duration::from_secs(2)).unwrap(),
                WindowControl::ShutdownWindow
            );
            controls
        });
        assert_eq!(controls.into_iter().collect::<Vec<_>>(), []);
    }

    #[test]
    fn control_forwarder_emits_fallback_shutdown_and_wakes_ui_on_unexpected_channel_close() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (peer, session) = test_session();
        let wakes = with_ui_bridge(session, |_, mut bridge, ui_ctrl_rx| {
            let wakes = Arc::new(AtomicUsize::new(0));
            let wakes_cb = Arc::clone(&wakes);
            let registrar = bridge.on_waker_ready.take().unwrap();
            registrar(Box::new(move || {
                wakes_cb.fetch_add(1, Ordering::SeqCst);
            }));
            assert_eq!(wakes.load(Ordering::SeqCst), 0);

            drop(peer);

            assert_eq!(
                ui_ctrl_rx.recv_timeout(Duration::from_secs(2)).ok(),
                Some(WindowControl::ShutdownWindow),
                "unexpected IPC closure must emit fallback ShutdownWindow"
            );
            wakes
        });
        assert!(
            wakes.load(Ordering::SeqCst) >= 1,
            "fallback ShutdownWindow must wake UI loop"
        );
    }

    #[test]
    fn control_forwarder_replays_pending_fallback_shutdown_wake_on_waker_registration() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (peer, session) = test_session();
        let registrar = with_ui_bridge(session, |_, mut bridge, ui_ctrl_rx| {
            let registrar = bridge.on_waker_ready.take().unwrap();

            drop(peer);

            assert_eq!(
                ui_ctrl_rx.recv_timeout(Duration::from_secs(2)).ok(),
                Some(WindowControl::ShutdownWindow),
                "unexpected IPC closure must emit fallback ShutdownWindow"
            );
            registrar
        });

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
