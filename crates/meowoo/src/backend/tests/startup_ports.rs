use super::*;

/// Strategy bake-off for "a stale core of ours still holds the saved port on cold start".
/// Compares three candidates against a REAL `meow` holding the port, and records measured
/// outcomes so the shipped choice is evidence-based rather than guessed.
#[cfg(unix)]
#[tokio::test]
async fn startup_port_strategy_bakeoff_foreign_vs_own_stale_core() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let stale_dirs = AppDirs::from_root(tmp.path().join("stale"));
    stale_dirs.ensure_layout().expect("stale layout");
    let Ok(meow) = CoreStore::new(stale_dirs.clone(), None).resolve_binary() else {
        eprintln!("skipping port strategy bakeoff: no meow binary installed");
        return;
    };

    let saved_port = pick_free_port();
    let yaml = meowoo_core_manager::build_runtime_config(
        &AppSettings {
            mixed_port: saved_port,
            ..AppSettings::default()
        },
        OutboundMode::Rule,
        false,
        None,
    )
    .expect("stale config");
    atomic_write_private(&stale_dirs.config_yaml, yaml.as_bytes()).expect("write config");
    ensure_secret_file(&stale_dirs).expect("stale secret");
    let mut stale = ManagedCore::spawn(&meow, &stale_dirs).expect("spawn stale core");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while is_loopback_port_free(saved_port.get()) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        !is_loopback_port_free(saved_port.get()),
        "stale core must hold the saved port for the bakeoff"
    );

    let mut report = String::new();

    // Strategy A: current 3s grace, then temporary port. The stale core never exits on its
    // own, so a longer wait cannot help; measure that it falls back and keeps expectations.
    let (emit_a, ev_a) = test_emitter();
    let t0 = tokio::time::Instant::now();
    let picked_a = pick_startup_port_with_grace(
        saved_port,
        Duration::from_secs(3),
        Duration::from_millis(150),
        &emit_a,
    )
    .await;
    let elapsed_a = t0.elapsed();
    let toasts_a = drain_events(&ev_a)
        .iter()
        .filter(|e| matches!(e, BackendEvent::Toast(_)))
        .count();
    report.push_str(&format!(
        "A grace_3s_then_temp: picked={} saved={} elapsed_ms={} toasts={}\n",
        picked_a.get(),
        saved_port.get(),
        elapsed_a.as_millis(),
        toasts_a
    ));

    // Strategy B: extended grace (8s). Same stale holder, so it must still fall back but
    // pays a longer startup delay. This is the cost side of "just wait longer".
    let (emit_b, _ev_b) = test_emitter();
    let t0 = tokio::time::Instant::now();
    let picked_b = pick_startup_port_with_grace(
        saved_port,
        Duration::from_secs(8),
        Duration::from_millis(150),
        &emit_b,
    )
    .await;
    let elapsed_b = t0.elapsed();
    report.push_str(&format!(
        "B grace_8s_then_temp: picked={} saved={} elapsed_ms={}\n",
        picked_b.get(),
        saved_port.get(),
        elapsed_b.as_millis()
    ));

    // Strategy C: identify and reap OUR OWN stale core (recorded pid + our home_dir in its
    // command line), then take the saved port back. This is what `reap_stale_pid` does.
    let t0 = tokio::time::Instant::now();
    reap_stale_pid(&stale_dirs).await;
    let mut reclaimed = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    while tokio::time::Instant::now() < deadline {
        if is_loopback_port_free(saved_port.get()) {
            reclaimed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let elapsed_c = t0.elapsed();
    report.push_str(&format!(
        "C reap_own_stale_then_saved: reclaimed={reclaimed} elapsed_ms={}\n",
        elapsed_c.as_millis()
    ));

    // A genuinely foreign holder (not our pid file, not our home_dir) must NOT be reaped.
    let foreign = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind foreign");
    let foreign_port = Port::try_new(foreign.local_addr().unwrap().port()).unwrap();
    let foreign_dirs = AppDirs::from_root(tmp.path().join("foreign"));
    foreign_dirs.ensure_layout().expect("foreign layout");
    // Point our pid file at the foreign holder's pid is impossible here; instead assert the
    // documented guard: with no pid file at all, reaping is a no-op and the port stays held.
    reap_stale_pid(&foreign_dirs).await;
    assert!(
        !is_loopback_port_free(foreign_port.get()),
        "a foreign holder must never be killed by our stale-pid reaper"
    );
    report.push_str("foreign_holder_preserved=true\n");
    drop(foreign);

    eprintln!("PORT STRATEGY BAKEOFF\n{report}");
    std::fs::write(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/port-strategy-bakeoff.txt"),
        &report,
    )
    .expect("write bakeoff report");

    // Measured recommendation: reaping our own stale core recovers the saved port, while
    // merely waiting longer only delays the same temporary-port fallback.
    assert!(
        reclaimed,
        "reaping our own stale core must reclaim the saved port"
    );
    assert_ne!(
        picked_a, saved_port,
        "3s grace must fall back while port is held"
    );
    assert_ne!(
        picked_b, saved_port,
        "8s grace must also fall back while port is held"
    );
    assert!(
        elapsed_b > elapsed_a,
        "extended grace must cost more startup time for the same outcome"
    );

    stale.stop_gracefully().await;
}

/// Operator decision (2026-12-10): when a genuinely foreign process holds the saved port,
/// keep the current behaviour — notify, use a temporary port for THIS session, follow the
/// system proxy onto that temporary port so connectivity survives, and never rewrite the
/// saved port in settings.json so the next launch retries the user's chosen port.
#[tokio::test]
async fn foreign_port_holder_keeps_saved_port_on_disk_and_follows_sysproxy_to_temp_port() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().to_path_buf());
    dirs.ensure_layout().expect("layout");

    // A foreign holder: an ordinary listener that is NOT our core and NOT in our pid file.
    let foreign = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind foreign holder");
    let saved_port = Port::try_new(foreign.local_addr().unwrap().port()).unwrap();
    let settings = AppSettings {
        mixed_port: saved_port,
        last_session_sysproxy_enabled: Some(true),
        ..AppSettings::default()
    };
    save_settings(&dirs, &settings).unwrap();

    let (emit, ev_rx) = test_emitter();
    let active_port = pick_startup_port_with_grace(
        saved_port,
        Duration::from_millis(150),
        Duration::from_millis(30),
        &emit,
    )
    .await;
    assert_ne!(
        active_port, saved_port,
        "a foreign holder must push this session onto a temporary port"
    );

    // The saved port on disk is untouched, so the next launch retries the user's choice.
    let reloaded: AppSettings = serde_json::from_str(
        &std::fs::read_to_string(&dirs.settings_json).expect("read settings.json"),
    )
    .expect("parse settings.json");
    assert_eq!(
        reloaded.mixed_port, saved_port,
        "temporary fallback must never rewrite the saved port"
    );

    // The system proxy follows the ACTIVE (temporary) port, not the saved one, so traffic
    // keeps flowing instead of pointing at a port nobody listens on.
    let svc = Arc::new(SystemProxyService::new(MockSystemProxy::new(
        OsProxySnapshot::default(),
        vec![],
    )));
    let mut coord = SysproxyCoordinator::new(Arc::clone(&svc), SystemProxyState::Off);
    coord.enqueue(SysproxyIntent::Enable {
        port: active_port.get(),
        force: false,
        origin: SysproxyIntentOrigin::User,
        bypass: meowoo_model::default_system_proxy_bypass(),
    });
    drive_coord_until_idle(&mut coord, &emit).await;
    assert_eq!(
        inspect_sysproxy(&svc, active_port.get()).await.unwrap(),
        SystemProxyState::Ours {
            port: active_port.get()
        },
        "system proxy must point at the temporary port actually in use"
    );

    let events = drain_events(&ev_rx);
    assert!(
        events.iter().any(|ev| matches!(
            ev,
            BackendEvent::Toast(t)
                if t.level == ToastLevel::Info
                    && t.title.contains(&saved_port.get().to_string())
        )),
        "the user must be told the saved port was occupied"
    );
    drop(foreign);
}

