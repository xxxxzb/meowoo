//! Permanent integration tests for the resident-backend <-> UI window IPC infrastructure
//! (`ui.sock` server, `UiBridge` IPC client adapter, and `flock` + `ui.sock` single-instance lock).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::{FileTypeExt as _, PermissionsExt as _, symlink};
use std::os::unix::net::{UnixListener as StdUnixListener, UnixStream as StdUnixStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use meowoo::ipc::{
    IpcClientError, IpcServerConfig, IpcServerError, OpenMainWindowDecision, SingleInstanceError,
    SingleInstanceOutcome, WindowControlMessage, acquire_for_launch, acquire_single_instance,
    acquire_single_instance_with_socket, connect_ui_session, connect_ui_session_with_timeout,
    send_open_main_window, spawn_ipc_server, spawn_ipc_server_with_open_generation,
    spawn_std_event_pump,
};
use meowoo_ipc::{
    ClientRole, IpcError, IpcMessage, PROTOCOL_VERSION, read_frame, resolve_ui_socket_path,
    write_frame,
};
use meowoo_model::{
    AppState, BackendEvent, CoreStatus, LogEntry, OutboundMode, Page, Port, ProxiesSnapshot,
    ProxyNode, SystemProxyState, ToastLevel, ToastNotice, TrafficSample, TunStatus, UiCommand,
    UpdateRestore,
};
use meowoo_platform::helper::current_effective_uid;

fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    pred()
}

fn recv_cmd_timeout(rx: &mpsc::Receiver<UiCommand>, timeout: Duration) -> UiCommand {
    rx.recv_timeout(timeout)
        .expect("expected UiCommand from IPC server before timeout")
}

