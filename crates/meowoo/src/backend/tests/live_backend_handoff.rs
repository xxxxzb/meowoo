use super::*;

#[cfg(target_os = "macos")]
#[tokio::test]
async fn live_backend_update_adopts_real_core_and_quits_it_normally() {
    let tmp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(tmp.path().join("app"));
    dirs.ensure_layout().unwrap();
    let Ok(binary) = CoreStore::new(dirs.clone(), None).resolve_binary() else {
        eprintln!("skipping app update adoption: no meow binary installed");
        return;
    };
    let settings = AppSettings {
        mixed_port: pick_free_port(),
        last_session_outbound_mode: Some(OutboundMode::Global),
        last_session_sysproxy_enabled: Some(true),
        ..Default::default()
    };
    let port = settings.mixed_port.get();
    let yaml =
        meowoo_core_manager::build_runtime_config(&settings, OutboundMode::Global, false, None)
            .unwrap();
    atomic_write_private(&dirs.config_yaml, yaml.as_bytes()).unwrap();
    let client = make_core_client(&dirs, ensure_secret_file(&dirs).unwrap());
    let bundle = tmp.path().join("Old Meowoo.app");
    std::fs::create_dir(&bundle).unwrap();
    let old_binary = bundle.join("meow");
    std::fs::copy(binary, &old_binary).unwrap();
    let core = ManagedCore::spawn(&old_binary, &dirs).unwrap();
    let pid = core.pid().unwrap();
    health_check(&client, port, Duration::from_secs(5))
        .await
        .unwrap();
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let mut tunnel =
        open_proxy_tunnel(port, "127.0.0.1", listener.local_addr().unwrap().port()).await;
    let timeout = Duration::from_secs(3);
    tunnel.write_u8(1).await.unwrap();
    let (mut sink, _) = tokio::time::timeout(timeout, listener.accept())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        tokio::time::timeout(timeout, sink.read_u8())
            .await
            .unwrap()
            .unwrap(),
        1
    );
    let proxy = Arc::new(SystemProxyService::new(
        meowoo_platform::InMemorySystemProxy::new(),
    ));
    proxy.force_takeover(port).unwrap();
    let (cmd, rx) = async_mpsc::channel::<UiCommand>(32);
    let (tx, events) = mpsc::sync_channel(256);
    core.detach_for_update();
    std::fs::remove_dir_all(bundle).unwrap();
    let actor = tokio::spawn(run_backend_with_deps_and_hosts(
        BackendDeps {
            dirs: dirs.clone(),
            settings,
            allow_auto_app_update: false,
            sysproxy: Arc::clone(&proxy),
            helper: isolated_helper(),
            keychain: Arc::new(meowoo_platform::InMemoryCredentialStore::default()),
            intervals: BackendIntervals::PRODUCTION,
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        dirs.root.join("system-hosts.isolated"),
        true,
        None,
        rx,
        tx,
        Arc::new(Mutex::new(None)),
    ));
    let mut state = meowoo_model::AppState::default();
    state.update_restore = UpdateRestore::Restoring;
    let limit = tokio::time::Instant::now() + Duration::from_secs(8);
    while state.update_restore.is_active() && tokio::time::Instant::now() < limit {
        for ev in drain_events(&events) {
            state.apply_event(ev);
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    tunnel.write_u8(2).await.unwrap();
    assert_eq!(
        tokio::time::timeout(timeout, sink.read_u8())
            .await
            .unwrap()
            .unwrap(),
        2
    );
    drop(tunnel);
    drop(sink);
    let live = client.configs().await;
    cmd.try_send(UiCommand::Quit).unwrap();
    tokio::time::timeout(Duration::from_secs(8), actor)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state.core_status.running_pid(), Some(pid));
    assert_eq!(state.update_restore, UpdateRestore::Idle);
    assert_eq!(state.system_proxy, SystemProxyState::Ours { port });
    assert_eq!(state.mode, OutboundMode::Global);
    assert_eq!(live.unwrap().mixed_port, port);
    assert!(is_loopback_port_free(port));
    assert!(!dirs.pid_file.exists() && !dirs.control_sock.exists());
    assert_eq!(proxy.inspect(port).unwrap(), SystemProxyState::Off);
}

#[tokio::test]
async fn live_backend_update_quit_while_waiting_leaves_foreign_system_proxy_untouched() {
    let tmp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(tmp.path().join("app"));
    dirs.ensure_layout().unwrap();
    let holder = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = Port::try_new(holder.local_addr().unwrap().port()).unwrap();
    let settings = AppSettings {
        mixed_port: port,
        ..Default::default()
    };
    let proxy = Arc::new(SystemProxyService::new(
        meowoo_platform::InMemorySystemProxy::new(),
    ));
    let before = proxy.force_takeover(port.get()).unwrap();
    let (cmd, rx) = async_mpsc::channel::<UiCommand>(32);
    let (tx, events) = mpsc::sync_channel(256);
    let actor = tokio::spawn(run_backend_with_deps_and_hosts(
        BackendDeps {
            dirs: dirs.clone(),
            settings,
            allow_auto_app_update: false,
            sysproxy: Arc::clone(&proxy),
            helper: isolated_helper(),
            keychain: Arc::new(meowoo_platform::InMemoryCredentialStore::default()),
            intervals: BackendIntervals::PRODUCTION,
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        dirs.root.join("system-hosts.isolated"),
        true,
        None,
        rx,
        tx,
        Arc::new(Mutex::new(None)),
    ));
    let limit = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let events = drain_events(&events);
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, BackendEvent::SystemProxy(SystemProxyState::Ours { .. })))
        );
        if events.contains(&BackendEvent::UpdateRestore(UpdateRestore::WaitingForPort)) {
            break;
        }
        assert!(tokio::time::Instant::now() < limit);
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    cmd.try_send(UiCommand::Quit).unwrap();
    actor.await.unwrap();
    assert_eq!(proxy.inspect(port.get()).unwrap(), before);
    assert!(!dirs.settings_json.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn live_backend_update_waits_past_old_deadline_and_restores_only_on_saved_port() {
    let tmp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(tmp.path().join("app"));
    dirs.ensure_layout().unwrap();
    let holder = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = Port::try_new(holder.local_addr().unwrap().port()).unwrap();
    let settings = AppSettings {
        mixed_port: port,
        last_session_sysproxy_enabled: Some(true),
        last_session_tun_enabled: Some(true),
        ..Default::default()
    };
    save_settings(&dirs, &settings).unwrap();
    let server = RestartMockHelper::start(tmp.path()).await;
    let proxy = Arc::new(SystemProxyService::new(
        meowoo_platform::InMemorySystemProxy::new(),
    ));
    let (cmd, rx) = async_mpsc::channel::<UiCommand>(32);
    let (tx, events) = mpsc::sync_channel(256);
    let actor = tokio::spawn(run_backend_with_deps_and_hosts(
        BackendDeps {
            dirs: dirs.clone(),
            settings,
            allow_auto_app_update: false,
            sysproxy: Arc::clone(&proxy),
            helper: server.bridge(),
            keychain: Arc::new(meowoo_platform::InMemoryCredentialStore::default()),
            intervals: BackendIntervals::PRODUCTION,
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        dirs.root.join("system-hosts.isolated"),
        true,
        None,
        rx,
        tx,
        Arc::new(Mutex::new(None)),
    ));
    tokio::time::sleep(Duration::from_millis(3300)).await;
    let mut state = meowoo_model::AppState::default();
    for event in drain_events(&events) {
        state.apply_event(event);
    }
    assert_eq!(state.update_restore, UpdateRestore::WaitingForPort);
    assert_eq!(state.active_port, Some(port));
    assert!(state.toast.is_none());
    assert!(server.applied_calls.lock().unwrap().is_empty());
    assert_eq!(proxy.inspect(port.get()).unwrap(), SystemProxyState::Off);
    drop(holder);
    let limit = tokio::time::Instant::now() + Duration::from_secs(6);
    while state.update_restore.is_active() && tokio::time::Instant::now() < limit {
        for event in drain_events(&events) {
            state.apply_event(event);
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert_eq!(state.update_restore, UpdateRestore::Idle);
    assert_eq!(state.active_port, Some(port));
    assert!(state.core_status.is_running() && state.tun_status.is_active());
    assert_eq!(
        state.system_proxy,
        SystemProxyState::Ours { port: port.get() }
    );
    assert!(
        server
            .applied_calls
            .lock()
            .unwrap()
            .iter()
            .all(|(p, _, _)| *p == port.get())
    );
    assert_eq!(
        crate::load_settings_with_env(&dirs, false, None).mixed_port,
        port
    );
    cmd.try_send(UiCommand::Quit).unwrap();
    actor.await.unwrap();
    server.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn live_backend_apply_and_restart_keeps_helper_port_sysproxy_tun_and_mode() {
    check_app_update_helper_handoff(false).await;
}

#[cfg(unix)]
#[tokio::test]
async fn live_backend_update_reconnects_to_late_control_socket_without_reconfiguring_core() {
    check_app_update_helper_handoff(true).await;
}

#[cfg(unix)]
async fn check_app_update_helper_handoff(delay_control: bool) {
    use std::os::unix::fs::PermissionsExt as _;

    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().join("app"));
    dirs.ensure_layout().expect("layout");
    let saved_port = pick_free_port();
    let helper_srv = RestartMockHelper::start(tmp.path()).await;
    helper_srv
        .seed_running_core(saved_port, OutboundMode::Global, true)
        .await;

    let pid = std::process::id();
    helper_srv.state.lock().await.core_pid = Some(pid);
    let os_proxy = Arc::new(SystemProxyService::new(
        meowoo_platform::InMemorySystemProxy::new(),
    ));
    let enabled_state = os_proxy
        .force_takeover(saved_port.get())
        .expect("enable sysproxy");
    assert_eq!(
        enabled_state,
        SystemProxyState::Ours {
            port: saved_port.get()
        }
    );

    let apps_dir = tmp.path().join("apps");
    let target_app = apps_dir.join("Meowoo.app");
    let staged_app = tmp.path().join("staged/Meowoo.app");
    for (dir, ver) in [(&target_app, "0.8.0"), (&staged_app, "0.9.0")] {
        let macos = dir.join("Contents/MacOS");
        std::fs::create_dir_all(&macos).expect("create app dirs");
        std::fs::write(
            dir.join("Contents/Info.plist"),
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>meowoo</string>
<key>CFBundleIdentifier</key><string>app.meowoo</string>
<key>CFBundleShortVersionString</key><string>{ver}</string>
</dict></plist>"#
            ),
        )
        .expect("write plist");
        let bin = macos.join("meowoo");
        std::fs::write(&bin, "#!/bin/sh\nexit 0\n").expect("write app bin");
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }
    let handoff_marker = tmp.path().join("handoff-ran.txt");
    let fake_current_exe = tmp.path().join("fake-meowoo-helper-runner");
    std::fs::write(
        &fake_current_exe,
        format!(
            "#!/bin/sh\necho ok > '{}'\nexit 0\n",
            handoff_marker.display()
        ),
    )
    .expect("write fake exe");
    std::fs::set_permissions(&fake_current_exe, std::fs::Permissions::from_mode(0o755))
        .expect("chmod fake exe");
    let handoff = prepare_same_volume_handoff(
        &target_app,
        &staged_app,
        &fake_current_exe,
        "0.9.0",
        Some(dirs.root.join(ROLLBACK_NOTICE_FILENAME)),
        LaunchModeArg::DirectExec,
    )
    .expect("prepare same-volume handoff");

    let old_settings = AppSettings {
        mixed_port: saved_port,
        last_session_tun_enabled: None,
        last_session_sysproxy_enabled: None,
        last_session_outbound_mode: None,
        ..AppSettings::default()
    };
    save_settings(&dirs, &old_settings).unwrap();

    let (emit, ev_rx) = test_emitter();
    let (internal_tx, _internal_rx) = async_mpsc::channel(8);
    let mut old_helper = helper_srv.bridge();
    old_helper.service_state = HelperServiceState::Installed;
    old_helper.tun_desired = true;
    old_helper.tun_status = TunStatus::Running;
    old_helper.core_pid = Some(pid);
    let mut old_machine = CoreMachine::new();
    let original_start = unix_now() - 1200;
    let _ = step_supervision_running_since(
        &mut old_machine,
        "0.30.5".into(),
        Some(pid),
        true,
        original_start,
    );
    let mut old_rt = BackendRuntime {
        dirs: dirs.clone(),
        store: CoreStore::new(dirs.clone(), None),
        sysproxy_coord: SysproxyCoordinator::new(Arc::clone(&os_proxy), enabled_state),
        system_hosts_path: dirs.root.join("system-hosts.isolated"),
        system_hosts: SystemHostsSnapshot::default(),
        system_hosts_fingerprint: None,
        keychain: Arc::new(meowoo_platform::InMemoryCredentialStore::default()),
        settings: old_settings,
        active_port: saved_port,
        mode: OutboundMode::Global,
        machine: old_machine,
        managed_core: None,
        pending_core: Default::default(),
        helper: old_helper,
        client: Some(CoreClient::new(
            ControlEndpoint::Unix(helper_srv.api_sock.clone()),
            None,
        )),
        streams: StreamSupervisor::new(),
        accounting: TrafficAccountingRuntime::load(dirs.traffic_ledger_json.clone(), unix_now()),
        delay_test: None,
        backoff_deadline: None,
        internal_tx,
        app_updater: AppUpdateRuntime::new(&dirs, false, false, &emit),
        core_updates: CoreUpdateJobs::default(),
        subscriptions: SubscriptionJobs::default(),
        queries: QueryJobs::default(),
        shutdown: CancellationToken::new(),
        emit: Arc::clone(&emit),
    };

    assert!(
        !is_loopback_port_free(saved_port.get()),
        "old helper core must hold saved_port prior to ApplyAndRestart"
    );
    let mut broken = handoff.clone();
    broken.stage_dir = tmp.path().join("failed-stage");
    std::fs::create_dir(&broken.stage_dir).unwrap();
    broken.helper_bin = broken.stage_dir.join("missing-updater");
    assert!(!old_rt.execute_apply_and_restart_handoff(broken).await);
    assert!(!has_pending_app_handoff(&dirs));
    assert!(!drain_events(&ev_rx).contains(&BackendEvent::RequestAppQuitForUpdate));
    assert!(old_rt.machine.has_live_core());
    assert!(helper_srv.state.lock().await.tun_enabled);
    assert!(os_proxy.inspect(saved_port.get()).unwrap().is_ours());
    let quit_for_update = old_rt.execute_apply_and_restart_handoff(handoff).await;
    assert!(
        quit_for_update,
        "ApplyAndRestart handoff must complete and request app quit"
    );
    assert!(
        drain_events(&ev_rx)
            .iter()
            .any(|ev| matches!(ev, BackendEvent::RequestAppQuitForUpdate)),
        "ApplyAndRestart must emit RequestAppQuitForUpdate"
    );
    assert_eq!(helper_srv.stop_calls.load(Ordering::Acquire), 0);
    assert!(helper_srv.applied_calls.lock().unwrap().is_empty());
    assert!(helper_srv.state.lock().await.tun_enabled);
    assert!(has_pending_app_handoff(&dirs));
    assert!(!is_loopback_port_free(saved_port.get()));
    assert_eq!(
        os_proxy.inspect(saved_port.get()).unwrap(),
        SystemProxyState::Ours {
            port: saved_port.get()
        },
        "the OS proxy must keep routing through the live helper"
    );

    let pending =
        serde_json::from_slice(&std::fs::read(dirs.root.join("app-update-session.json")).unwrap())
            .unwrap();
    helper_srv.state.lock().await.core_pid = Some(pid + 1);
    assert!(!old_rt.confirm_update_owner_for_quit(Some(&pending)).await);
    helper_srv.state.lock().await.core_pid = Some(pid);
    assert!(old_rt.confirm_update_owner_for_quit(Some(&pending)).await);

    let persisted = crate::load_settings_with_env(&dirs, false, None);
    assert_eq!(persisted.last_session_sysproxy_enabled, Some(true));
    assert_eq!(persisted.last_session_tun_enabled, Some(true));
    assert_eq!(
        persisted.last_session_outbound_mode,
        Some(OutboundMode::Global)
    );
    assert_eq!(persisted.mixed_port, saved_port);

    let delayed_socket = tmp.path().join("delayed.sock");
    if delay_control {
        std::fs::rename(&helper_srv.api_sock, &delayed_socket).unwrap();
    }
    let (cmd_tx, cmd_rx) = async_mpsc::channel::<UiCommand>(32);
    let (ev_tx, ev_rx_new) = mpsc::sync_channel::<BackendEvent>(256);
    let new_actor = tokio::spawn(run_backend_with_deps_and_hosts(
        BackendDeps {
            dirs: dirs.clone(),
            settings: persisted,
            allow_auto_app_update: false,
            sysproxy: Arc::clone(&os_proxy),
            helper: helper_srv.bridge(),
            keychain: Arc::new(meowoo_platform::InMemoryCredentialStore::default()),
            intervals: BackendIntervals::PRODUCTION,
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        dirs.root.join("system-hosts.isolated"),
        true,
        None,
        cmd_rx,
        ev_tx,
        Arc::new(Mutex::new(None)),
    ));

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut active_port = None;
    let mut proxy_state = SystemProxyState::Off;
    let mut tun_state = TunStatus::Off;
    let mut ui_mode = None;
    let mut core_running = false;
    let mut waiting_seen = false;
    let mut settled = false;
    let mut toasts = Vec::new();
    while tokio::time::Instant::now() < deadline {
        while let Ok(ev) = ev_rx_new.try_recv() {
            match ev {
                BackendEvent::UpdateRestore(UpdateRestore::Idle) => settled = true,
                BackendEvent::UpdateRestore(UpdateRestore::Reconnecting) => {
                    assert!(delay_control);
                    waiting_seen = true;
                    std::fs::rename(&delayed_socket, &helper_srv.api_sock).unwrap();
                }
                BackendEvent::UpdateRestore(UpdateRestore::WaitingForPort) => {
                    panic!("a slow control socket is not a port conflict")
                }
                BackendEvent::CoreStatus(CoreStatus::Starting { .. })
                | BackendEvent::SystemProxy(SystemProxyState::Off)
                | BackendEvent::Tun(TunStatus::Off) => {
                    panic!("live handoff must not publish a stopped or starting session")
                }
                BackendEvent::ActivePort(p) => active_port = Some(p),
                BackendEvent::SystemProxy(st) => proxy_state = st,
                BackendEvent::Tun(t) => tun_state = t,
                BackendEvent::Config(cfg) => ui_mode = Some(OutboundMode::parse_lenient(&cfg.mode)),
                BackendEvent::CoreStatus(CoreStatus::Running {
                    pid: active_pid,
                    started_at_unix,
                    ..
                }) => {
                    assert_eq!(active_pid, Some(pid));
                    assert_eq!(started_at_unix, original_start);
                    core_running = true;
                }
                BackendEvent::Toast(t) => toasts.push(t),
                _ => {}
            }
        }
        if settled
            && core_running
            && active_port == Some(saved_port)
            && matches!(proxy_state, SystemProxyState::Ours { port } if port == saved_port.get())
            && tun_state == TunStatus::Running
            && ui_mode == Some(OutboundMode::Global)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    assert_eq!(waiting_seen, delay_control);
    assert!(settled && core_running);
    assert!(!has_pending_app_handoff(&dirs));
    assert!(helper_srv.applied_calls.lock().unwrap().is_empty());
    assert_eq!(active_port, Some(saved_port));
    assert!(
        !toasts.iter().any(|t| t.title.contains("已被占用")),
        "restarted instance must not emit port-occupied toast: {toasts:?}"
    );
    assert_eq!(
        proxy_state,
        SystemProxyState::Ours {
            port: saved_port.get()
        }
    );
    assert_eq!(tun_state, TunStatus::Running);
    assert_eq!(ui_mode, Some(OutboundMode::Global));
    assert_eq!(helper_srv.state.lock().await.mode, "global");
    assert_eq!(helper_srv.stop_calls.load(Ordering::Acquire), 0);
    assert_eq!(helper_srv.state.lock().await.core_pid, Some(pid));

    cmd_tx
        .try_send(UiCommand::SetMode(OutboundMode::Direct))
        .expect("set direct mode");
    let mode_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < mode_deadline {
        if crate::load_settings_with_env(&dirs, false, None).last_session_outbound_mode
            == Some(OutboundMode::Direct)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(
        crate::load_settings_with_env(&dirs, false, None).last_session_outbound_mode,
        Some(OutboundMode::Direct)
    );
    cmd_tx.try_send(UiCommand::Quit).expect("quit");
    tokio::time::timeout(Duration::from_secs(10), new_actor)
        .await
        .expect("new actor shutdown timeout")
        .expect("new actor panic");
    assert!(is_loopback_port_free(saved_port.get()));
    assert_eq!(
        os_proxy.inspect(saved_port.get()).unwrap(),
        SystemProxyState::Off
    );
    assert_eq!(helper_srv.stop_calls.load(Ordering::Acquire), 1);

    let (cmd_tx3, cmd_rx3) = async_mpsc::channel::<UiCommand>(32);
    let (ev_tx3, ev_rx3) = mpsc::sync_channel::<BackendEvent>(256);
    let third_actor = tokio::spawn(run_backend_with_deps(
        BackendDeps {
            dirs: dirs.clone(),
            settings: crate::load_settings_with_env(&dirs, false, None),
            allow_auto_app_update: false,
            sysproxy: Arc::clone(&os_proxy),
            helper: helper_srv.bridge(),
            keychain: Arc::new(meowoo_platform::InMemoryCredentialStore::default()),
            intervals: BackendIntervals::PRODUCTION,
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        cmd_rx3,
        ev_tx3,
        Arc::new(Mutex::new(None)),
    ));
    let d3 = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut mode3 = None;
    let mut running3 = false;
    while tokio::time::Instant::now() < d3 {
        while let Ok(ev) = ev_rx3.try_recv() {
            match ev {
                BackendEvent::Config(cfg) => mode3 = Some(OutboundMode::parse_lenient(&cfg.mode)),
                BackendEvent::CoreStatus(CoreStatus::Running { .. }) => running3 = true,
                _ => {}
            }
        }
        if running3 && mode3 == Some(OutboundMode::Direct) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(mode3, Some(OutboundMode::Direct));
    assert_eq!(helper_srv.state.lock().await.mode, "direct");
    cmd_tx3.try_send(UiCommand::Quit).expect("quit third");
    tokio::time::timeout(Duration::from_secs(10), third_actor)
        .await
        .expect("third actor shutdown timeout")
        .expect("third actor panic");

    helper_srv.shutdown().await;
}
