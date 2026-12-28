use super::*;

#[cfg(unix)]
#[tokio::test]
async fn live_backend_helper_takeover_hot_tun_toggle_disconnect_recovery_and_uninstall() {
    use meowoo_helper_proto::{
        HelperRequest, HelperResponse, HelperStatus, PROTOCOL_VERSION, decode_request,
        encode_response,
    };
    use meowoo_platform::helper::{HelperInstallError, HelperInstallRequest};
    use std::sync::atomic::{AtomicBool, AtomicU32};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().join("app"));
    dirs.ensure_layout().expect("layout");
    let Ok(real_meow) = CoreStore::new(dirs.clone(), None).resolve_binary() else {
        return;
    };

    let helper_sock = tmp.path().join("mock-helper.sock");
    let helper_api_sock = tmp.path().join("mock-helper-api.sock");
    let helper_dirs = AppDirs::from_root(tmp.path().join("helper-root"));
    helper_dirs.ensure_layout().expect("helper layout");
    let helper_secret = ensure_secret_file(&helper_dirs).expect("helper secret");
    let fake_helper_bin = tmp.path().join("meowoo-helper");
    std::fs::write(&fake_helper_bin, b"stub").expect("write helper bin");

    struct FakeHelperState {
        installed: AtomicBool,
        simulate_disconnect: AtomicBool,
        protocol_override: AtomicU32,
        apply_count: AtomicU32,
        core: tokio::sync::Mutex<Option<ManagedCore>>,
        tun_enabled: AtomicBool,
        helper_dirs: AppDirs,
        api_sock: PathBuf,
        meow_bin: PathBuf,
        socket_path: PathBuf,
    }

    let state = Arc::new(FakeHelperState {
        installed: AtomicBool::new(false),
        simulate_disconnect: AtomicBool::new(false),
        protocol_override: AtomicU32::new(PROTOCOL_VERSION),
        apply_count: AtomicU32::new(0),
        core: tokio::sync::Mutex::new(None),
        tun_enabled: AtomicBool::new(false),
        helper_dirs: helper_dirs.clone(),
        api_sock: helper_api_sock.clone(),
        meow_bin: real_meow,
        socket_path: helper_sock.clone(),
    });

    let server_cancel = CancellationToken::new();
    let api_proxy_task = spawn_mock_helper_api_proxy(
        helper_api_sock,
        helper_dirs.control_sock.clone(),
        helper_secret,
        server_cancel.clone(),
    );
    let srv_state = Arc::clone(&state);
    let srv_cancel = server_cancel.clone();
    let listener = tokio::net::UnixListener::bind(&helper_sock).expect("bind mock helper sock");
    let server_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = srv_cancel.cancelled() => break,
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { continue };
                    let st = Arc::clone(&srv_state);
                    tokio::spawn(async move {
                        if !st.installed.load(Ordering::Acquire)
                            || st.simulate_disconnect.load(Ordering::Acquire)
                        {
                            return;
                        }
                        let (r, mut w) = stream.into_split();
                        let mut reader = BufReader::new(r);
                        let mut line = String::new();
                        if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                            return;
                        }
                        let proto_ver = st.protocol_override.load(Ordering::Acquire);
                        let resp = if proto_ver != PROTOCOL_VERSION {
                            HelperResponse::VersionMismatch {
                                installed: proto_ver,
                                expected: PROTOCOL_VERSION,
                            }
                        } else {
                            match decode_request(line.as_bytes()) {
                                Ok(HelperRequest::Ping | HelperRequest::Status) => {
                                    let mut guard = st.core.lock().await;
                                    let running = match guard.as_mut() {
                                        Some(c) => matches!(c.try_wait(), Ok(None)),
                                        None => false,
                                    };
                                    if !running {
                                        *guard = None;
                                        st.tun_enabled.store(false, Ordering::Release);
                                    }
                                    HelperResponse::Ok {
                                        status: HelperStatus {
                                            protocol_version: PROTOCOL_VERSION,
                                            core_running: running,
                                            core_version: Some("0.30.0".into()),
                                            core_pid: guard.as_ref().and_then(ManagedCore::pid),
                                            tun_enabled: st.tun_enabled.load(Ordering::Acquire) && running,
                                            restart_count: 0,
                                            gave_up: false,
                                            control_socket_path: Some(
                                                st.api_sock.display().to_string(),
                                            ),
                                        },
                                    }
                                }
                                Ok(HelperRequest::ApplyCore {
                                    config_yaml,
                                    tun_enabled,
                                }) => {
                                    st.apply_count.fetch_add(1, Ordering::AcqRel);
                                    // Strip `tun:` block before feeding unprivileged real `meow` so the
                                    // mock privileged helper simulates root utun hot-reload cleanly.
                                    let mut parsed: serde_json::Value =
                                        serde_saphyr::from_str(&config_yaml).unwrap();
                                    if let Some(obj) = parsed.as_object_mut() {
                                        obj.remove("tun");
                                    }
                                    let safe_yaml = serde_saphyr::to_string(&parsed).unwrap();
                                    let mut guard = st.core.lock().await;
                                    let running = match guard.as_mut() {
                                        Some(c) => matches!(c.try_wait(), Ok(None)),
                                        None => false,
                                    };
                                    if running {
                                        let secret =
                                            std::fs::read_to_string(&st.helper_dirs.secret_file)
                                                .unwrap_or_default()
                                                .trim()
                                                .to_string();
                                        let c = CoreClient::new(
                                            ControlEndpoint::Unix(
                                                st.helper_dirs.control_sock.clone(),
                                            ),
                                            Some(secret),
                                        );
                                        let _ = c.reload_config_yaml(&safe_yaml).await;
                                        st.tun_enabled.store(tun_enabled, Ordering::Release);
                                    } else {
                                        atomic_write_private(
                                            &st.helper_dirs.config_yaml,
                                            safe_yaml.as_bytes(),
                                        )
                                        .unwrap();
                                        let child =
                                            ManagedCore::spawn(&st.meow_bin, &st.helper_dirs)
                                                .unwrap();
                                        let deadline =
                                            std::time::Instant::now() + Duration::from_secs(5);
                                        while !st.helper_dirs.control_sock.exists()
                                            && std::time::Instant::now() < deadline
                                        {
                                            tokio::time::sleep(Duration::from_millis(25)).await;
                                        }
                                        *guard = Some(child);
                                        st.tun_enabled.store(tun_enabled, Ordering::Release);
                                    }
                                    HelperResponse::Ok {
                                        status: HelperStatus {
                                            protocol_version: PROTOCOL_VERSION,
                                            core_running: true,
                                            core_version: Some("0.30.0".into()),
                                            core_pid: guard.as_ref().and_then(ManagedCore::pid),
                                            tun_enabled,
                                            restart_count: 0,
                                            gave_up: false,
                                            control_socket_path: Some(
                                                st.api_sock.display().to_string(),
                                            ),
                                        },
                                    }
                                }
                                Ok(HelperRequest::StopCore) => {
                                    if let Some(mut c) = st.core.lock().await.take() {
                                        c.stop_gracefully().await;
                                    }
                                    st.tun_enabled.store(false, Ordering::Release);
                                    HelperResponse::Ok {
                                        status: HelperStatus {
                                            protocol_version: PROTOCOL_VERSION,
                                            core_running: false,
                                            core_version: Some("0.30.0".into()),
                                            core_pid: None,
                                            tun_enabled: false,
                                            restart_count: 0,
                                            gave_up: false,
                                            control_socket_path: Some(
                                                st.api_sock.display().to_string(),
                                            ),
                                        },
                                    }
                                }
                                Ok(HelperRequest::RollbackCore) => {
                                    let guard = st.core.lock().await;
                                    HelperResponse::Ok {
                                        status: HelperStatus {
                                            protocol_version: PROTOCOL_VERSION,
                                            core_running: guard.is_some(),
                                            core_version: Some("0.30.0".into()),
                                            core_pid: guard.as_ref().and_then(ManagedCore::pid),
                                            tun_enabled: st.tun_enabled.load(Ordering::Acquire),
                                            restart_count: 0,
                                            gave_up: false,
                                            control_socket_path: Some(
                                                st.api_sock.display().to_string(),
                                            ),
                                        },
                                    }
                                }
                                _ => HelperResponse::Error {
                                    code: "bad_request".into(),
                                    message: "unsupported".into(),
                                },
                            }
                        };
                        let encoded = encode_response(&resp).unwrap();
                        let _ = w.write_all(&encoded).await;
                        let _ = w.flush().await;
                    });
                }
            }
        }
        if let Some(mut c) = srv_state.core.lock().await.take() {
            c.stop_gracefully().await;
        }
    });

    struct MockInstaller {
        state: Arc<FakeHelperState>,
    }
    impl HelperServiceInstaller for MockInstaller {
        fn install(&self, _req: &HelperInstallRequest) -> Result<(), HelperInstallError> {
            self.state
                .protocol_override
                .store(PROTOCOL_VERSION, Ordering::Release);
            self.state.installed.store(true, Ordering::Release);
            Ok(())
        }
        fn uninstall(&self, _log: Option<&std::path::Path>) -> Result<(), HelperInstallError> {
            self.state.installed.store(false, Ordering::Release);
            // Simulate launchctl bootout stopping core gracefully before removing socket
            let st = Arc::clone(&self.state);
            let handle = tokio::runtime::Handle::current();
            handle.block_on(async move {
                if let Some(mut c) = st.core.lock().await.take() {
                    c.stop_gracefully().await;
                }
                st.tun_enabled.store(false, Ordering::Release);
            });
            let _ = std::fs::remove_file(&self.state.socket_path);
            Ok(())
        }
    }

    let port = pick_free_port();
    let settings = AppSettings {
        mixed_port: port,
        ..AppSettings::default()
    };
    let (cmd_tx, cmd_rx) = async_mpsc::channel::<UiCommand>(32);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
    let waker: SharedWaker = Arc::new(Mutex::new(None));
    let sysproxy = Arc::new(SystemProxyService::new(MockSystemProxy::new(
        OsProxySnapshot::default(),
        vec![],
    )));
    let mut helper_bridge = HelperBridge::new(
        HelperEndpointPolicy::IsolatedOverride(helper_sock.clone()),
        Arc::new(MockInstaller {
            state: Arc::clone(&state),
        }),
        true,
    );
    helper_bridge.helper_binary_override = Some(fake_helper_bin);

    let actor = tokio::spawn(run_backend_with_deps(
        BackendDeps {
            dirs: dirs.clone(),
            settings,
            allow_auto_app_update: false,
            sysproxy,
            helper: helper_bridge,
            keychain: Arc::new(PlatformKeychain),
            intervals: BackendIntervals::PRODUCTION,
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        cmd_rx,
        ev_tx,
        waker,
    ));

    let wait_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut user_started = false;
    while tokio::time::Instant::now() < wait_deadline {
        while let Ok(ev) = ev_rx.try_recv() {
            if let BackendEvent::CoreStatus(CoreStatus::Running {
                under_helper: false,
                ..
            }) = ev
            {
                user_started = true;
            }
        }
        if user_started {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(user_started, "core should initially start in user mode");

    cmd_tx.try_send(UiCommand::ToggleTun).expect("ToggleTun ON");
    let mut saw_installing = false;
    let mut helper_pid: Option<u32> = None;
    let mut tun_running = false;
    let tun_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < tun_deadline {
        while let Ok(ev) = ev_rx.try_recv() {
            match ev {
                BackendEvent::Tun(TunStatus::InstallingHelper) => saw_installing = true,
                BackendEvent::CoreStatus(CoreStatus::Running {
                    under_helper: true,
                    pid,
                    ..
                }) => helper_pid = pid,
                BackendEvent::Tun(TunStatus::Running) => tun_running = true,
                _ => {}
            }
        }
        if saw_installing && helper_pid.is_some() && tun_running {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(saw_installing, "expected InstallingHelper transition");
    assert!(tun_running, "expected TunStatus::Running after install");
    let pid_under_helper = helper_pid.expect("expected Running with under_helper == true");

    cmd_tx
        .try_send(UiCommand::ToggleTun)
        .expect("ToggleTun OFF");
    let off_deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    let mut tun_off = false;
    while tokio::time::Instant::now() < off_deadline {
        while let Ok(ev) = ev_rx.try_recv() {
            if matches!(ev, BackendEvent::Tun(TunStatus::Off)) {
                tun_off = true;
            }
        }
        if tun_off {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(tun_off, "expected TunStatus::Off after hot reload");
    assert_eq!(
        state.core.lock().await.as_ref().and_then(ManagedCore::pid),
        Some(pid_under_helper),
        "turning TUN off must hot-reload without restarting helper core PID"
    );
    assert!(
        tokio::net::TcpStream::connect(("127.0.0.1", port.get()))
            .await
            .is_ok(),
        "mixed port must remain open across TUN toggle"
    );

    // Unexpected exit of helper-managed core triggers Backoff -> automatic recovery under helper
    if let Some(mut c) = state.core.lock().await.take() {
        c.stop_gracefully().await;
    }
    let recover_deadline = tokio::time::Instant::now() + Duration::from_secs(12);
    let mut saw_backoff = false;
    let mut recovered_pid: Option<u32> = None;
    while tokio::time::Instant::now() < recover_deadline {
        while let Ok(ev) = ev_rx.try_recv() {
            match ev {
                BackendEvent::CoreStatus(CoreStatus::Backoff { .. }) => saw_backoff = true,
                BackendEvent::CoreStatus(CoreStatus::Running {
                    under_helper: true,
                    pid,
                    ..
                }) if saw_backoff => {
                    recovered_pid = pid;
                }
                _ => {}
            }
        }
        if saw_backoff && recovered_pid.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        saw_backoff,
        "supervise_helper_core should detect unexpected helper core exit and enter Backoff"
    );
    let new_helper_pid = recovered_pid.expect("helper core should automatically recover");
    assert_ne!(
        new_helper_pid, pid_under_helper,
        "recovered helper core should have a fresh PID"
    );

    cmd_tx
        .try_send(UiCommand::UninstallHelper)
        .expect("UninstallHelper");
    let uninst_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut back_to_user = false;
    let mut helper_not_installed = false;
    while tokio::time::Instant::now() < uninst_deadline {
        while let Ok(ev) = ev_rx.try_recv() {
            match ev {
                BackendEvent::HelperService(HelperServiceState::NotInstalled) => {
                    helper_not_installed = true;
                }
                BackendEvent::CoreStatus(CoreStatus::Running {
                    under_helper: false,
                    ..
                }) => {
                    back_to_user = true;
                }
                _ => {}
            }
        }
        if helper_not_installed && back_to_user {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        helper_not_installed,
        "expected HelperServiceState::NotInstalled"
    );
    assert!(
        back_to_user,
        "uninstalling helper must smoothly migrate core back to user-mode ManagedCore"
    );
    assert!(
        tokio::net::TcpStream::connect(("127.0.0.1", port.get()))
            .await
            .is_ok(),
        "mixed port must remain live after migrating back to user-mode core"
    );

    cmd_tx.try_send(UiCommand::Quit).expect("quit");
    tokio::time::timeout(Duration::from_secs(6), actor)
        .await
        .expect("shutdown timeout")
        .expect("actor panic");
    server_cancel.cancel();
    let _ = server_task.await;
    let _ = api_proxy_task.await;
    assert!(!dirs.pid_file.exists());
    assert!(!dirs.control_sock.exists());
}

#[tokio::test]
async fn live_backend_helper_version_mismatch_repair_and_isolation_guard() {
    use meowoo_helper_proto::{
        HelperRequest, HelperResponse, HelperStatus, PROTOCOL_VERSION, decode_request,
        encode_response,
    };
    use meowoo_model::HelperServiceState;
    use meowoo_platform::helper::{
        HelperEndpointPolicy, HelperInstallError, HelperInstallRequest, HelperServiceInstaller,
    };
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().join("iso-app"));
    let Ok(real_meow) = CoreStore::new(dirs.clone(), None).resolve_binary() else {
        eprintln!("skipping helper mismatch/isolation test: no meow binary installed");
        return;
    };

    // Part A: DisabledForIsolation refuses ToggleTun/InstallHelper/UninstallHelper without calling installer.
    struct CountingInstaller {
        install_calls: Arc<AtomicU32>,
        uninstall_calls: Arc<AtomicU32>,
    }
    impl HelperServiceInstaller for CountingInstaller {
        fn install(&self, _req: &HelperInstallRequest) -> Result<(), HelperInstallError> {
            self.install_calls.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }
        fn uninstall(&self, _log: Option<&std::path::Path>) -> Result<(), HelperInstallError> {
            self.uninstall_calls.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }
    }

    let install_calls = Arc::new(AtomicU32::new(0));
    let uninstall_calls = Arc::new(AtomicU32::new(0));
    let iso_port = pick_free_port();
    let (cmd_tx, cmd_rx) = async_mpsc::channel::<UiCommand>(32);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(128);
    let waker: SharedWaker = Arc::new(Mutex::new(None));
    let sysproxy = Arc::new(SystemProxyService::new(MockSystemProxy::new(
        OsProxySnapshot::default(),
        vec![],
    )));
    let iso_bridge = HelperBridge::new(
        HelperEndpointPolicy::DisabledForIsolation {
            reason: "MEOWOO_DEV=1 isolation test",
        },
        Arc::new(CountingInstaller {
            install_calls: Arc::clone(&install_calls),
            uninstall_calls: Arc::clone(&uninstall_calls),
        }),
        false,
    );
    let iso_actor = tokio::spawn(run_backend_with_deps(
        BackendDeps {
            dirs: dirs.clone(),
            settings: AppSettings {
                mixed_port: iso_port,
                ..AppSettings::default()
            },
            allow_auto_app_update: false,
            sysproxy,
            helper: iso_bridge,
            keychain: Arc::new(PlatformKeychain),
            intervals: BackendIntervals::PRODUCTION,
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        cmd_rx,
        ev_tx,
        waker,
    ));

    let wait_dl = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut iso_running = false;
    while tokio::time::Instant::now() < wait_dl {
        while let Ok(ev) = ev_rx.try_recv() {
            if matches!(
                ev,
                BackendEvent::CoreStatus(CoreStatus::Running {
                    under_helper: false,
                    ..
                })
            ) {
                iso_running = true;
            }
        }
        if iso_running {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        iso_running,
        "isolated instance should still run user-mode core"
    );

    cmd_tx.try_send(UiCommand::ToggleTun).expect("toggle tun");
    cmd_tx
        .try_send(UiCommand::InstallHelper)
        .expect("install helper");
    cmd_tx
        .try_send(UiCommand::UninstallHelper)
        .expect("uninstall helper");
    let toast_dl = tokio::time::Instant::now() + Duration::from_secs(4);
    let mut isolation_toasts = 0usize;
    while tokio::time::Instant::now() < toast_dl && isolation_toasts < 3 {
        while let Ok(ev) = ev_rx.try_recv() {
            if let BackendEvent::Toast(t) = ev
                && t.title.contains("隔离")
            {
                isolation_toasts += 1;
            }
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert_eq!(
        isolation_toasts, 3,
        "all three helper commands must be blocked in isolation"
    );
    assert_eq!(install_calls.load(Ordering::Acquire), 0);
    assert_eq!(uninstall_calls.load(Ordering::Acquire), 0);

    cmd_tx.try_send(UiCommand::Quit).expect("quit isolated");
    tokio::time::timeout(Duration::from_secs(6), iso_actor)
        .await
        .expect("iso shutdown timeout")
        .expect("iso panic");

    // Part B: Protocol version mismatch on startup -> user-mode core runs, InstallHelper repairs & hands off.
    let dirs2 = AppDirs::from_root(tmp.path().join("mismatch-app"));
    let helper_dirs = AppDirs::from_root(tmp.path().join("mismatch-helper"));
    helper_dirs.ensure_layout().expect("helper layout");
    let helper_secret = ensure_secret_file(&helper_dirs).expect("mismatch helper secret");
    let helper_sock = tmp.path().join("mismatch-helper.sock");
    let helper_api_sock = tmp.path().join("mismatch-helper-api.sock");
    let fake_helper_bin = tmp.path().join("meowoo-helper-bin");
    std::fs::write(&fake_helper_bin, b"stub").expect("write helper stub");

    struct MismatchState {
        proto_ver: AtomicU32,
        core: tokio::sync::Mutex<Option<ManagedCore>>,
        helper_dirs: AppDirs,
        api_sock: PathBuf,
        meow_bin: PathBuf,
        repaired: AtomicBool,
    }
    let st = Arc::new(MismatchState {
        proto_ver: AtomicU32::new(PROTOCOL_VERSION.saturating_sub(1)),
        core: tokio::sync::Mutex::new(None),
        helper_dirs: helper_dirs.clone(),
        api_sock: helper_api_sock.clone(),
        meow_bin: real_meow,
        repaired: AtomicBool::new(false),
    });
    let listener = tokio::net::UnixListener::bind(&helper_sock).expect("bind mismatch sock");
    let cancel = CancellationToken::new();
    let api_proxy2 = spawn_mock_helper_api_proxy(
        helper_api_sock,
        helper_dirs.control_sock.clone(),
        helper_secret,
        cancel.clone(),
    );
    let srv_cancel = cancel.clone();
    let srv_st = Arc::clone(&st);
    let srv = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = srv_cancel.cancelled() => break,
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { continue };
                    let st = Arc::clone(&srv_st);
                    tokio::spawn(async move {
                        let (r, mut w) = stream.into_split();
                        let mut reader = BufReader::new(r);
                        let mut line = String::new();
                        if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                            return;
                        }
                        let ver = st.proto_ver.load(Ordering::Acquire);
                        let resp = if ver != PROTOCOL_VERSION {
                            HelperResponse::VersionMismatch {
                                installed: ver,
                                expected: PROTOCOL_VERSION,
                            }
                        } else {
                            match decode_request(line.as_bytes()) {
                                Ok(HelperRequest::Ping | HelperRequest::Status) => {
                                    let guard = st.core.lock().await;
                                    HelperResponse::Ok {
                                        status: HelperStatus {
                                            protocol_version: PROTOCOL_VERSION,
                                            core_running: guard.is_some(),
                                            core_version: Some("0.30.0".into()),
                                            core_pid: guard.as_ref().and_then(ManagedCore::pid),
                                            tun_enabled: false,
                                            restart_count: 0,
                                            gave_up: false,
                                            control_socket_path: Some(
                                                st.api_sock.display().to_string(),
                                            ),
                                        },
                                    }
                                }
                                Ok(HelperRequest::ApplyCore { config_yaml, .. }) => {
                                    let mut guard = st.core.lock().await;
                                    if guard.is_none() {
                                        atomic_write_private(
                                            &st.helper_dirs.config_yaml,
                                            config_yaml.as_bytes(),
                                        )
                                        .unwrap();
                                        let child =
                                            ManagedCore::spawn(&st.meow_bin, &st.helper_dirs)
                                                .unwrap();
                                        let dl =
                                            std::time::Instant::now() + Duration::from_secs(5);
                                        while !st.helper_dirs.control_sock.exists()
                                            && std::time::Instant::now() < dl
                                        {
                                            tokio::time::sleep(Duration::from_millis(25)).await;
                                        }
                                        *guard = Some(child);
                                    }
                                    HelperResponse::Ok {
                                        status: HelperStatus {
                                            protocol_version: PROTOCOL_VERSION,
                                            core_running: true,
                                            core_version: Some("0.30.0".into()),
                                            core_pid: guard.as_ref().and_then(ManagedCore::pid),
                                            tun_enabled: false,
                                            restart_count: 0,
                                            gave_up: false,
                                            control_socket_path: Some(
                                                st.api_sock.display().to_string(),
                                            ),
                                        },
                                    }
                                }
                                Ok(HelperRequest::StopCore) => {
                                    if let Some(mut c) = st.core.lock().await.take() {
                                        c.stop_gracefully().await;
                                    }
                                    HelperResponse::Ok {
                                        status: HelperStatus {
                                            protocol_version: PROTOCOL_VERSION,
                                            core_running: false,
                                            core_version: Some("0.30.0".into()),
                                            core_pid: None,
                                            tun_enabled: false,
                                            restart_count: 0,
                                            gave_up: false,
                                            control_socket_path: Some(
                                                st.api_sock.display().to_string(),
                                            ),
                                        },
                                    }
                                }
                                _ => HelperResponse::Error {
                                    code: "bad_request".into(),
                                    message: "unsupported".into(),
                                },
                            }
                        };
                        let _ = w.write_all(&encode_response(&resp).unwrap()).await;
                        let _ = w.flush().await;
                    });
                }
            }
        }
        if let Some(mut c) = srv_st.core.lock().await.take() {
            c.stop_gracefully().await;
        }
    });

    struct RepairInstaller {
        state: Arc<MismatchState>,
    }
    impl HelperServiceInstaller for RepairInstaller {
        fn install(&self, _req: &HelperInstallRequest) -> Result<(), HelperInstallError> {
            self.state
                .proto_ver
                .store(PROTOCOL_VERSION, Ordering::Release);
            self.state.repaired.store(true, Ordering::Release);
            Ok(())
        }
        fn uninstall(&self, _log: Option<&std::path::Path>) -> Result<(), HelperInstallError> {
            Ok(())
        }
    }

    let port2 = pick_free_port();
    let (cmd_tx2, cmd_rx2) = async_mpsc::channel::<UiCommand>(32);
    let (ev_tx2, ev_rx2) = mpsc::sync_channel::<BackendEvent>(128);
    let waker2: SharedWaker = Arc::new(Mutex::new(None));
    let sysproxy2 = Arc::new(SystemProxyService::new(MockSystemProxy::new(
        OsProxySnapshot::default(),
        vec![],
    )));
    let mut repair_bridge = HelperBridge::new(
        HelperEndpointPolicy::IsolatedOverride(helper_sock),
        Arc::new(RepairInstaller {
            state: Arc::clone(&st),
        }),
        true,
    );
    repair_bridge.helper_binary_override = Some(fake_helper_bin);

    let actor2 = tokio::spawn(run_backend_with_deps(
        BackendDeps {
            dirs: dirs2.clone(),
            settings: AppSettings {
                mixed_port: port2,
                ..AppSettings::default()
            },
            allow_auto_app_update: false,
            sysproxy: sysproxy2,
            helper: repair_bridge,
            keychain: Arc::new(PlatformKeychain),
            intervals: BackendIntervals::PRODUCTION,
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        cmd_rx2,
        ev_tx2,
        waker2,
    ));

    let dl1 = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut saw_mismatch_service = false;
    let mut saw_mismatch_tun = false;
    let mut saw_user_core = false;
    while tokio::time::Instant::now() < dl1 {
        while let Ok(ev) = ev_rx2.try_recv() {
            match ev {
                BackendEvent::HelperService(HelperServiceState::VersionMismatch { .. }) => {
                    saw_mismatch_service = true;
                }
                BackendEvent::Tun(TunStatus::HelperVersionMismatch { .. }) => {
                    saw_mismatch_tun = true;
                }
                BackendEvent::CoreStatus(CoreStatus::Running {
                    under_helper: false,
                    ..
                }) => {
                    saw_user_core = true;
                }
                _ => {}
            }
        }
        if saw_mismatch_service && saw_mismatch_tun && saw_user_core {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        saw_mismatch_service,
        "expected HelperServiceState::VersionMismatch"
    );
    assert!(
        saw_mismatch_tun,
        "expected TunStatus::HelperVersionMismatch"
    );
    assert!(
        saw_user_core,
        "user-mode core should still start despite helper version mismatch"
    );

    cmd_tx2
        .try_send(UiCommand::InstallHelper)
        .expect("InstallHelper repair");
    let dl2 = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut saw_installed = false;
    let mut saw_under_helper = false;
    while tokio::time::Instant::now() < dl2 {
        while let Ok(ev) = ev_rx2.try_recv() {
            match ev {
                BackendEvent::HelperService(HelperServiceState::Installed) => {
                    saw_installed = true;
                }
                BackendEvent::CoreStatus(CoreStatus::Running {
                    under_helper: true, ..
                }) => {
                    saw_under_helper = true;
                }
                _ => {}
            }
        }
        if saw_installed && saw_under_helper {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(st.repaired.load(Ordering::Acquire));
    assert!(
        saw_installed,
        "expected HelperServiceState::Installed after repair"
    );
    assert!(
        saw_under_helper,
        "expected core supervision transferred under helper after repair"
    );

    cmd_tx2.try_send(UiCommand::Quit).expect("quit repaired");
    tokio::time::timeout(Duration::from_secs(6), actor2)
        .await
        .expect("repaired shutdown timeout")
        .expect("repaired panic");
    cancel.cancel();
    let _ = srv.await;
    let _ = api_proxy2.await;
}