fn sample_proxies_snapshot() -> ProxiesSnapshot {
    let mut proxies = BTreeMap::new();
    proxies.insert(
        "Proxy".to_string(),
        ProxyNode {
            name: "Proxy".to_string(),
            proxy_type: "Selector".to_string(),
            now: Some("JP-01".to_string()),
            all: Some(vec!["JP-01".to_string(), "US-01".to_string()]),
            udp: true,
            alive: true,
            ..ProxyNode::default()
        },
    );
    ProxiesSnapshot { proxies }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeated_launcher_welcomes_exclude_window_state_and_obey_each_servers_frame_limit() {
    let tmp = tempfile::tempdir().unwrap();
    let hello = IpcMessage::hello(ClientRole::Launcher);
    let expected = IpcMessage::welcome(AppState::default());
    let size = meowoo_ipc::encode_frame(&expected).unwrap().len() - meowoo_ipc::FRAME_HEADER_LEN;
    for (name, limit) in [("ok", size), ("small", size - 1), ("again", size)] {
        let path = tmp.path().join(name);
        let (tx, _rx) = mpsc::sync_channel(8);
        let mut config = IpcServerConfig::new(path.clone());
        config.max_frame_bytes = limit;
        let mut state = AppState::default();
        state.config_path_display = "private-path".into();
        state.mode = OutboundMode::Global;
        let server = spawn_ipc_server(config, state, tx, None).unwrap();
        for _ in 0..3 {
            let mut conn = StdUnixStream::connect(&path).unwrap();
            conn.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            write_frame(&mut conn, &hello).unwrap();
            let reply = read_frame(&mut conn).unwrap();
            assert_eq!(reply.as_ref(), (limit == size).then_some(&expected));
        }
        server.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handshake_success_and_version_rejection_both_directions() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let sock = tmp.path().join("ui.sock");
    let (cmd_tx, _cmd_rx) = mpsc::sync_channel::<UiCommand>(32);

    let mut initial = AppState::default();
    initial.mode = OutboundMode::Global;
    initial.active_port = Some(Port::try_new(17890).unwrap());

    let server = spawn_ipc_server(IpcServerConfig::new(sock.clone()), initial, cmd_tx, None)
        .expect("spawn ipc server");

    let conn = connect_ui_session(&sock).expect("valid handshake must succeed");
    assert_eq!(conn.initial_state.mode, OutboundMode::Global);
    assert_eq!(
        conn.initial_state.active_port,
        Some(Port::try_new(17890).unwrap())
    );
    conn.disconnect_and_join();

    let mut raw_client = StdUnixStream::connect(&sock).expect("connect raw unix stream");
    raw_client
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    raw_client
        .set_write_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let bad_hello = IpcMessage::Hello {
        protocol_version: PROTOCOL_VERSION + 99,
        role: ClientRole::UiWindow,
    };
    write_frame(&mut raw_client, &bad_hello).expect("write mismatched hello");
    raw_client.flush().unwrap();

    let reply = read_frame(&mut raw_client).expect("read rejection frame");
    match reply {
        Some(IpcMessage::Shutdown { reason }) => {
            let text = reason.unwrap_or_default();
            assert!(
                text.contains("version mismatch"),
                "expected version mismatch reason, got: {text}"
            );
        }
        other => panic!("expected Shutdown rejection for bad version, got {other:?}"),
    }
    // Connection must close immediately after rejection.
    assert!(
        matches!(read_frame(&mut raw_client), Ok(None) | Err(_)),
        "server must close rejected peer"
    );
    assert_eq!(server.connected_ui_count(), 0);

    let mut non_hello = StdUnixStream::connect(&sock).expect("connect non-hello client");
    non_hello
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    write_frame(&mut non_hello, &IpcMessage::OpenMainWindow { page: None }).unwrap();
    non_hello.flush().unwrap();
    let reply = read_frame(&mut non_hello).expect("read unexpected handshake rejection");
    assert!(
        matches!(reply, Some(IpcMessage::Shutdown { .. })),
        "expected Shutdown for non-Hello first frame, got {reply:?}"
    );

    server.shutdown().await;

    let fake_sock = tmp.path().join("fake-version.sock");
    let fake_listener = StdUnixListener::bind(&fake_sock).expect("bind fake server");
    let fake_thread = std::thread::spawn(move || {
        let (mut stream, _) = fake_listener.accept().expect("accept client");
        let _ = read_frame(&mut stream);
        let bad_welcome = IpcMessage::Welcome {
            protocol_version: PROTOCOL_VERSION + 7,
            state: Box::new(AppState::default()),
        };
        write_frame(&mut stream, &bad_welcome).unwrap();
        stream.flush().unwrap();
    });

    let err = connect_ui_session_with_timeout(&fake_sock, Duration::from_secs(2))
        .err()
        .expect("client must reject server version mismatch");
    assert!(
        matches!(
            err,
            IpcClientError::Protocol(IpcError::VersionMismatch { .. })
        ),
        "expected VersionMismatch from client, got {err:?}"
    );
    fake_thread.join().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_snapshot_sync_and_bidirectional_command_event_bridge_with_real_ui_state() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let sock = tmp.path().join("ui.sock");
    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(64);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(64);

    let server = Arc::new(
        spawn_ipc_server(
            IpcServerConfig::new(sock.clone()),
            AppState::default(),
            cmd_tx,
            None,
        )
        .expect("spawn ipc server"),
    );
    let pump_thread = spawn_std_event_pump(ev_rx, Arc::clone(&server)).expect("spawn event pump");

    // Mutate resident server state BEFORE any UI window connects.
    ev_tx
        .send(BackendEvent::CoreStatus(CoreStatus::Running {
            version: "v1.2.3".to_string(),
            pid: Some(4242),
            started_at_unix: 1_700_000_000,
            under_helper: false,
        }))
        .unwrap();
    ev_tx
        .send(BackendEvent::ActivePort(Port::try_new(19090).unwrap()))
        .unwrap();
    ev_tx
        .send(BackendEvent::SystemProxy(SystemProxyState::Ours {
            port: 19090,
        }))
        .unwrap();
    ev_tx
        .send(BackendEvent::Proxies(sample_proxies_snapshot()))
        .unwrap();
    ev_tx
        .send(BackendEvent::Traffic(TrafficSample {
            down: 512_000,
            up: 128_000,
            down_total: 4_000_000,
            up_total: 1_000_000,
        }))
        .unwrap();

    assert!(
        wait_until(Duration::from_secs(2), || {
            let snap = server.state_snapshot();
            snap.core_status.is_running()
                && snap.active_port == Some(Port::try_new(19090).unwrap())
                && snap.current_down_bps == 512_000
        }),
        "event pump must fold backend events into server AppState snapshot"
    );

    let mut conn = connect_ui_session(&sock).expect("connect ui session");
    let wake_count = Arc::new(AtomicUsize::new(0));
    let wake_counter = Arc::clone(&wake_count);
    let registrar = conn
        .on_waker_ready
        .take()
        .expect("IPC session must provide on_waker_ready");
    registrar(Box::new(move || {
        wake_counter.fetch_add(1, Ordering::SeqCst);
    }));

    let mut app_state = conn.initial_state.clone();

    assert!(app_state.core_status.is_running());
    assert_eq!(app_state.active_port, Some(Port::try_new(19090).unwrap()));
    assert_eq!(
        app_state.system_proxy,
        SystemProxyState::Ours { port: 19090 }
    );
    assert_eq!(app_state.current_down_bps, 512_000);
    assert_eq!(app_state.session_down_bytes, 4_000_000);
    assert!(app_state.proxies.proxies.contains_key("Proxy"));

    conn.command_tx
        .send(UiCommand::SetMode(OutboundMode::Direct))
        .unwrap();
    conn.command_tx
        .send(UiCommand::SelectProxy {
            subscription_id: Some("sub-a".into()),
            group: "Proxy".to_string(),
            node: "US-01".to_string(),
        })
        .unwrap();
    assert_eq!(
        recv_cmd_timeout(&cmd_rx, Duration::from_secs(2)),
        UiCommand::SetMode(OutboundMode::Direct)
    );
    assert_eq!(
        recv_cmd_timeout(&cmd_rx, Duration::from_secs(2)),
        UiCommand::SelectProxy {
            subscription_id: Some("sub-a".into()),
            group: "Proxy".to_string(),
            node: "US-01".to_string(),
        }
    );

    let wakes_before = wake_count.load(Ordering::SeqCst);
    ev_tx.send(BackendEvent::ExitChecking(1)).unwrap();
    ev_tx
        .send(BackendEvent::ExitIp {
            request: 1,
            checked_at: 42,
            country: None,
            ip: Some("203.0.113.42".to_string()),
            location: Some("Tokyo".to_string()),
        })
        .unwrap();
    ev_tx
        .send(BackendEvent::Traffic(TrafficSample {
            down: 900_000,
            up: 300_000,
            down_total: 4_900_000,
            up_total: 1_300_000,
        }))
        .unwrap();

    assert!(
        wait_until(Duration::from_secs(2), || {
            while let Ok(ev) = conn.event_rx.try_recv() {
                app_state.apply_event(ev);
            }
            app_state.exit_ip.as_deref() == Some("203.0.113.42")
                && app_state.current_down_bps == 900_000
        }),
        "live BackendEvents must arrive through IPC session and update AppState"
    );
    assert!(
        wake_count.load(Ordering::SeqCst) > wakes_before,
        "incoming IPC events must invoke registered UI waker"
    );

    conn.command_tx.send(UiCommand::Quit).unwrap();
    if let Some(on_quit) = conn.on_quit_flush.as_ref() {
        on_quit();
    }
    assert_eq!(
        recv_cmd_timeout(&cmd_rx, Duration::from_secs(2)),
        UiCommand::Quit
    );

    conn.disconnect_and_join();
    drop(ev_tx);
    pump_thread.join().unwrap();
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disconnect_auto_emits_main_window_hidden_preserving_popover_and_ignoring_launcher() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let sock = tmp.path().join("ui.sock");
    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(64);

    let server = spawn_ipc_server(
        IpcServerConfig::new(sock.clone()),
        AppState::default(),
        cmd_tx,
        None,
    )
    .expect("spawn ipc server");

    // 1. Ephemeral Launcher connecting and disconnecting must NEVER emit SetUiVisibility.
    send_open_main_window(&sock, None, Duration::from_secs(2)).expect("launcher request");
    assert!(
        cmd_rx.recv_timeout(Duration::from_millis(120)).is_err(),
        "launcher disconnect must not trigger visibility downgrade"
    );

    // 2. Two UI windows connected: disconnecting the first must NOT downgrade while second lives.
    let conn1 = connect_ui_session(&sock).expect("connect window 1");
    let conn2 = connect_ui_session(&sock).expect("connect window 2");
    assert!(wait_until(Duration::from_secs(2), || {
        server.connected_ui_count() == 2
    }));

    conn1
        .command_tx
        .send(UiCommand::SetUiVisibility {
            main_visible: true,
            popover_visible: true,
        })
        .unwrap();
    assert_eq!(
        recv_cmd_timeout(&cmd_rx, Duration::from_secs(2)),
        UiCommand::SetUiVisibility {
            main_visible: true,
            popover_visible: true,
        }
    );

    conn1.disconnect_and_join();
    assert!(wait_until(Duration::from_secs(2), || {
        server.connected_ui_count() == 1
    }));
    assert!(
        cmd_rx.recv_timeout(Duration::from_millis(120)).is_err(),
        "disconnecting one of two windows must not send main_visible=false yet"
    );

    // 3. Disconnecting the last UI window automatically emits `SetUiVisibility { main_visible: false, popover_visible: true }`.
    conn2.disconnect_and_join();
    assert_eq!(
        recv_cmd_timeout(&cmd_rx, Duration::from_secs(2)),
        UiCommand::SetUiVisibility {
            main_visible: false,
            popover_visible: true,
        }
    );
    assert_eq!(server.connected_ui_count(), 0);

    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enforces_0600_socket_permissions_same_uid_and_refuses_symlinks() {
    let tmp = tempfile::tempdir().expect("tempdir");

    // 1. Symlink at socket path must be refused fail-closed.
    let target_file = tmp.path().join("do-not-touch.txt");
    fs::write(&target_file, "keep").unwrap();
    let symlink_sock = tmp.path().join("symlink.sock");
    symlink(&target_file, &symlink_sock).unwrap();
    let (cmd_tx, _cmd_rx) = mpsc::sync_channel::<UiCommand>(8);
    let err = spawn_ipc_server(
        IpcServerConfig::new(symlink_sock),
        AppState::default(),
        cmd_tx,
        None,
    )
    .err()
    .expect("symlink socket path must be rejected");
    assert!(matches!(err, IpcServerError::InvalidSocketPath(_)));
    assert_eq!(fs::read_to_string(&target_file).unwrap(), "keep");

    // 2. Bound `ui.sock` has strict `0600` mode and rejects peers whose UID != expected_uid.
    let my_uid = current_effective_uid().expect("current effective uid");
    let other_uid = if my_uid == u32::MAX {
        my_uid - 1
    } else {
        my_uid + 1
    };

    let sock = tmp.path().join("ui.sock");
    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(16);
    let server = spawn_ipc_server(
        IpcServerConfig::new(sock.clone()).with_expected_uid(other_uid),
        AppState::default(),
        cmd_tx,
        None,
    )
    .expect("spawn ipc server with mismatched expected_uid");

    let meta = fs::symlink_metadata(&sock).expect("stat ui.sock");
    assert!(meta.file_type().is_socket(), "ui.sock must be a socket");
    assert_eq!(
        meta.permissions().mode() & 0o777,
        0o600,
        "ui.sock permissions must be strictly 0600"
    );

    let err = connect_ui_session_with_timeout(&sock, Duration::from_secs(2))
        .err()
        .expect("peer with non-matching UID must be rejected");
    assert!(
        matches!(
            err,
            IpcClientError::HandshakeClosed | IpcClientError::Io(_) | IpcClientError::Protocol(_)
        ),
        "expected closed/io rejection for unauthorized peer UID, got {err:?}"
    );
    assert!(
        wait_until(Duration::from_secs(2), || server.rejected_peer_count() >= 1),
        "server must record rejected unauthorized peer"
    );
    assert_eq!(server.connected_ui_count(), 0);
    assert!(cmd_rx.try_recv().is_err());

    server.shutdown().await;
    assert!(
        !sock.exists(),
        "server shutdown must clean up bound ui.sock file"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_open_main_window_bursts_are_deduplicated_when_idle_and_connected() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let sock = tmp.path().join("ui.sock");
    let (cmd_tx, _cmd_rx) = mpsc::sync_channel::<UiCommand>(32);

    let spawned_pages = Arc::new(Mutex::new(Vec::<Option<Page>>::new()));
    let spawned_pages_cb = Arc::clone(&spawned_pages);

    let server = spawn_ipc_server(
        IpcServerConfig::new(sock.clone())
            .with_open_spawn_inflight_ttl(Duration::from_secs(5))
            .with_open_dedup_window(Duration::from_secs(2)),
        AppState::default(),
        cmd_tx,
        Some(Arc::new(move |page| {
            spawned_pages_cb.lock().unwrap().push(page);
        })),
    )
    .expect("spawn ipc server");

    // 1. No window connected: 16 concurrent OpenMainWindow bursts must spawn EXACTLY once.
    let mut handles = Vec::new();
    for _ in 0..16 {
        let sock_clone = sock.clone();
        handles.push(std::thread::spawn(move || {
            send_open_main_window(&sock_clone, Some(Page::Settings), Duration::from_secs(3))
        }));
    }
    for h in handles {
        h.join()
            .unwrap()
            .expect("concurrent launcher send_open_main_window");
    }

    assert_eq!(
        spawned_pages.lock().unwrap().len(),
        1,
        "16 concurrent OpenMainWindow requests with no window must trigger exactly 1 spawn"
    );
    assert_eq!(spawned_pages.lock().unwrap()[0], Some(Page::Settings));

    // Direct local deduplication call while spawn is still in flight also coalesces.
    assert_eq!(
        server.request_open_main_window(Some(Page::Settings)),
        OpenMainWindowDecision::Deduplicated
    );

    // 2. When the spawned window connects, it inherits the pending requested page on first frame.
    let conn = connect_ui_session(&sock).expect("connect spawned window");
    assert_eq!(conn.initial_state.page, Page::Settings);

    // 3. With a window already connected: 16 concurrent OpenMainWindow bursts must NOT spawn again
    //    and must forward ONLY 1 activation frame to the connected window.
    let mut burst_handles = Vec::new();
    for _ in 0..16 {
        let sock_clone = sock.clone();
        burst_handles.push(std::thread::spawn(move || {
            send_open_main_window(&sock_clone, None, Duration::from_secs(3))
        }));
    }
    for h in burst_handles {
        h.join()
            .unwrap()
            .expect("concurrent launcher while connected");
    }

    let first_ctrl = conn
        .control_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("connected window must receive one forwarded OpenMainWindow");
    assert_eq!(
        first_ctrl,
        WindowControlMessage::OpenMainWindow { page: None }
    );
    assert!(
        conn.control_rx
            .recv_timeout(Duration::from_millis(150))
            .is_err(),
        "duplicate burst activations within dedup window must not be forwarded"
    );
    assert_eq!(
        spawned_pages.lock().unwrap().len(),
        1,
        "no second window process may be spawned while one is already connected"
    );

    conn.disconnect_and_join();
    assert!(wait_until(Duration::from_secs(2), || {
        server.connected_ui_count() == 0
    }));
    send_open_main_window(&sock, Some(Page::Proxies), Duration::from_secs(2))
        .expect("reopen after disconnect");
    assert_eq!(
        spawned_pages.lock().unwrap().as_slice(),
        &[Some(Page::Settings), Some(Page::Proxies)]
    );

    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn single_instance_flock_notifies_primary_recovers_stale_socket_and_rejects_unsafe_paths() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let data_dir = tmp.path().join("app-data");
    let sock = resolve_ui_socket_path(&data_dir);

    fs::create_dir_all(&data_dir).unwrap();
    {
        let _dead_listener = StdUnixListener::bind(&sock).expect("create stale socket");
    }
    assert!(sock.exists(), "stale socket file should remain after drop");

    let guard = match acquire_single_instance(&data_dir, None).expect("primary acquire") {
        SingleInstanceOutcome::Acquired(g) => g,
        SingleInstanceOutcome::NotifiedExisting => {
            panic!("stale socket must not be treated as a live instance")
        }
    };
    assert!(
        !sock.exists(),
        "stale socket must be removed when acquiring primary lock"
    );
    let lock_meta = fs::symlink_metadata(guard.lock_path()).expect("stat lock file");
    assert_eq!(lock_meta.permissions().mode() & 0o777, 0o600);
    let pid_text = fs::read_to_string(guard.lock_path()).expect("read lock pid");
    assert_eq!(pid_text.trim(), std::process::id().to_string());
    assert!(acquire_for_launch(&data_dir, None, true).unwrap().is_none());

    // If primary holds flock BEFORE binding ui.sock, a secondary launch fails with AlreadyRunningUnreachable
    // when timeout expires (never starting a duplicate primary!).
    let err =
        acquire_single_instance_with_socket(&data_dir, &sock, None, Duration::from_millis(120))
            .expect_err("held lock without reachable ui.sock must not acquire duplicate primary");
    assert!(
        matches!(err, SingleInstanceError::AlreadyRunningUnreachable { .. }),
        "expected AlreadyRunningUnreachable, got {err:?}"
    );

    let (cmd_tx, _cmd_rx) = mpsc::sync_channel::<UiCommand>(16);
    let opens = Arc::new(Mutex::new(Vec::<Option<Page>>::new()));
    let opens_cb = Arc::clone(&opens);
    let server = spawn_ipc_server(
        IpcServerConfig::for_data_dir(&data_dir),
        AppState::default(),
        cmd_tx,
        Some(Arc::new(move |page| {
            opens_cb.lock().unwrap().push(page);
        })),
    )
    .expect("start primary ipc server");

    assert!(acquire_for_launch(&data_dir, None, true).unwrap().is_none());
    assert!(opens.lock().unwrap().is_empty());
    let secondary = acquire_single_instance(&data_dir, Some(Page::Connections))
        .expect("secondary launch must succeed by notifying primary");
    assert!(
        matches!(secondary, SingleInstanceOutcome::NotifiedExisting),
        "secondary launch must return NotifiedExisting"
    );
    assert_eq!(
        opens.lock().unwrap().as_slice(),
        &[Some(Page::Connections)],
        "primary instance must receive forwarded OpenMainWindow from secondary launch"
    );
    server.cancel_pending_open();
    assert!(
        acquire_for_launch(&data_dir, Some(Page::Rules), true)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        opens.lock().unwrap().as_slice(),
        &[Some(Page::Connections), Some(Page::Rules)]
    );

    server.shutdown().await;
    drop(guard);

    let reacquired =
        acquire_single_instance(&data_dir, None).expect("re-acquire after primary exit");
    assert!(
        matches!(reacquired, SingleInstanceOutcome::Acquired(_)),
        "after primary drops lock, next launch must acquire primary"
    );
    drop(reacquired);

    // Symlink lock file must be refused fail-closed.
    let symlink_dir = tmp.path().join("symlink-lock-dir");
    fs::create_dir_all(&symlink_dir).unwrap();
    let victim = tmp.path().join("victim.txt");
    fs::write(&victim, "intact").unwrap();
    symlink(&victim, symlink_dir.join("meowoo.lock")).unwrap();
    let sym_err =
        acquire_single_instance(&symlink_dir, None).expect_err("symlink lock path must be refused");
    assert!(matches!(sym_err, SingleInstanceError::SymlinkLockPath(_)));
    assert_eq!(fs::read_to_string(&victim).unwrap(), "intact");
}

#[tokio::test]
async fn ipc_shutdown_preserves_replacement_socket() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("ui.sock");
    let (tx, _rx) = mpsc::sync_channel(1);
    let server = spawn_ipc_server(
        IpcServerConfig::new(path.clone()),
        AppState::default(),
        tx,
        None,
    )
    .unwrap();
    fs::rename(&path, tmp.path().join("old.sock")).unwrap();
    let _replacement = StdUnixListener::bind(&path).unwrap();
    server.shutdown().await;
    assert!(StdUnixStream::connect(path).is_ok());
}

#[test]
fn reusing_a_lock_rewrites_the_whole_pid_on_the_original_inode() {
    use std::os::unix::fs::MetadataExt as _;
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join(meowoo::ipc::LOCK_FILENAME);
    fs::write(&path, b"12345678901234567890\n").unwrap();
    let original = fs::File::open(&path).unwrap();
    let SingleInstanceOutcome::Acquired(guard) = acquire_single_instance(tmp.path(), None).unwrap()
    else {
        panic!("a stale PID must not prevent acquisition");
    };
    assert_eq!(
        fs::metadata(&path).unwrap().ino(),
        original.metadata().unwrap().ino()
    );
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        format!("{}\n", std::process::id())
    );
    assert!(matches!(
        original.try_lock(),
        Err(fs::TryLockError::WouldBlock)
    ));
    drop(guard);
    original.try_lock().unwrap();
}

#[test]
fn hard_linked_lock_is_refused_before_chmod_or_pid_write() {
    let tmp = tempfile::tempdir().unwrap();
    let original = tmp.path().join("original");
    fs::write(&original, b"keep").unwrap();
    fs::set_permissions(&original, fs::Permissions::from_mode(0o644)).unwrap();
    fs::hard_link(&original, tmp.path().join("meowoo.lock")).unwrap();
    assert!(acquire_single_instance(tmp.path(), None).is_err());
    assert_eq!(fs::read(&original).unwrap(), b"keep");
    assert_eq!(
        fs::metadata(original).unwrap().permissions().mode() & 0o777,
        0o644
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn launcher_cannot_inject_backend_commands_and_server_shutdown_notifies_ui_client() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let sock = tmp.path().join("ui.sock");
    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(16);

    let server = spawn_ipc_server(
        IpcServerConfig::new(sock.clone()),
        AppState::default(),
        cmd_tx,
        None,
    )
    .expect("spawn ipc server");

    // Launcher role attempting to send UiCommand must be ignored and never reach backend_cmd_rx.
    let mut launcher = StdUnixStream::connect(&sock).expect("connect launcher");
    launcher
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    write_frame(&mut launcher, &IpcMessage::hello(ClientRole::Launcher)).unwrap();
    launcher.flush().unwrap();
    let welcome = read_frame(&mut launcher).expect("read launcher welcome");
    assert!(matches!(welcome, Some(IpcMessage::Welcome { .. })));
    write_frame(
        &mut launcher,
        &IpcMessage::command(UiCommand::SetMode(OutboundMode::Global)),
    )
    .unwrap();
    launcher.flush().unwrap();
    drop(launcher);
    assert!(
        cmd_rx.recv_timeout(Duration::from_millis(120)).is_err(),
        "launcher role must not be allowed to inject UiCommand into backend"
    );

    let conn = connect_ui_session(&sock).expect("connect ui bridge");
    assert!(conn.handle.is_connected());

    // Attach 5 clients that hang mid-handshake to verify server.shutdown() aborts them promptly.
    let mut hung_clients = Vec::new();
    for _ in 0..5 {
        hung_clients.push(StdUnixStream::connect(&sock).expect("connect hung handshake client"));
    }

    let shutdown_start = Instant::now();
    server.shutdown().await;
    assert!(
        shutdown_start.elapsed() < Duration::from_secs(1),
        "server.shutdown() must abort hung handshake clients promptly, took {:?}",
        shutdown_start.elapsed()
    );
    drop(hung_clients);

    let first = conn
        .control_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("client must observe server shutdown");
    assert!(
        matches!(first, WindowControlMessage::Shutdown { .. }),
        "expected deterministic Shutdown frame on server shutdown, got {first:?}"
    );
    assert!(wait_until(Duration::from_secs(2), || {
        !conn.handle.is_connected()
    }));
    conn.disconnect_and_join();

    // Client refuses connecting to a symlink socket path fail-closed.
    let real_sock = tmp.path().join("real.sock");
    let _listener = StdUnixListener::bind(&real_sock).unwrap();
    let sym_sock = tmp.path().join("sym-ui.sock");
    symlink(&real_sock, &sym_sock).unwrap();
    let err = connect_ui_session(&sym_sock)
        .err()
        .expect("client must refuse symlink socket");
    assert!(matches!(err, IpcClientError::UnsafeSocketPath { .. }));
    let launcher_err = send_open_main_window(&sym_sock, None, Duration::from_secs(1))
        .expect_err("launcher must refuse symlink socket");
    assert!(matches!(
        launcher_err,
        IpcClientError::UnsafeSocketPath { .. }
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn single_instance_waits_for_primary_socket_startup_and_handles_deep_data_dir() {
    let tmp = tempfile::tempdir().expect("tempdir");
    // Construct a deep data_dir exceeding macOS sun_path 104-byte limit so fallback hashing is exercised.
    let deep_dir = tmp
        .path()
        .join("very-long-segment-alpha-0123456789")
        .join("very-long-segment-beta-0123456789")
        .join("very-long-segment-gamma-0123456789");

    let primary_guard = match acquire_single_instance(&deep_dir, None).expect("acquire primary") {
        SingleInstanceOutcome::Acquired(g) => g,
        SingleInstanceOutcome::NotifiedExisting => panic!("expected primary acquisition"),
    };

    // Launch secondary BEFORE ui.sock is bound; primary binds 80ms later.
    let secondary_dir = deep_dir.clone();
    let secondary_thread =
        std::thread::spawn(move || acquire_single_instance(&secondary_dir, Some(Page::Rules)));

    tokio::time::sleep(Duration::from_millis(80)).await;
    let (cmd_tx, _cmd_rx) = mpsc::sync_channel::<UiCommand>(16);
    let opened = Arc::new(Mutex::new(Vec::<Option<Page>>::new()));
    let opened_cb = Arc::clone(&opened);
    let server = spawn_ipc_server(
        IpcServerConfig::for_data_dir(&deep_dir),
        AppState::default(),
        cmd_tx,
        Some(Arc::new(move |page| {
            opened_cb.lock().unwrap().push(page);
        })),
    )
    .expect("bind primary ipc server for deep data_dir");

    let outcome = secondary_thread
        .join()
        .unwrap()
        .expect("secondary launch must notify primary once ui.sock comes up");
    assert!(matches!(outcome, SingleInstanceOutcome::NotifiedExisting));
    assert_eq!(opened.lock().unwrap().as_slice(), &[Some(Page::Rules)]);

    server.shutdown().await;
    drop(primary_guard);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn event_flood_during_disconnect_never_swallows_visibility_downgrade() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let sock = tmp.path().join("ui.sock");
    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(64);

    let server = Arc::new(
        spawn_ipc_server(
            IpcServerConfig::new(sock.clone()),
            AppState::default(),
            cmd_tx,
            None,
        )
        .expect("spawn ipc server"),
    );

    let conn = connect_ui_session(&sock).expect("connect ui bridge");
    conn.command_tx
        .send(UiCommand::SetUiVisibility {
            main_visible: true,
            popover_visible: true,
        })
        .unwrap();
    assert_eq!(
        recv_cmd_timeout(&cmd_rx, Duration::from_secs(2)),
        UiCommand::SetUiVisibility {
            main_visible: true,
            popover_visible: true,
        }
    );

    let stop_flood = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flood_flag = Arc::clone(&stop_flood);
    let flood_server = Arc::clone(&server);
    let flood_thread = std::thread::spawn(move || {
        let mut seq = 0u64;
        while !flood_flag.load(Ordering::Relaxed) {
            seq += 1;
            flood_server.publish_event(BackendEvent::Traffic(TrafficSample {
                down: seq,
                up: seq,
                down_total: seq,
                up_total: seq,
            }));
        }
    });

    std::thread::sleep(Duration::from_millis(15));
    conn.disconnect_and_join();

    let downgraded = recv_cmd_timeout(&cmd_rx, Duration::from_secs(2));
    stop_flood.store(true, Ordering::Relaxed);
    flood_thread.join().unwrap();

    assert_eq!(
        downgraded,
        UiCommand::SetUiVisibility {
            main_visible: false,
            popover_visible: true,
        },
        "concurrent publish_event flood must never swallow disconnect visibility downgrade"
    );
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn update_window_opens_with_restored_switches_and_tracks_only_its_own_page() {
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("ui.sock");
    let (commands, _rx) = mpsc::sync_channel(32);
    let mut state = AppState::default();
    state.focus_app_update = true;
    state.update_restore = UpdateRestore::Restoring;
    let server = Arc::new(
        spawn_ipc_server(
            IpcServerConfig::new(sock.clone()),
            state,
            commands,
            Some(Arc::new(|_| {})),
        )
        .unwrap(),
    );
    server.confirm_app_update();
    assert_eq!(server.update_window_page(), None);
    server.request_open_main_window(Some(Page::Settings));
    let publisher = Arc::clone(&server);
    let restore = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        publisher.publish_event(BackendEvent::SystemProxy(SystemProxyState::Ours {
            port: 7890,
        }));
        publisher.publish_event(BackendEvent::Tun(TunStatus::Running));
        publisher.publish_event(BackendEvent::UpdateRestore(UpdateRestore::Idle));
    });
    let window = connect_ui_session(&sock).unwrap();
    restore.await.unwrap();
    assert!(window.initial_state.system_proxy.is_ours());
    assert!(window.initial_state.tun_status.is_active());
    assert_eq!(window.initial_state.update_restore, UpdateRestore::Idle);
    assert_eq!(window.initial_state.page, Page::Settings);
    assert!(window.initial_state.focus_app_update);
    assert!(window.initial_state.app_update_confirmed);
    assert_eq!(server.update_window_page(), Some(Page::Settings));
    window
        .command_tx
        .send(UiCommand::WindowPage(Page::Logs))
        .unwrap();
    assert!(wait_until(Duration::from_secs(2), || server
        .update_window_page()
        == Some(Page::Logs)));
    window.disconnect_and_join();
    assert!(wait_until(Duration::from_secs(2), || server
        .update_window_page()
        .is_none()));

    server.publish_event(BackendEvent::UpdateRestore(UpdateRestore::Restoring));
    let next = connect_ui_session_with_timeout(&sock, Duration::from_secs(2)).unwrap();
    assert_eq!(next.initial_state.update_restore, UpdateRestore::Restoring);
    assert!(!next.initial_state.focus_app_update);
    assert!(!next.initial_state.app_update_confirmed);
    assert_eq!(next.initial_state.page, Page::Overview);
    next.disconnect_and_join();
    Arc::try_unwrap(server).ok().unwrap().shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_page_does_not_pollute_hub_state_and_ttl_cancel_and_distinct_pages_work() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let sock = tmp.path().join("ui.sock");
    let (cmd_tx, _cmd_rx) = mpsc::sync_channel::<UiCommand>(32);

    let spawns = Arc::new(AtomicUsize::new(0));
    let spawns_cb = Arc::clone(&spawns);
    let server = spawn_ipc_server(
        IpcServerConfig::new(sock.clone())
            .with_open_spawn_inflight_ttl(Duration::from_millis(80))
            .with_open_dedup_window(Duration::from_secs(2)),
        AppState::default(),
        cmd_tx,
        Some(Arc::new(move |_| {
            spawns_cb.fetch_add(1, Ordering::SeqCst);
        })),
    )
    .expect("spawn ipc server");

    // 1. Trigger spawn with `Page::Settings`, then expire TTL -> next spawn is allowed and
    //    `cancel_pending_open` also resets immediately.
    assert_eq!(
        server.request_open_main_window(Some(Page::Settings)),
        OpenMainWindowDecision::Spawned
    );
    tokio::time::sleep(Duration::from_millis(110)).await;
    assert_eq!(
        server.request_open_main_window(Some(Page::Rules)),
        OpenMainWindowDecision::Spawned
    );
    server.cancel_pending_open();
    assert_eq!(
        server.request_open_main_window(Some(Page::Settings)),
        OpenMainWindowDecision::Spawned
    );
    assert_eq!(spawns.load(Ordering::SeqCst), 3);

    // 2. Connecting window inherits `Page::Settings`, while `hub.state.page` remains `Overview`.
    let conn1 = connect_ui_session(&sock).expect("connect window 1");
    assert_eq!(conn1.initial_state.page, Page::Settings);
    assert_eq!(server.state_snapshot().page, Page::Overview);

    // 3. Connected window receives distinct target page even within `open_dedup_window`.
    assert_eq!(
        server.request_open_main_window(Some(Page::Settings)),
        OpenMainWindowDecision::ForwardedToExisting
    );
    assert_eq!(
        server.request_open_main_window(Some(Page::Settings)),
        OpenMainWindowDecision::Deduplicated
    );
    assert_eq!(
        server.request_open_main_window(Some(Page::Rules)),
        OpenMainWindowDecision::ForwardedToExisting
    );
    assert_eq!(
        conn1
            .control_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap(),
        WindowControlMessage::OpenMainWindow {
            page: Some(Page::Settings)
        }
    );
    assert_eq!(
        conn1
            .control_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap(),
        WindowControlMessage::OpenMainWindow {
            page: Some(Page::Rules)
        }
    );

    // 4. After window 1 closes and window 2 opens with `page: None`, it lands on `Overview` (not stuck on `Settings`).
    conn1.disconnect_and_join();
    assert!(wait_until(Duration::from_secs(2), || {
        server.connected_ui_count() == 0
    }));
    assert_eq!(
        server.request_open_main_window(None),
        OpenMainWindowDecision::Spawned
    );
    let mut conn2 = connect_ui_session(&sock).expect("connect window 2");
    assert_eq!(conn2.initial_state.page, Page::Overview);

    // 5. Event arriving BEFORE `on_waker_ready` triggers an immediate wake upon registration (no lost wakeup).
    server.publish_event(BackendEvent::ExitIp {
        request: 1,
        checked_at: 42,
        country: None,
        ip: Some("198.51.100.7".to_string()),
        location: None,
    });
    assert!(
        wait_until(Duration::from_secs(2), || {
            conn2.event_rx.try_recv().is_ok()
        }),
        "event must arrive before waker registration"
    );
    let wakes = Arc::new(AtomicUsize::new(0));
    let wakes_cb = Arc::clone(&wakes);
    let registrar = conn2.on_waker_ready.take().unwrap();
    registrar(Box::new(move || {
        wakes_cb.fetch_add(1, Ordering::SeqCst);
    }));
    assert!(
        wakes.load(Ordering::SeqCst) >= 1,
        "registering waker after an earlier event must fire pending wake immediately"
    );

    let threads = conn2.take_threads();
    let cmd_tx = conn2.command_tx;
    let ctrl_rx = conn2.control_rx;
    let handle = conn2.handle.clone();
    let watcher = std::thread::spawn(move || {
        let msg = ctrl_rx.recv_timeout(Duration::from_secs(2)).ok();
        handle.disconnect();
        msg
    });
    let notified = server
        .shutdown_ui_clients("applying app update", Duration::from_secs(2))
        .await;
    let got_ctrl = watcher.join().unwrap();
    assert_eq!(notified, 1);
    assert_eq!(
        got_ctrl,
        Some(WindowControlMessage::Shutdown {
            reason: Some("applying app update".to_string()),
        })
    );
    assert_eq!(server.connected_ui_count(), 0);

    drop(cmd_tx);
    drop(conn2.event_rx);
    threads.disconnect_and_join();
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tray_menu_reads_live_backend_events_without_a_window() {
    use meowoo_model::{SubscriptionMeta, TrafficAccountingSummary, TrafficLedger};
    use meowoo_tray::TrayCopy;

    let tmp = tempfile::tempdir().unwrap();
    let (cmd_tx, cmd_rx) = mpsc::sync_channel(8);
    let server = spawn_ipc_server(
        IpcServerConfig::for_data_dir(tmp.path()),
        AppState::default(),
        cmd_tx,
        Some(Arc::new(|_| panic!("tray refresh opened a window"))),
    )
    .unwrap();
    server.publish_event(BackendEvent::CoreStatus(CoreStatus::Running {
        version: "0.30.0".into(),
        pid: Some(1234),
        started_at_unix: 1_700_000_000,
        under_helper: false,
    }));
    server.publish_event(BackendEvent::ActivePort(Port::DEV_MIXED));
    server.publish_event(BackendEvent::Subscriptions(
        vec![SubscriptionMeta {
            id: "active".into(),
            name: "测试订阅".into(),
            used_bytes: Some(10 << 30),
            total_bytes: Some(100 << 30),
            ..Default::default()
        }],
        Some("active".into()),
    ));
    server.publish_event(BackendEvent::Proxies(sample_proxies_snapshot()));
    let initial = server.tray_menu_snapshot().unwrap().quick;
    assert!(initial.subscriptions.title.contains("测试订阅"));
    assert!(initial.exit_line.contains("JP-01"));
    assert!(initial.usage_line.contains("余 90.00 GB"));
    assert_eq!(initial.copy_port, Some(Port::DEV_MIXED));
    assert!(initial.budget.is_none());

    server.publish_event(BackendEvent::TrafficAccounting(Box::new(
        TrafficAccountingSummary {
            as_of_unix: 1_700_000_000,
            ..Default::default()
        },
    )));
    server.publish_event(BackendEvent::ActivePort(Port::try_new(28732).unwrap()));
    server.publish_event(BackendEvent::ExitChecking(42));
    assert!(
        server
            .tray_menu_snapshot()
            .unwrap()
            .quick
            .check_title
            .contains("正在检测")
    );
    server.publish_event(BackendEvent::ExitIp {
        request: 42,
        checked_at: 1,
        country: None,
        ip: Some("203.0.113.58".into()),
        location: None,
    });
    let next = server.tray_menu_snapshot().unwrap().quick;
    assert!(next.budget.is_some());
    assert!(next.check_title.contains("203.0.113.58"));
    assert_eq!(
        TrayCopy::Address.text(next.copy_port.unwrap()),
        "http://127.0.0.1:28732"
    );
    let mut ledger = TrafficLedger::default();
    ledger.calibrate_subscription("active", 91 << 30, 1_700_000_000);
    server.update_background_usage(&ledger.summarize(1_700_000_000, &[], Some("active")));
    let crossed = server.tray_menu_snapshot().unwrap().quick;
    assert!(crossed.usage_line.contains("余 9.00 GB"));
    assert!(crossed.usage_line.contains("用量已达 90%"));
    assert!(crossed.usage_line.contains("暂无预测"));
    assert!(crossed.budget.is_some());
    let mut current = ledger.summarize(1_700_000_000, &[], Some("active"));
    current.today.proxy_down = 987;
    current
        .sampled_rankings
        .entry(meowoo_model::StatsRange::Days7)
        .or_default();
    server.publish_event(BackendEvent::TrafficAccounting(Box::new(current)));
    assert!(
        !server
            .state_snapshot()
            .traffic_accounting
            .sampled_rankings
            .is_empty()
    );
    server.update_background_usage(&ledger.summarize(1_700_000_010, &[], Some("active")));
    assert_eq!(
        server.state_snapshot().traffic_accounting.today.proxy_down,
        987
    );
    server.update_background_usage(&ledger.summarize(1_700_086_400, &[], Some("active")));
    assert_eq!(
        server.state_snapshot().traffic_accounting.today.proxy_down,
        0
    );
    assert!(
        server
            .state_snapshot()
            .traffic_accounting
            .sampled_rankings
            .is_empty()
    );
    assert_eq!(server.connected_ui_count(), 0);
    assert!(cmd_rx.try_recv().is_err());
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disconnect_preserves_live_rates_while_taking_over_and_zeros_when_hibernating() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let sock = tmp.path().join("ui.sock");
    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);

    let spawn_count = Arc::new(AtomicUsize::new(0));
    let spawn_cb = Arc::clone(&spawn_count);
    let server = spawn_ipc_server(
        IpcServerConfig::new(sock.clone()),
        AppState::default(),
        cmd_tx,
        Some(Arc::new(move |_| {
            spawn_cb.fetch_add(1, Ordering::SeqCst);
        })),
    )
    .expect("spawn ipc server");

    server.publish_event(BackendEvent::CoreStatus(CoreStatus::Running {
        version: "v1.0.0".into(),
        pid: Some(1234),
        started_at_unix: 1_700_000_000,
        under_helper: false,
    }));
    server.publish_event(BackendEvent::SystemProxy(SystemProxyState::Ours {
        port: 17890,
    }));
    server.publish_event(BackendEvent::Traffic(TrafficSample {
        up: 120_000,
        down: 850_000,
        up_total: 1_000_000,
        down_total: 8_000_000,
    }));

    let conn = connect_ui_session(&sock).expect("connect ui window");
    assert!(wait_until(Duration::from_secs(2), || {
        server.connected_ui_count() == 1
    }));
    conn.disconnect_and_join();
    let downgraded = recv_cmd_timeout(&cmd_rx, Duration::from_secs(2));
    assert_eq!(
        downgraded,
        UiCommand::SetUiVisibility {
            main_visible: false,
            popover_visible: false,
        }
    );

    // Rates must NOT be zeroed on window close while taking over traffic!
    assert_eq!(server.tray_traffic_snapshot(), (true, 120_000, 850_000));

    // Subsequent background /traffic events continue updating live rates without spawning window.
    server.publish_event(BackendEvent::Traffic(TrafficSample {
        up: 256_000,
        down: 2_048_000,
        up_total: 1_256_000,
        down_total: 10_048_000,
    }));
    assert_eq!(server.tray_traffic_snapshot(), (true, 256_000, 2_048_000));
    assert_eq!(
        spawn_count.load(Ordering::SeqCst),
        0,
        "background traffic updates must never wake meowoo-window"
    );

    // Turning off takeover while hidden clears transient rates cleanly.
    server.publish_event(BackendEvent::SystemProxy(SystemProxyState::Off));
    assert_eq!(server.tray_traffic_snapshot(), (false, 0, 0));

    // When NOT taking over traffic, closing the window zeros transient rates.
    server.publish_event(BackendEvent::Traffic(TrafficSample {
        up: 42_000,
        down: 99_000,
        up_total: 1_298_000,
        down_total: 10_147_000,
    }));
    let conn2 = connect_ui_session(&sock).expect("connect second window");
    assert!(wait_until(Duration::from_secs(2), || {
        server.connected_ui_count() == 1
    }));
    conn2.disconnect_and_join();
    let _ = recv_cmd_timeout(&cmd_rx, Duration::from_secs(2));
    assert_eq!(server.tray_traffic_snapshot(), (false, 0, 0));

    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn toast_reaches_a_window_once_instead_of_replaying_on_every_open() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let sock = tmp.path().join("ui.sock");
    let (cmd_tx, _cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(32);
    let server = Arc::new(
        spawn_ipc_server(
            IpcServerConfig::new(sock.clone()),
            AppState::default(),
            cmd_tx,
            None,
        )
        .expect("spawn ipc server"),
    );
    let pump_thread = spawn_std_event_pump(ev_rx, Arc::clone(&server)).expect("spawn event pump");
    let toast = |title: &str| ToastNotice::new(ToastLevel::Info, title, None, None);

    // Raised with no window open (e.g. port fallback at launch): the next window shows it once.
    ev_tx
        .send(BackendEvent::Toast(toast("端口 7890 已被占用")))
        .unwrap();
    assert!(wait_until(Duration::from_secs(2), || server
        .state_snapshot()
        .toast
        .is_some()));
    let conn = connect_ui_session(&sock).expect("first window");
    assert_eq!(
        conn.initial_state.toast.as_ref().map(|t| t.title.as_str()),
        Some("端口 7890 已被占用")
    );
    conn.disconnect_and_join();
    assert!(wait_until(Duration::from_secs(2), || server
        .connected_ui_count()
        == 0));

    let conn = connect_ui_session(&sock).expect("reopened window");
    assert_eq!(
        conn.initial_state.toast, None,
        "a shown toast must not replay"
    );

    // Raised while a window is open: delivered live, then gone for later windows.
    ev_tx
        .send(BackendEvent::Toast(toast("TUN 模式已关闭")))
        .unwrap();
    assert!(wait_until(Duration::from_secs(2), || matches!(
        conn.event_rx.try_recv(),
        Ok(BackendEvent::Toast(t)) if t.title == "TUN 模式已关闭"
    )));
    conn.disconnect_and_join();
    assert!(wait_until(Duration::from_secs(2), || server
        .connected_ui_count()
        == 0));
    let conn = connect_ui_session(&sock).expect("window after live toast");
    assert_eq!(conn.initial_state.toast, None);
    assert_eq!(server.state_snapshot().toast, None);
    conn.disconnect_and_join();

    drop(ev_tx);
    pump_thread.join().unwrap();
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn partial_frame_times_out_without_breaking_idle_connections() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let sock = tmp.path().join("ui.sock");
    let (cmd_tx, _cmd_rx) = mpsc::sync_channel::<UiCommand>(16);

    let server = spawn_ipc_server(
        IpcServerConfig::new(sock.clone()).with_frame_read_timeout(Duration::from_millis(120)),
        AppState::default(),
        cmd_tx,
        None,
    )
    .expect("spawn ipc server");

    let idle_conn = connect_ui_session(&sock).expect("connect idle window");
    assert!(wait_until(Duration::from_secs(2), || {
        server.connected_ui_count() == 1
    }));
    tokio::time::sleep(Duration::from_millis(220)).await;
    assert_eq!(
        server.connected_ui_count(),
        1,
        "idle client must not be disconnected by per-frame read timeout"
    );

    let mut stalled = StdUnixStream::connect(&sock).expect("connect stalled peer");
    stalled
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    write_frame(&mut stalled, &IpcMessage::hello(ClientRole::UiWindow)).unwrap();
    stalled.flush().unwrap();
    let _welcome = read_frame(&mut stalled).expect("read welcome");
    assert!(wait_until(Duration::from_secs(2), || {
        server.connected_ui_count() == 2
    }));

    let fake_len = (meowoo_ipc::DEFAULT_MAX_FRAME_BYTES as u32).to_be_bytes();
    stalled.write_all(&fake_len).unwrap();
    stalled.write_all(b"{").unwrap();
    stalled.flush().unwrap();

    assert!(
        wait_until(Duration::from_secs(2), || server.connected_ui_count() == 1),
        "server must disconnect peer that stalls mid-frame"
    );
    drop(stalled);
    idle_conn.disconnect_and_join();
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_pending_open_generation_ignores_stale_exiting_window() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let sock = tmp.path().join("ui.sock");
    let (cmd_tx, _cmd_rx) = mpsc::sync_channel::<UiCommand>(16);
    let gens = Arc::new(Mutex::new(Vec::<u64>::new()));
    let gens_cb = Arc::clone(&gens);

    let server = spawn_ipc_server_with_open_generation(
        IpcServerConfig::new(sock.clone()).with_open_spawn_inflight_ttl(Duration::from_secs(10)),
        AppState::default(),
        cmd_tx,
        Some(Arc::new(move |_page, generation| {
            gens_cb.lock().unwrap().push(generation);
        })),
    )
    .expect("spawn server");

    assert_eq!(
        server.request_open_main_window(Some(Page::Rules)),
        OpenMainWindowDecision::Spawned
    );
    let gen1 = gens.lock().unwrap()[0];

    let conn1 = connect_ui_session(&sock).expect("connect window 1");
    conn1.disconnect_and_join();
    assert!(wait_until(Duration::from_secs(2), || {
        server.connected_ui_count() == 0
    }));

    assert_eq!(
        server.request_open_main_window(Some(Page::Settings)),
        OpenMainWindowDecision::Spawned
    );
    let gen2 = gens.lock().unwrap()[1];
    assert_ne!(gen1, gen2);

    assert!(
        !server.cancel_pending_open_generation(gen1),
        "stale generation must not clear active spawn gate"
    );
    assert_eq!(
        server.request_open_main_window(Some(Page::Logs)),
        OpenMainWindowDecision::Deduplicated,
        "gen2 must still deduplicate bursts after stale gen1 exit"
    );

    assert!(server.cancel_pending_open_generation(gen2));
    assert_eq!(
        server.request_open_main_window(Some(Page::Dns)),
        OpenMainWindowDecision::Spawned
    );
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn priority_control_channel_delivers_open_main_window_under_event_flood() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let sock = tmp.path().join("ui.sock");
    let (cmd_tx, _cmd_rx) = mpsc::sync_channel::<UiCommand>(16);

    let server = spawn_ipc_server(
        IpcServerConfig::new(sock.clone()),
        AppState::default(),
        cmd_tx,
        None,
    )
    .expect("spawn server");

    let mut raw = StdUnixStream::connect(&sock).expect("connect raw");
    raw.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    write_frame(&mut raw, &IpcMessage::hello(ClientRole::UiWindow)).unwrap();
    raw.flush().unwrap();
    let welcome = read_frame(&mut raw).expect("read welcome").expect("frame");
    assert!(matches!(welcome, IpcMessage::Welcome { .. }));

    // Use 8 KiB log frames (~4.9 MiB total) so unread kernel Unix-socket buffers fill after a
    // handful of frames and backpressure `event_tx` (512 slots) deterministically regardless of
    // worker-thread scheduling.
    let payload = "x".repeat(8192);
    for i in 0..600u64 {
        server.publish_event(BackendEvent::LogsBatch(vec![LogEntry {
            id: i,
            message: payload.clone(),
            ..LogEntry::default()
        }]));
    }

    assert_eq!(
        server.request_open_main_window(Some(Page::Proxies)),
        OpenMainWindowDecision::ForwardedToExisting
    );

    let mut saw_open_at = None;
    let mut events_after_open = 0usize;
    for idx in 0..650 {
        match read_frame(&mut raw) {
            Ok(Some(IpcMessage::OpenMainWindow {
                page: Some(Page::Proxies),
            })) => {
                saw_open_at = Some(idx);
            }
            Ok(Some(IpcMessage::Event { .. })) => {
                if saw_open_at.is_some() {
                    events_after_open += 1;
                    if events_after_open >= 100 {
                        break;
                    }
                }
            }
            Ok(Some(_)) => {}
            other => panic!("unexpected frame while draining priority test at {idx}: {other:?}"),
        }
    }
    assert!(
        saw_open_at.is_some(),
        "OpenMainWindow must arrive via priority control channel even when event_tx is saturated"
    );
    assert!(
        events_after_open >= 100,
        "OpenMainWindow (at frame {saw_open_at:?}) must preempt backlogged events rather than queueing behind them (only {events_after_open} events followed)"
    );

    drop(raw);
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn single_instance_probe_timeout_does_not_unlink_live_socket() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let data_dir = tmp.path().join("data");
    fs::create_dir_all(&data_dir).unwrap();
    let sock = data_dir.join("ui.sock");

    let listener = StdUnixListener::bind(&sock).expect("bind live socket");
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    let stalled_server = std::thread::spawn(move || {
        if let Ok((_stream, _)) = listener.accept() {
            let _ = stop_rx.recv_timeout(Duration::from_secs(3));
        }
    });

    let err =
        acquire_single_instance_with_socket(&data_dir, &sock, None, Duration::from_millis(300))
            .expect_err("stalled live socket must NOT be treated as stale");
    assert!(
        matches!(err, SingleInstanceError::AlreadyRunningUnreachable { .. }),
        "expected AlreadyRunningUnreachable, got {err:?}"
    );
    assert!(
        sock.exists(),
        "probe timeout must NEVER unlink a live ui.sock"
    );

    let _ = stop_tx.send(());
    stalled_server.join().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deferred_visibility_downgrade_does_not_overwrite_newer_reconnected_window() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let sock = tmp.path().join("ui.sock");
    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(1);
    cmd_tx.send(UiCommand::ReloadConfig).unwrap();

    let server = spawn_ipc_server(
        IpcServerConfig::new(sock.clone()),
        AppState::default(),
        cmd_tx,
        None,
    )
    .expect("spawn server");

    let conn1 = connect_ui_session(&sock).expect("connect window 1");
    assert!(wait_until(Duration::from_secs(2), || {
        server.connected_ui_count() == 1
    }));
    conn1.disconnect_and_join();
    assert!(wait_until(Duration::from_secs(2), || {
        server.connected_ui_count() == 0
    }));

    let conn2 = connect_ui_session(&sock).expect("connect window 2");
    conn2
        .command_tx
        .send(UiCommand::SetUiVisibility {
            main_visible: true,
            popover_visible: false,
        })
        .unwrap();

    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(
        recv_cmd_timeout(&cmd_rx, Duration::from_secs(2)),
        UiCommand::ReloadConfig
    );

    let mut vis_cmds = Vec::new();
    let deadline = Instant::now() + Duration::from_millis(250);
    while Instant::now() < deadline {
        if let Ok(cmd) = cmd_rx.recv_timeout(Duration::from_millis(30))
            && matches!(cmd, UiCommand::SetUiVisibility { .. })
        {
            vis_cmds.push(cmd);
        }
    }
    assert_eq!(
        vis_cmds.last(),
        Some(&UiCommand::SetUiVisibility {
            main_visible: true,
            popover_visible: false,
        }),
        "stale deferred disconnect downgrade must never overwrite reconnected window's visibility; got {vis_cmds:?}"
    );

    conn2.disconnect_and_join();
    server.shutdown().await;
}

#[test]
fn secondary_takes_over_only_after_owner_releases_its_lock() {
    let dir = tempfile::tempdir().unwrap();
    let socket = resolve_ui_socket_path(dir.path());
    let primary =
        acquire_single_instance_with_socket(dir.path(), &socket, None, Duration::MAX).unwrap();
    assert!(matches!(primary, SingleInstanceOutcome::Acquired(_)));
    std::thread::scope(|scope| {
        let secondary = scope.spawn(|| {
            acquire_single_instance_with_socket(
                dir.path(),
                &socket,
                Some(Page::Stats),
                Duration::from_secs(2),
            )
        });
        std::thread::sleep(Duration::from_millis(80));
        assert!(!secondary.is_finished());
        drop(primary);
        let takeover = secondary.join().unwrap().unwrap();
        let SingleInstanceOutcome::Acquired(guard) = takeover else {
            panic!("secondary did not take over")
        };
        let file = std::fs::File::open(guard.lock_path()).unwrap();
        assert!(matches!(
            file.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        drop(guard);
        file.try_lock().unwrap();
    });
}