#[tokio::test]
async fn startup_port_grace_waits_for_releasing_port_and_falls_back_after_deadline() {
    // 1. Preferred port is temporarily held (e.g. exiting core after app update) and released
    // within the grace window -> must return preferred without falling back or toasting.
    let (emit, ev_rx) = test_emitter();
    let holder = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind temp port");
    let releasing_port = Port::try_new(holder.local_addr().unwrap().port()).unwrap();
    let releaser = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(250)).await;
        drop(holder);
    });

    let picked = pick_startup_port_with_grace(
        releasing_port,
        Duration::from_secs(2),
        Duration::from_millis(50),
        &emit,
    )
    .await;
    releaser.await.expect("releaser task");
    assert_eq!(
        picked, releasing_port,
        "must wait for releasing preferred port instead of falling back"
    );
    let events = drain_events(&ev_rx);
    assert!(
        !events.iter().any(|ev| matches!(ev, BackendEvent::Toast(_))),
        "must not emit fallback toast when preferred port becomes free during grace window"
    );

    // 2. Preferred port remains occupied past the grace window -> must fall back to a free
    // candidate port and emit the info toast.
    let (emit2, ev_rx2) = test_emitter();
    let permanent_holder =
        std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind occupied port");
    let occupied_port = Port::try_new(permanent_holder.local_addr().unwrap().port()).unwrap();

    let fallback = pick_startup_port_with_grace(
        occupied_port,
        Duration::from_millis(120),
        Duration::from_millis(30),
        &emit2,
    )
    .await;
    drop(permanent_holder);

    assert_ne!(
        fallback, occupied_port,
        "must fall back when preferred port stays occupied past grace window"
    );
    assert!(
        [17890, 17893, 17894, 17895, 17896].contains(&fallback.get()),
        "fallback port {fallback} must come from candidate list"
    );
    let events2 = drain_events(&ev_rx2);
    assert!(
        events2.iter().any(|ev| matches!(
            ev,
            BackendEvent::Toast(t)
                if t.level == ToastLevel::Info
                    && t.title.contains(&occupied_port.get().to_string())
        )),
        "must emit info toast explaining fallback port"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn cold_start_reaps_own_stale_meow_pid_before_port_pick_without_fallback_or_warning() {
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

    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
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

    cmd_tx.send(UiCommand::Quit).expect("quit");
    tokio::time::timeout(Duration::from_secs(10), actor)
        .await
        .expect("actor shutdown timeout")
        .expect("actor panic");
    helper_srv.shutdown().await;
}
