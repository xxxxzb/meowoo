use super::*;

#[tokio::test]
async fn startup_grace_accepts_a_short_lived_listener() {
    let port = pick_free_port();
    let holder = std::net::TcpListener::bind(("127.0.0.1", port.get())).unwrap();
    let (available, ()) = tokio::join!(
        wait_for_port(port, Duration::from_secs(2), Duration::from_millis(25)),
        async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            drop(holder);
        }
    );
    assert!(available);
}

#[cfg(unix)]
#[tokio::test]
async fn cold_start_waits_for_release_and_restores_the_saved_port() {
    check_cold_start_conflict(ConflictResolution::Release).await;
}

#[cfg(unix)]
#[tokio::test]
async fn cold_start_accepts_only_an_explicit_free_port() {
    check_cold_start_conflict(ConflictResolution::Change).await;
}

#[cfg(unix)]
#[tokio::test]
async fn cold_start_quit_preserves_foreign_proxy_on_the_saved_port() {
    check_cold_start_conflict(ConflictResolution::Quit).await;
}

#[cfg(unix)]
#[tokio::test]
async fn cold_start_stops_inherited_helper_on_another_port_during_conflict() {
    check_cold_start_conflict(ConflictResolution::QuitWithHelper).await;
}

#[cfg(unix)]
#[tokio::test]
async fn cold_start_recognizes_saved_port_after_helper_probe_timeout() {
    check_cold_start_conflict(ConflictResolution::LateHelper).await;
}

#[cfg(unix)]
enum ConflictResolution {
    Release,
    Change,
    Quit,
    QuitWithHelper,
    LateHelper,
}

#[cfg(unix)]
async fn check_cold_start_conflict(resolution: ConflictResolution) {
    let tmp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(tmp.path().join("app"));
    dirs.ensure_layout().unwrap();
    let saved = pick_free_port();
    let helper = RestartMockHelper::start(tmp.path()).await;
    let holder = if matches!(resolution, ConflictResolution::LateHelper) {
        helper
            .seed_running_core(saved, OutboundMode::Rule, true)
            .await;
        helper.state.lock().await.timeout_next_probe = true;
        None
    } else {
        Some(std::net::TcpListener::bind(("127.0.0.1", saved.get())).unwrap())
    };
    if matches!(resolution, ConflictResolution::QuitWithHelper) {
        helper
            .seed_running_core(pick_free_port(), OutboundMode::Global, true)
            .await;
    }
    let proxy = Arc::new(SystemProxyService::new(
        meowoo_platform::InMemorySystemProxy::new(),
    ));
    if matches!(
        resolution,
        ConflictResolution::Quit | ConflictResolution::QuitWithHelper
    ) {
        proxy.force_takeover(saved.get()).unwrap();
    }
    let before = proxy.inspect(saved.get()).unwrap();
    let settings = AppSettings {
        mixed_port: saved,
        last_session_sysproxy_enabled: Some(true),
        last_session_tun_enabled: Some(true),
        ..Default::default()
    };
    save_settings(&dirs, &settings).unwrap();
    let (cmd, rx) = async_mpsc::channel(32);
    let (tx, events) = mpsc::sync_channel(256);
    let actor = tokio::spawn(run_backend_with_deps(
        BackendDeps {
            dirs: dirs.clone(),
            settings,
            allow_auto_app_update: false,
            sysproxy: Arc::clone(&proxy),
            helper: helper.bridge(),
            keychain: Arc::new(meowoo_platform::InMemoryCredentialStore::default()),
            intervals: BackendIntervals::PRODUCTION,
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        rx,
        tx,
        Arc::new(Mutex::new(None)),
    ));

    let mut state = meowoo_model::AppState::default();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(7);
    loop {
        for event in drain_events(&events) {
            state.apply_event(event);
            assert!(state.active_port.is_none_or(|p| p == saved));
            assert!(!state.core_status.is_running() && !state.system_proxy.is_ours());
        }
        if state.update_restore == UpdateRestore::WaitingForPort {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "no conflict notice");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(state.active_port, Some(saved));
    assert!(state.listening_port().is_none());
    assert!(
        state
            .update_restore_message()
            .unwrap()
            .contains(&format!("端口 {saved} 已被占用"))
    );

    if matches!(resolution, ConflictResolution::Change) {
        let other = pick_free_port();
        helper
            .seed_running_core(other, OutboundMode::Global, false)
            .await;
        cmd.try_send(UiCommand::CheckCoreUpdate).unwrap();
        cmd.try_send(UiCommand::SetMixedPort(other)).unwrap();
        tokio::time::sleep(Duration::from_millis(1250)).await;
        let replies = drain_events(&events);
        assert!(replies.contains(&BackendEvent::ActivePort(saved)));
        for event in replies {
            assert_ne!(event, BackendEvent::CoreUpdateChecking(true));
            state.apply_event(event);
            assert_eq!(state.active_port, Some(saved));
            assert_eq!(state.update_restore, UpdateRestore::WaitingForPort);
        }
    }
    assert!(helper.applied_calls.lock().unwrap().is_empty());
    assert_eq!(proxy.inspect(saved.get()).unwrap(), before);
    let saved_port = || crate::load_settings_with_env(&dirs, false, None).mixed_port;
    assert_eq!(saved_port(), saved);

    let expected = match resolution {
        ConflictResolution::Release => {
            drop(holder);
            saved
        }
        ConflictResolution::Change => {
            let new_port = pick_free_port();
            cmd.try_send(UiCommand::SetMixedPort(new_port)).unwrap();
            new_port
        }
        ConflictResolution::LateHelper => saved,
        ConflictResolution::Quit | ConflictResolution::QuitWithHelper => {
            cmd.try_send(UiCommand::Quit).unwrap();
            actor.await.unwrap();
            assert_eq!(proxy.inspect(saved.get()).unwrap(), before);
            if matches!(resolution, ConflictResolution::Quit) {
                assert_eq!(helper.stop_calls.load(Ordering::Acquire), 0);
            }
            let status = helper.state.lock().await;
            assert!(!status.core_running && !status.tun_enabled && status.port_holder.is_none());
            drop(status);
            helper.shutdown().await;
            return;
        }
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    while state.update_restore.is_active() {
        assert!(tokio::time::Instant::now() < deadline, "did not recover");
        tokio::time::sleep(Duration::from_millis(25)).await;
        for event in drain_events(&events) {
            state.apply_event(event);
            assert!(state.active_port == Some(saved) || state.active_port == Some(expected));
            if state.update_restore == UpdateRestore::WaitingForPort {
                assert_eq!(state.active_port, Some(saved));
            }
        }
    }
    assert_eq!(state.listening_port(), Some(expected));
    assert!(state.core_status.is_running() && state.tun_status.is_active());
    let port = expected.get();
    assert_eq!(state.system_proxy, SystemProxyState::Ours { port });
    assert!(!is_loopback_port_free(port));
    let calls = helper.applied_calls.lock().unwrap().clone();
    assert_eq!(
        calls.is_empty(),
        matches!(resolution, ConflictResolution::LateHelper)
    );
    assert!(calls.iter().all(|(p, _, _)| *p == port));
    assert_eq!(saved_port(), expected);
    if matches!(resolution, ConflictResolution::Change) {
        assert!(!is_loopback_port_free(saved.get()));
    }
    cmd.try_send(UiCommand::Quit).unwrap();
    actor.await.unwrap();
    helper.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn cold_start_reaps_own_stale_meow_pid_before_waiting_for_port() {
    use std::os::unix::fs::PermissionsExt as _;

    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().join("app"));
    dirs.ensure_layout().expect("layout");
    let saved_port = pick_free_port();

    let fake_meow = tmp.path().join("meow");
    let current_exe = std::env::current_exe().expect("current test exe");
    std::fs::write(
        &fake_meow,
        format!(
            "#!/bin/sh\ntrap 'kill \"$child\" 2>/dev/null; exit 0' TERM INT\n\"{}\" --exact backend::tests::stale_port_holder_sentinel_child --ignored >/dev/null 2>&1 &\nchild=$!\nwait \"$child\"\n",
            current_exe.display()
        ),
    )
    .expect("write fake meow wrapper");
    std::fs::set_permissions(&fake_meow, std::fs::Permissions::from_mode(0o755))
        .expect("chmod fake meow");

    let mut stale_child = std::process::Command::new(&fake_meow)
        .arg("-d")
        .arg(&dirs.home_dir)
        .arg("-f")
        .arg(&dirs.config_yaml)
        .env("MEOWOO_TEST_HOLD_PORT", saved_port.get().to_string())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn stale meow");
    std::fs::write(&dirs.pid_file, stale_child.id().to_string()).expect("write stale meow.pid");

    let bind_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while is_loopback_port_free(saved_port.get()) && tokio::time::Instant::now() < bind_deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        !is_loopback_port_free(saved_port.get()),
        "stale own meow must hold saved_port before cold start"
    );

    let helper_srv = RestartMockHelper::start(tmp.path()).await;
    let os_proxy = Arc::new(SystemProxyService::new(
        meowoo_platform::InMemorySystemProxy::new(),
    ));
    let settings = AppSettings {
        mixed_port: saved_port,
        last_session_sysproxy_enabled: Some(true),
        last_session_tun_enabled: Some(true),
        last_session_outbound_mode: Some(OutboundMode::Global),
        ..AppSettings::default()
    };
    save_settings(&dirs, &settings).unwrap();

    let (cmd_tx, cmd_rx) = async_mpsc::channel::<UiCommand>(32);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
    let actor = tokio::spawn(run_backend_with_deps(
        BackendDeps {
            dirs: dirs.clone(),
            settings,
            allow_auto_app_update: false,
            sysproxy: Arc::clone(&os_proxy),
            helper: helper_srv.bridge(),
            keychain: Arc::new(meowoo_platform::InMemoryCredentialStore::default()),
            intervals: BackendIntervals::PRODUCTION,
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        cmd_rx,
        ev_tx,
        Arc::new(Mutex::new(None)),
    ));

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut active_port = None;
    let mut proxy_state = SystemProxyState::Off;
    let mut tun_state = TunStatus::Off;
    let mut ui_mode = None;
    let mut running = false;
    let mut toasts = Vec::new();
    while tokio::time::Instant::now() < deadline {
        while let Ok(ev) = ev_rx.try_recv() {
            match ev {
                BackendEvent::ActivePort(p) => active_port = Some(p),
                BackendEvent::SystemProxy(st) => proxy_state = st,
                BackendEvent::Tun(t) => tun_state = t,
                BackendEvent::Config(cfg) => ui_mode = Some(OutboundMode::parse_lenient(&cfg.mode)),
                BackendEvent::CoreStatus(CoreStatus::Running { .. }) => running = true,
                BackendEvent::Toast(t) => toasts.push(t),
                _ => {}
            }
        }
        if running
            && active_port == Some(saved_port)
            && matches!(proxy_state, SystemProxyState::Ours { port } if port == saved_port.get())
            && tun_state == TunStatus::Running
            && ui_mode == Some(OutboundMode::Global)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let _ = stale_child.wait();
    assert_eq!(
        active_port,
        Some(saved_port),
        "cold start must reap own stale meow.pid and reclaim saved_port"
    );
    assert!(
        !dirs.pid_file.exists(),
        "stale meow.pid must be removed after reaping"
    );
    assert!(
        !toasts.iter().any(|t| t.title.contains("已被占用")),
        "reaping own stale meow.pid must emit zero port-occupied warnings: {toasts:?}"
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

    let mut unrelated = std::process::Command::new("/bin/sleep")
        .arg("30")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn unrelated sleep");
    std::fs::write(&dirs.pid_file, unrelated.id().to_string()).expect("write unrelated pid");
    reap_stale_pid(&dirs).await;
    assert!(
        matches!(unrelated.try_wait(), Ok(None)),
        "reap_stale_pid must NEVER kill an unrelated process"
    );
    let _ = unrelated.kill();
    let _ = unrelated.wait();

    cmd_tx.try_send(UiCommand::Quit).expect("quit");
    tokio::time::timeout(Duration::from_secs(10), actor)
        .await
        .expect("actor shutdown timeout")
        .expect("actor panic");
    helper_srv.shutdown().await;
}
