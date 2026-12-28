use super::*;

#[tokio::test]
async fn backend_sysproxy_matrix_covers_off_stale_active_pac_takeover_and_safe_teardown() {
    // 1. Off -> Ours -> Off
    let (emit, ev_rx) = test_emitter();
    let svc = Arc::new(SystemProxyService::new(MockSystemProxy::new(
        OsProxySnapshot::default(),
        vec![],
    )));
    let mut coord = SysproxyCoordinator::new(Arc::clone(&svc), SystemProxyState::Off);
    coord.request_toggle(17890);
    drive_coord_until_idle(&mut coord, &emit).await;
    let events = drain_events(&ev_rx);
    assert!(matches!(
        events.as_slice(),
        [BackendEvent::SystemProxy(SystemProxyState::Ours {
            port: 17890
        })]
    ));
    coord.request_toggle(17890);
    drive_coord_until_idle(&mut coord, &emit).await;
    let events = drain_events(&ev_rx);
    assert!(matches!(
        events.as_slice(),
        [BackendEvent::SystemProxy(SystemProxyState::Off)]
    ));

    // 2. Stale dead loopback leftover (127.0.0.1:7890) -> auto-replaced by 17890 with Chinese toast
    let stale_snap = OsProxySnapshot {
        http: ProxyEndpoint {
            enabled: true,
            host: "127.0.0.1".into(),
            port: 7890,
        },
        ..OsProxySnapshot::default()
    };
    let mock = MockSystemProxy::new(stale_snap, vec![]);
    let svc = Arc::new(SystemProxyService::new(mock));
    let mut coord = SysproxyCoordinator::new(
        Arc::clone(&svc),
        SystemProxyState::OtherApp {
            endpoint: "127.0.0.1:7890".into(),
        },
    );
    coord.request_toggle(17890);
    drive_coord_until_idle(&mut coord, &emit).await;
    let events = drain_events(&ev_rx);
    assert!(matches!(
        events.first(),
        Some(BackendEvent::SystemProxy(SystemProxyState::Ours {
            port: 17890
        }))
    ));
    let Some(BackendEvent::Toast(toast)) = events.get(1) else {
        panic!("expected Chinese takeover toast after replacing stale leftover");
    };
    assert_eq!(toast.level, ToastLevel::Success);
    let summary = toast.summary.as_deref().unwrap_or("");
    assert!(summary.contains("127.0.0.1:7890"));
    assert!(summary.contains("17890"));
    assert!(!summary.contains("system proxy is already controlled"));
    assert!(toast.detail.is_none());

    // 3. Active local listener (127.0.0.1:7890) -> prompt required, then force takeover -> clean Off
    let active_snap = OsProxySnapshot {
        http: ProxyEndpoint {
            enabled: true,
            host: "127.0.0.1".into(),
            port: 7890,
        },
        ..OsProxySnapshot::default()
    };
    let svc = Arc::new(SystemProxyService::new(MockSystemProxy::new(
        active_snap,
        vec![("127.0.0.1", 7890)],
    )));
    let mut coord = SysproxyCoordinator::new(
        Arc::clone(&svc),
        SystemProxyState::OtherApp {
            endpoint: "127.0.0.1:7890".into(),
        },
    );
    coord.request_toggle(17890);
    drive_coord_until_idle(&mut coord, &emit).await;
    let events = drain_events(&ev_rx);
    assert!(events.iter().any(|e| matches!(
        e,
        BackendEvent::SystemProxy(SystemProxyState::OtherApp { endpoint })
            if endpoint == "127.0.0.1:7890"
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        BackendEvent::SystemProxyTakeoverRequired(p)
            if p.endpoint == "127.0.0.1:7890"
                && p.our_port == 17890
                && p.kind == SystemProxyConflictKind::ActiveLocalProxy
    )));
    assert_eq!(
        inspect_sysproxy(&svc, 17890).await.unwrap(),
        SystemProxyState::OtherApp {
            endpoint: "127.0.0.1:7890".into()
        }
    );
    // follow_port and disable_if_ours must leave active other-app proxy untouched.
    assert_eq!(
        follow_sysproxy_port(&svc, 17890, 17891).await.unwrap(),
        SystemProxyState::OtherApp {
            endpoint: "127.0.0.1:7890".into()
        }
    );
    assert_eq!(
        disable_sysproxy_if_ours(&svc, 17890).await.unwrap(),
        SystemProxyState::OtherApp {
            endpoint: "127.0.0.1:7890".into()
        }
    );

    coord.request_force_takeover(17890);
    drive_coord_until_idle(&mut coord, &emit).await;
    let events = drain_events(&ev_rx);
    assert!(events.iter().any(|e| matches!(
        e,
        BackendEvent::SystemProxy(SystemProxyState::Ours { port: 17890 })
    )));
    assert_eq!(
        inspect_sysproxy(&svc, 17890).await.unwrap(),
        SystemProxyState::Ours { port: 17890 }
    );
    assert_eq!(
        follow_sysproxy_port(&svc, 17890, 17891).await.unwrap(),
        SystemProxyState::Ours { port: 17891 }
    );
    assert_eq!(
        disable_sysproxy_if_ours(&svc, 17891).await.unwrap(),
        SystemProxyState::Off
    );

    // 4. PAC Auto-Config -> prompt required -> force takeover disables auto_config
    let pac_snap = OsProxySnapshot {
        http: ProxyEndpoint {
            enabled: true,
            host: "127.0.0.1".into(),
            port: 17890,
        },
        auto_config: true,
        ..OsProxySnapshot::default()
    };
    let svc = Arc::new(SystemProxyService::new(MockSystemProxy::new(
        pac_snap,
        vec![],
    )));
    let mut coord = SysproxyCoordinator::new(
        Arc::clone(&svc),
        SystemProxyState::OtherApp {
            endpoint: PAC_AUTO_CONFIG_ENDPOINT.into(),
        },
    );
    coord.request_toggle(17890);
    drive_coord_until_idle(&mut coord, &emit).await;
    let events = drain_events(&ev_rx);
    assert!(events.iter().any(|e| matches!(
        e,
        BackendEvent::SystemProxyTakeoverRequired(p)
            if p.endpoint == PAC_AUTO_CONFIG_ENDPOINT
                && p.our_port == 17890
                && p.kind == SystemProxyConflictKind::PacAutoConfig
    )));
    coord.request_force_takeover(17890);
    drive_coord_until_idle(&mut coord, &emit).await;
    let _ = drain_events(&ev_rx);
    assert_eq!(
        inspect_sysproxy(&svc, 17890).await.unwrap(),
        SystemProxyState::Ours { port: 17890 }
    );

    // 5. OS error rolls back real state and never exposes raw English SystemProxyError text
    let failing_svc = Arc::new(SystemProxyService::new(MockSystemProxy::failing(
        "networksetup: permission denied",
    )));
    let mut coord = SysproxyCoordinator::new(failing_svc, SystemProxyState::Off);
    coord.request_toggle(17890);
    drive_coord_until_idle(&mut coord, &emit).await;
    coord.request_force_takeover(17890);
    drive_coord_until_idle(&mut coord, &emit).await;
    let events = drain_events(&ev_rx);
    let rollback_count = events
        .iter()
        .filter(|e| matches!(e, BackendEvent::SystemProxy(SystemProxyState::Off)))
        .count();
    assert_eq!(rollback_count, 2, "each failure must roll back UI state");
    let toasts: Vec<_> = events
        .into_iter()
        .filter_map(|e| match e {
            BackendEvent::Toast(t) => Some(t),
            _ => None,
        })
        .collect();
    assert_eq!(toasts.len(), 2);
    for toast in toasts {
        assert_eq!(toast.level, ToastLevel::Error);
        let summary = toast.summary.as_deref().unwrap_or("");
        assert!(summary.contains("无法读写 macOS 系统代理设置"));
        assert!(!summary.contains("permission denied"));
        assert!(!summary.contains("OS command failed"));
        assert!(!summary.contains("networksetup"));
        assert!(toast.detail.is_some());
    }
}

#[tokio::test]
async fn sysproxy_coordinator_rapid_toggles_coalesce_without_reordering_or_concurrent_writes() {
    let (emit, ev_rx) = test_emitter();
    let mock = MockSystemProxy::new(OsProxySnapshot::default(), vec![])
        .with_write_delay(Duration::from_millis(60));
    let max_conc = Arc::clone(&mock.max_concurrent_writes);
    let write_calls = Arc::clone(&mock.write_calls);
    let svc = Arc::new(SystemProxyService::new(mock));
    let mut coord = SysproxyCoordinator::new(Arc::clone(&svc), SystemProxyState::Off);

    // 4 rapid clicks while in-flight (Off -> On -> Off -> On -> Off):
    // intermediate intents coalesce so only the initial Enable and final Disable execute,
    // never concurrently, and UI only observes the final authoritative Off state.
    coord.request_toggle(17890);
    coord.request_toggle(17890);
    coord.request_toggle(17890);
    coord.request_toggle(17890);
    drive_coord_until_idle(&mut coord, &emit).await;

    assert_eq!(
        max_conc.load(Ordering::SeqCst),
        1,
        "system proxy writes must never overlap concurrently"
    );
    assert!(
        write_calls.load(Ordering::SeqCst) <= 2,
        "4 rapid toggles should coalesce to at most 2 OS writes, got {}",
        write_calls.load(Ordering::SeqCst)
    );
    assert_eq!(
        inspect_sysproxy(&svc, 17890).await.unwrap(),
        SystemProxyState::Off
    );
    let events = drain_events(&ev_rx);
    assert!(
        matches!(
            events.as_slice(),
            [BackendEvent::SystemProxy(SystemProxyState::Off)]
        ),
        "stale intermediate Ours event must not leak to UI: {events:?}"
    );

    // 3 rapid clicks (Off -> On -> Off -> On): latest intent is On.
    coord.request_toggle(17890);
    coord.request_toggle(17890);
    coord.request_toggle(17890);
    drive_coord_until_idle(&mut coord, &emit).await;
    assert_eq!(
        max_conc.load(Ordering::SeqCst),
        1,
        "system proxy writes must remain single-flight"
    );
    assert_eq!(
        inspect_sysproxy(&svc, 17890).await.unwrap(),
        SystemProxyState::Ours { port: 17890 }
    );
    let events = drain_events(&ev_rx);
    assert!(
        matches!(
            events.as_slice(),
            [BackendEvent::SystemProxy(SystemProxyState::Ours {
                port: 17890
            })]
        ),
        "3 rapid toggles must converge cleanly to Ours: {events:?}"
    );
}

#[tokio::test]
async fn sysproxy_coordinator_rolls_back_real_state_on_write_failure() {
    let (emit, ev_rx) = test_emitter();

    // Failing `clear` while proxy is actually Ours must roll UI back to Ours + error toast.
    let ep = ProxyEndpoint {
        enabled: true,
        host: "127.0.0.1".into(),
        port: 17890,
    };
    let ours_snap = OsProxySnapshot {
        http: ep.clone(),
        https: ep.clone(),
        socks: ep,
        auto_config: false,
    };
    let svc = Arc::new(SystemProxyService::new(MockSystemProxy::failing_writes(
        ours_snap,
        "networksetup failed",
    )));
    let mut coord = SysproxyCoordinator::new(svc, SystemProxyState::Ours { port: 17890 });
    coord.request_toggle(17890);
    drive_coord_until_idle(&mut coord, &emit).await;
    let events = drain_events(&ev_rx);
    assert!(matches!(
        events.first(),
        Some(BackendEvent::SystemProxy(SystemProxyState::Ours {
            port: 17890
        }))
    ));
    assert!(matches!(
        events.get(1),
        Some(BackendEvent::Toast(t))
            if t.level == ToastLevel::Error && t.title == "切换系统代理失败"
    ));

    // Failing `force_takeover` while proxy belongs to OtherApp must roll UI back to OtherApp.
    let other_snap = OsProxySnapshot {
        http: ProxyEndpoint {
            enabled: true,
            host: "127.0.0.1".into(),
            port: 7897,
        },
        ..OsProxySnapshot::default()
    };
    let svc = Arc::new(SystemProxyService::new(MockSystemProxy::failing_writes(
        other_snap,
        "permission denied",
    )));
    let mut coord = SysproxyCoordinator::new(
        svc,
        SystemProxyState::OtherApp {
            endpoint: "127.0.0.1:7897".into(),
        },
    );
    coord.request_force_takeover(17890);
    drive_coord_until_idle(&mut coord, &emit).await;
    let events = drain_events(&ev_rx);
    assert!(matches!(
        events.first(),
        Some(BackendEvent::SystemProxy(SystemProxyState::OtherApp { endpoint }))
            if endpoint == "127.0.0.1:7897"
    ));
    assert!(matches!(
        events.get(1),
        Some(BackendEvent::Toast(t))
            if t.level == ToastLevel::Error && t.title == "接管系统代理失败"
    ));
}

#[tokio::test]
async fn backend_sysproxy_toggle_does_not_block_other_ui_commands() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().to_path_buf());
    dirs.ensure_layout().expect("layout");
    let settings = AppSettings {
        mixed_port: pick_free_port(),
        ..AppSettings::default()
    };
    let expected_port = settings.mixed_port.get();

    let mock = MockSystemProxy::new(OsProxySnapshot::default(), vec![])
        .with_write_delay(Duration::from_millis(280));
    let svc = Arc::new(SystemProxyService::new(mock));

    let (cmd_tx, cmd_rx) = async_mpsc::channel::<UiCommand>(32);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
    let waker: SharedWaker = Arc::new(Mutex::new(None));

    let helper = HelperBridge::new(
        HelperEndpointPolicy::DisabledForIsolation {
            reason: "sysproxy unit test",
        },
        Arc::new(MacHelperInstaller),
        false,
    );
    let actor = tokio::spawn(run_backend_with_deps(
        BackendDeps {
            dirs,
            settings,
            allow_auto_app_update: false,
            sysproxy: Arc::clone(&svc),
            helper,
            keychain: Arc::new(PlatformKeychain),
            intervals: BackendIntervals::PRODUCTION,
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        cmd_rx,
        ev_tx,
        waker,
    ));

    // The initial proxy snapshot precedes core startup. A toggle then would be deferred.
    let ready_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut saw_initial_sysproxy = false;
    let mut running = false;
    while tokio::time::Instant::now() < ready_deadline {
        while let Ok(ev) = ev_rx.try_recv() {
            match ev {
                BackendEvent::SystemProxy(SystemProxyState::Off) => saw_initial_sysproxy = true,
                BackendEvent::CoreStatus(status) => running = status.is_running(),
                _ => {}
            }
        }
        if saw_initial_sysproxy && running {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        saw_initial_sysproxy,
        "backend did not emit initial SystemProxy"
    );
    assert!(running, "core must be ready before timing the proxy write");

    let started = tokio::time::Instant::now();
    cmd_tx
        .try_send(UiCommand::ToggleSystemProxy)
        .expect("send toggle sysproxy");
    cmd_tx
        .try_send(UiCommand::ToggleTun)
        .expect("send toggle tun");

    let mut tun_elapsed = None;
    let mut sysproxy_ours_elapsed = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        while let Ok(ev) = ev_rx.try_recv() {
            match ev {
                BackendEvent::Tun(TunStatus::Off) if tun_elapsed.is_none() => {
                    tun_elapsed = Some(started.elapsed());
                }
                BackendEvent::SystemProxy(SystemProxyState::Ours { port })
                    if port == expected_port && sysproxy_ours_elapsed.is_none() =>
                {
                    sysproxy_ours_elapsed = Some(started.elapsed());
                }
                _ => {}
            }
        }
        if tun_elapsed.is_some() && sysproxy_ours_elapsed.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    let tun_ms = tun_elapsed.expect("ToggleTun never replied");
    let sysproxy_ms = sysproxy_ours_elapsed.expect("ToggleSystemProxy never completed");
    assert!(
        tun_ms < sysproxy_ms && (tun_ms * 2 < sysproxy_ms || tun_ms < Duration::from_millis(250)),
        "ToggleTun ({tun_ms:?}) was blocked by slow ToggleSystemProxy ({sysproxy_ms:?})"
    );

    // Quit must drain barrier and restore system proxy cleanly to Off.
    cmd_tx.try_send(UiCommand::Quit).expect("send quit");
    tokio::time::timeout(Duration::from_secs(5), actor)
        .await
        .expect("backend shutdown timed out")
        .expect("backend task panicked");
    assert_eq!(
        inspect_sysproxy(&svc, expected_port).await.unwrap(),
        SystemProxyState::Off
    );
}

#[tokio::test]
async fn sysproxy_coordinator_periodic_inspect_drops_stale_result_on_generation_change_or_queued_cmd()
 {
    let (emit, ev_rx) = test_emitter();
    let svc = Arc::new(SystemProxyService::new(MockSystemProxy::new(
        OsProxySnapshot::default(),
        vec![],
    )));
    let mut coord = SysproxyCoordinator::new(Arc::clone(&svc), SystemProxyState::Off);

    // 1. Periodic inspect starts at gen=0, but a UI command is already queued when it finishes -> must drop.
    coord.request_periodic_inspect(17890);
    let (started_gen, observed) =
        tokio::time::timeout(Duration::from_secs(2), coord.inspections.join_next())
            .await
            .expect("inspect timed out")
            .expect("inspection missing")
            .expect("inspection task failed");
    coord.on_periodic_inspect_done(
        started_gen,
        observed,
        true,
        InspectEmitPolicy::Always,
        &emit,
    );
    assert!(
        drain_events(&ev_rx).is_empty(),
        "periodic inspect must not emit stale SystemProxy while UI commands are queued"
    );

    // 2. Periodic inspect starts at gen=0, user clicks ToggleSystemProxy (gen=1) before inspect completes -> must drop.
    coord.request_periodic_inspect(17890);
    let (started_gen, observed) =
        tokio::time::timeout(Duration::from_secs(2), coord.inspections.join_next())
            .await
            .expect("inspect timed out")
            .expect("inspection missing")
            .expect("inspection task failed");
    coord.request_toggle(17890);
    coord.on_periodic_inspect_done(
        started_gen,
        observed,
        false,
        InspectEmitPolicy::Always,
        &emit,
    );
    assert!(
        drain_events(&ev_rx).is_empty(),
        "stale periodic inspect must not overwrite an in-flight user toggle"
    );
    drive_coord_until_idle(&mut coord, &emit).await;
    assert!(matches!(
        drain_events(&ev_rx).as_slice(),
        [BackendEvent::SystemProxy(SystemProxyState::Ours {
            port: 17890
        })]
    ));

    // 3. When idle, generation matches, and no UI commands are queued -> periodic inspect emits cleanly.
    coord.request_periodic_inspect(17890);
    let (started_gen, observed) =
        tokio::time::timeout(Duration::from_secs(2), coord.inspections.join_next())
            .await
            .expect("inspect timed out")
            .expect("inspection missing")
            .expect("inspection task failed");
    coord.on_periodic_inspect_done(
        started_gen,
        observed,
        false,
        InspectEmitPolicy::Always,
        &emit,
    );
    assert!(matches!(
        drain_events(&ev_rx).as_slice(),
        [BackendEvent::SystemProxy(SystemProxyState::Ours {
            port: 17890
        })]
    ));
}

#[tokio::test]
async fn sysproxy_coordinator_port_change_respects_pending_disable_and_keeps_known_state_synced() {
    let (emit, ev_rx) = test_emitter();
    let mock = MockSystemProxy::new(OsProxySnapshot::default(), vec![])
        .with_write_delay(Duration::from_millis(60));
    let svc = Arc::new(SystemProxyService::new(mock));
    let mut coord = SysproxyCoordinator::new(Arc::clone(&svc), SystemProxyState::Off);

    // User toggles On (in-flight Enable on 17890) then immediately toggles Off (pending Disable),
    // then changes mixed port to 17891 before the in-flight Enable finishes.
    coord.request_toggle(17890);
    coord.request_toggle(17890);
    coord.settle_for_port_change(17890, 17891, &emit).await;

    assert_eq!(
        inspect_sysproxy(&svc, 17891).await.unwrap(),
        SystemProxyState::Off,
        "pending Disable must not be dropped and turned into an enabled proxy on new port"
    );
    assert_eq!(*coord.known_state(), SystemProxyState::Off);
    assert!(matches!(
        drain_events(&ev_rx).as_slice(),
        [BackendEvent::SystemProxy(SystemProxyState::Off)]
    ));

    // If follow_port fails after an in-flight Enable succeeded on old_port, known_state must
    // refresh from reality instead of remaining stuck at stale pre-flight Off.
    let mock2 = MockSystemProxy::new(OsProxySnapshot::default(), vec![]);
    let svc2 = Arc::new(SystemProxyService::new(mock2));
    let mut coord2 = SysproxyCoordinator::new(Arc::clone(&svc2), SystemProxyState::Off);
    coord2.request_toggle(17890);
    coord2.settle_for_port_change(17890, 17891, &emit).await;
    assert_eq!(
        inspect_sysproxy(&svc2, 17891).await.unwrap(),
        SystemProxyState::Ours { port: 17891 }
    );
    assert_eq!(
        *coord2.known_state(),
        SystemProxyState::Ours { port: 17891 }
    );

    let ep = ProxyEndpoint {
        enabled: true,
        host: "127.0.0.1".into(),
        port: 17890,
    };
    let ours_old = OsProxySnapshot {
        http: ep.clone(),
        https: ep.clone(),
        socks: ep,
        auto_config: false,
    };
    let failing_follow = MockSystemProxy::failing_writes(ours_old, "networksetup failed");
    let svc3 = Arc::new(SystemProxyService::new(failing_follow));
    let mut coord3 = SysproxyCoordinator::new(Arc::clone(&svc3), SystemProxyState::Off);
    assert!(!coord3.settle_for_port_change(17890, 17891, &emit).await);
    assert!(ev_rx.try_iter().any(|event| matches!(
        event, BackendEvent::Toast(notice) if notice.level == ToastLevel::Error && notice.title.contains("端口")
    )));
    assert_eq!(
        *coord3.known_state(),
        SystemProxyState::OtherApp {
            endpoint: "127.0.0.1:17890".into(),
        },
        "known_state must refresh from real OS state when follow_port fails"
    );
}

#[tokio::test]
async fn sysproxy_coordinator_other_app_double_toggle_and_toggle_then_force_takeover_converge() {
    let (emit, ev_rx) = test_emitter();
    let active_snap = OsProxySnapshot {
        http: ProxyEndpoint {
            enabled: true,
            host: "127.0.0.1".into(),
            port: 7897,
        },
        ..OsProxySnapshot::default()
    };
    let mock = MockSystemProxy::new(active_snap, vec![("127.0.0.1", 7897)])
        .with_write_delay(Duration::from_millis(40));
    let svc = Arc::new(SystemProxyService::new(mock));
    let mut coord = SysproxyCoordinator::new(
        Arc::clone(&svc),
        SystemProxyState::OtherApp {
            endpoint: "127.0.0.1:7897".into(),
        },
    );

    // 1. From OtherApp, rapid double-toggle (try on -> immediately cancel) must leave OtherApp
    // untouched and emit only SystemProxy(OtherApp) without popping a stale takeover prompt.
    coord.request_toggle(17890);
    coord.request_toggle(17890);
    drive_coord_until_idle(&mut coord, &emit).await;
    let events = drain_events(&ev_rx);
    assert!(matches!(
        events.as_slice(),
        [BackendEvent::SystemProxy(SystemProxyState::OtherApp { endpoint })]
            if endpoint == "127.0.0.1:7897"
    ));
    assert_eq!(
        inspect_sysproxy(&svc, 17890).await.unwrap(),
        SystemProxyState::OtherApp {
            endpoint: "127.0.0.1:7897".into()
        }
    );

    // 2. Toggle immediately followed by ForceTakeover must converge to Ours without leaking conflict.
    coord.request_toggle(17890);
    coord.request_force_takeover(17890);
    drive_coord_until_idle(&mut coord, &emit).await;
    let events = drain_events(&ev_rx);
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, BackendEvent::SystemProxyTakeoverRequired(_))),
        "stale conflict must not surface after ForceTakeover was requested: {events:?}"
    );
    assert!(events.iter().any(|e| matches!(
        e,
        BackendEvent::SystemProxy(SystemProxyState::Ours { port: 17890 })
    )));
    assert_eq!(
        inspect_sysproxy(&svc, 17890).await.unwrap(),
        SystemProxyState::Ours { port: 17890 }
    );
}

/// Quitting right after toggling must not leave a stale expectation on disk: the intent is
/// persisted while handling the command, before the (slow) OS write settles.
#[cfg(unix)]
#[tokio::test]
async fn toggle_system_proxy_persists_the_intent_before_the_os_write_settles() {
    use std::sync::atomic::AtomicBool;

    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().to_path_buf());
    dirs.ensure_layout().expect("layout");
    let settings = AppSettings {
        mixed_port: pick_free_port(),
        ..AppSettings::default()
    };
    assert_eq!(settings.last_session_sysproxy_enabled, None);
    save_settings(&dirs, &settings).unwrap();

    let (cmd_tx, cmd_rx) = async_mpsc::channel::<UiCommand>(32);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
    let sysproxy = Arc::new(SystemProxyService::new(SlowSystemProxy {
        snapshot: Mutex::new(OsProxySnapshot::default()),
        delay: Duration::from_secs(2),
    }));
    let helper = HelperBridge::new(
        HelperEndpointPolicy::DisabledForIsolation {
            reason: "intent persistence test",
        },
        Arc::new(SessionMockInstaller {
            installed: Arc::new(AtomicBool::new(false)),
        }),
        false,
    );
    let actor = tokio::spawn(run_backend_with_deps(
        BackendDeps {
            dirs: dirs.clone(),
            settings,
            allow_auto_app_update: false,
            sysproxy,
            helper,
            keychain: Arc::new(PlatformKeychain),
            intervals: BackendIntervals::PRODUCTION,
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        cmd_rx,
        ev_tx,
        Arc::new(Mutex::new(None)),
    ));

    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    let mut started = false;
    while tokio::time::Instant::now() < deadline && !started {
        while let Ok(ev) = ev_rx.try_recv() {
            if matches!(ev, BackendEvent::ActivePort(_)) {
                started = true;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(started, "backend must report its active port");

    cmd_tx
        .try_send(UiCommand::ToggleSystemProxy)
        .expect("toggle system proxy");

    // The OS write takes 2s; require the intent on disk well before that.
    let mut persisted = None;
    let deadline = tokio::time::Instant::now() + Duration::from_millis(800);
    while tokio::time::Instant::now() < deadline {
        if let Ok(raw) = std::fs::read_to_string(&dirs.settings_json)
            && let Ok(parsed) = serde_json::from_str::<AppSettings>(&raw)
            && parsed.last_session_sysproxy_enabled == Some(true)
        {
            persisted = Some(true);
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(
        persisted,
        Some(true),
        "toggling must persist the intent immediately, not only after the OS write settles"
    );

    cmd_tx.try_send(UiCommand::Quit).expect("quit");
    tokio::time::timeout(Duration::from_secs(20), actor)
        .await
        .expect("shutdown timeout")
        .expect("backend panic");
}

#[tokio::test]
async fn sysproxy_coordinator_retries_conflict_after_full_channel_under_on_change_only_and_always()
{
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(1);
    let emit = Arc::new(Emitter {
        tx: ev_tx.clone().into(),
        waker: Some(Default::default()),
    });
    let svc = Arc::new(SystemProxyService::new(MockSystemProxy::new(
        OsProxySnapshot::default(),
        vec![],
    )));
    let mut coord = SysproxyCoordinator::new(Arc::clone(&svc), SystemProxyState::Off);
    let external = SystemProxyState::OtherApp {
        endpoint: "127.0.0.1:7890".into(),
    };

    ev_tx
        .try_send(BackendEvent::ActivePort(Port::DEFAULT_MIXED))
        .expect("fill event channel");
    coord.on_periodic_inspect_done(
        0,
        Some(external.clone()),
        false,
        InspectEmitPolicy::OnChangeOnly,
        &emit,
    );
    assert_eq!(coord.known_state(), &SystemProxyState::Off);
    assert_eq!(drain_events(&ev_rx).len(), 1);

    coord.on_periodic_inspect_done(
        0,
        Some(external.clone()),
        false,
        InspectEmitPolicy::OnChangeOnly,
        &emit,
    );
    assert_eq!(coord.known_state(), &external);
    assert!(matches!(
        drain_events(&ev_rx).as_slice(),
        [BackendEvent::SystemProxy(st)] if st == &external
    ));

    coord.on_periodic_inspect_done(
        0,
        Some(external.clone()),
        false,
        InspectEmitPolicy::OnChangeOnly,
        &emit,
    );
    assert!(drain_events(&ev_rx).is_empty());

    let recovered = SystemProxyState::Off;
    ev_tx
        .try_send(BackendEvent::ActivePort(Port::DEFAULT_MIXED))
        .expect("fill event channel during Always");
    coord.on_periodic_inspect_done(
        0,
        Some(recovered.clone()),
        false,
        InspectEmitPolicy::Always,
        &emit,
    );
    assert_eq!(coord.known_state(), &external);
    let _ = drain_events(&ev_rx);

    coord.on_periodic_inspect_done(
        0,
        Some(recovered.clone()),
        false,
        InspectEmitPolicy::OnChangeOnly,
        &emit,
    );
    assert_eq!(coord.known_state(), &recovered);
    assert!(matches!(
        drain_events(&ev_rx).as_slice(),
        [BackendEvent::SystemProxy(SystemProxyState::Off)]
    ));
}

#[tokio::test]
async fn sysproxy_coordinator_bypass_retry_blocked_enable_port_change_and_origin_preservation() {
    struct ConfigurableMockSysproxy {
        state: Mutex<OsProxySnapshot>,
        bypass: Mutex<Vec<String>>,
        fail_bypass: AtomicBool,
        fail_enable: AtomicBool,
        delay: Duration,
    }

    impl ConfigurableMockSysproxy {
        fn new(snap: OsProxySnapshot, delay: Duration) -> Self {
            Self {
                state: Mutex::new(snap),
                bypass: Mutex::new(Vec::new()),
                fail_bypass: AtomicBool::new(false),
                fail_enable: AtomicBool::new(false),
                delay,
            }
        }
    }

    impl SystemProxyBackend for ConfigurableMockSysproxy {
        fn current(&self) -> Result<OsProxySnapshot, SystemProxyError> {
            Ok(self.state.lock().unwrap().clone())
        }

        fn is_loopback_endpoint_alive(&self, _host: &str, _port: u16) -> bool {
            true
        }

        fn set(&self, host: &str, port: u16, bypass: &[&str]) -> Result<(), SystemProxyError> {
            if !self.delay.is_zero() {
                std::thread::sleep(self.delay);
            }
            if self.fail_enable.load(Ordering::SeqCst) {
                return Err(SystemProxyError::Command("simulated enable failure".into()));
            }
            let mut snap = self.state.lock().unwrap();
            let ep = ProxyEndpoint {
                enabled: true,
                host: host.into(),
                port,
            };
            snap.http = ep.clone();
            snap.https = ep.clone();
            snap.socks = ep;
            snap.auto_config = false;
            *self.bypass.lock().unwrap() = bypass.iter().map(|s| (*s).to_string()).collect();
            Ok(())
        }

        fn clear(&self, _our_port: u16) -> Result<(), SystemProxyError> {
            *self.state.lock().unwrap() = OsProxySnapshot::default();
            self.bypass.lock().unwrap().clear();
            Ok(())
        }

        fn update_owned(
            &self,
            old_port: u16,
            new_port: Option<u16>,
            new_bypass: Option<&[&str]>,
        ) -> Result<SystemProxyState, SystemProxyError> {
            if !self.delay.is_zero() {
                std::thread::sleep(self.delay);
            }
            if new_port == Some(old_port)
                && new_bypass.is_some()
                && self.fail_bypass.load(Ordering::SeqCst)
            {
                return Err(SystemProxyError::Command("simulated bypass failure".into()));
            }
            let mut snap = self.state.lock().unwrap();
            let target_port = new_port.unwrap_or(old_port);
            if snap.http.enabled && snap.http.port == old_port {
                snap.http.port = target_port;
                snap.https.port = target_port;
                snap.socks.port = target_port;
                if let Some(b) = new_bypass {
                    *self.bypass.lock().unwrap() = b.iter().map(|s| (*s).to_string()).collect();
                }
                return Ok(SystemProxyState::Ours { port: target_port });
            }
            Ok(SystemProxyState::Off)
        }
    }

    // 1. Failed UpdateBypass must NOT poison applied_bypass; retrying identical bypass must dispatch
    //    to OS and succeed once recovered; duplicate call after success short-circuits cleanly.
    let (emit, ev_rx) = test_emitter();
    let mock = ConfigurableMockSysproxy::new(OsProxySnapshot::default(), Duration::ZERO);
    let svc = Arc::new(SystemProxyService::new(mock));
    let mut coord = SysproxyCoordinator::new(Arc::clone(&svc), SystemProxyState::Off)
        .with_effective_bypass(vec!["127.0.0.1".into()]);
    coord.request_toggle(17890);
    drive_coord_until_idle(&mut coord, &emit).await;
    let _ = drain_events(&ev_rx);
    assert_eq!(
        svc.backend().bypass.lock().unwrap().as_slice(),
        ["127.0.0.1"]
    );

    svc.backend().fail_bypass.store(true, Ordering::SeqCst);
    assert!(coord.update_effective_bypass(
        vec!["127.0.0.1".into(), "corp.local".into()],
        17890,
        UpdateBypassOrigin::User,
    ));
    drive_coord_until_idle(&mut coord, &emit).await;
    let events = drain_events(&ev_rx);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, BackendEvent::Toast(t) if t.level == ToastLevel::Error))
    );
    assert_eq!(
        svc.backend().bypass.lock().unwrap().as_slice(),
        ["127.0.0.1"]
    );

    svc.backend().fail_bypass.store(false, Ordering::SeqCst);
    assert!(
        coord.update_effective_bypass(
            vec!["127.0.0.1".into(), "corp.local".into()],
            17890,
            UpdateBypassOrigin::User,
        ),
        "retrying same bypass after failed OS write must NOT short-circuit"
    );
    drive_coord_until_idle(&mut coord, &emit).await;
    let events = drain_events(&ev_rx);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, BackendEvent::Toast(t) if t.level == ToastLevel::Success))
    );
    assert_eq!(
        svc.backend().bypass.lock().unwrap().as_slice(),
        ["127.0.0.1", "corp.local"]
    );
    assert!(!coord.update_effective_bypass(
        vec!["127.0.0.1".into(), "corp.local".into()],
        17890,
        UpdateBypassOrigin::User,
    ));

    // 2. blocked_enable_with_pending_bypass settles AutoRestore failure AND User Conflict persistence.
    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().to_path_buf());
    dirs.ensure_layout().expect("layout");
    let mut settings = AppSettings {
        last_session_sysproxy_enabled: Some(true),
        ..AppSettings::default()
    };
    save_settings(&dirs, &settings).expect("save");

    // 2a. AutoRestore fails while UpdateBypass is pending -> auto_restore_failed must be true.
    let mock_ar =
        ConfigurableMockSysproxy::new(OsProxySnapshot::default(), Duration::from_millis(40));
    mock_ar.fail_enable.store(true, Ordering::SeqCst);
    let svc_ar = Arc::new(SystemProxyService::new(mock_ar));
    let mut coord_ar = SysproxyCoordinator::new(svc_ar, SystemProxyState::Off);
    coord_ar.restore_when_ready = true;
    coord_ar
        .reconcile_core(
            &CoreStatus::Running {
                pid: Some(1),
                version: "0.30.0".into(),
                started_at_unix: 1,
                under_helper: false,
            },
            17890,
            &emit,
        )
        .await;
    assert!(coord_ar.update_effective_bypass(
        vec!["new.dev.test".into()],
        17890,
        UpdateBypassOrigin::SystemHostsSync,
    ));
    let done = coord_ar
        .writes
        .join_next()
        .await
        .expect("auto-restore done");
    coord_ar.finish_task(done, &mut settings, &dirs, &emit);
    assert!(
        coord_ar.desired_enabled_for_persistence(),
        "AutoRestore failure with cancelled pending UpdateBypass must preserve desired_enabled_for_persistence"
    );
    assert_eq!(
        crate::load_settings_with_env(&dirs, false, None).last_session_sysproxy_enabled,
        Some(true)
    );

    // 2b. User Enable hits Conflict while UpdateBypass is pending -> disk persists Some(false).
    let conflict_snap = OsProxySnapshot {
        http: ProxyEndpoint {
            enabled: true,
            host: "127.0.0.1".into(),
            port: 7897,
        },
        ..OsProxySnapshot::default()
    };
    let mock_conflict = ConfigurableMockSysproxy::new(conflict_snap, Duration::from_millis(40));
    let svc_conflict = Arc::new(SystemProxyService::new(mock_conflict));
    let mut coord_conflict = SysproxyCoordinator::new(
        svc_conflict,
        SystemProxyState::OtherApp {
            endpoint: "127.0.0.1:7897".into(),
        },
    );
    coord_conflict.request_toggle(17890);
    assert!(coord_conflict.update_effective_bypass(
        vec!["new.dev.test".into()],
        17890,
        UpdateBypassOrigin::SystemHostsSync,
    ));
    let done = coord_conflict
        .writes
        .join_next()
        .await
        .expect("conflict done");
    coord_conflict.finish_task(done, &mut settings, &dirs, &emit);
    assert_eq!(
        crate::load_settings_with_env(&dirs, false, None).last_session_sysproxy_enabled,
        Some(false),
        "User Enable Conflict with cancelled pending UpdateBypass must persist Some(false) to disk"
    );

    // 3. settle_for_port_change applies latest effective_bypass even when known_state.is_ours()
    //    and pending was Enable.
    let mock_port =
        ConfigurableMockSysproxy::new(OsProxySnapshot::default(), Duration::from_millis(40));
    let svc_port = Arc::new(SystemProxyService::new(mock_port));
    let mut coord_port = SysproxyCoordinator::new(Arc::clone(&svc_port), SystemProxyState::Off)
        .with_effective_bypass(vec!["old.test".into()]);
    coord_port.request_toggle(17890);
    // Double toggle while Enable(old.test) is in-flight so pending becomes Enable.
    coord_port.request_toggle(17890);
    coord_port.request_toggle(17890);
    assert!(coord_port.update_effective_bypass(
        vec!["new.test".into()],
        17890,
        UpdateBypassOrigin::User,
    ));
    assert!(coord_port.settle_for_port_change(17890, 17891, &emit).await);
    assert_eq!(
        svc_port.backend().bypass.lock().unwrap().as_slice(),
        ["new.test"],
        "settle_for_port_change must not drop pending Enable bypass when already Ours"
    );

    // 4. SystemHostsSync superseding an in-flight UpdateBypass(User) must preserve User toast.
    let (emit2, ev_rx2) = test_emitter();
    let mock_origin =
        ConfigurableMockSysproxy::new(OsProxySnapshot::default(), Duration::from_millis(40));
    let svc_origin = Arc::new(SystemProxyService::new(mock_origin));
    let mut coord_origin = SysproxyCoordinator::new(Arc::clone(&svc_origin), SystemProxyState::Off)
        .with_effective_bypass(vec!["127.0.0.1".into()]);
    coord_origin.request_toggle(17890);
    drive_coord_until_idle(&mut coord_origin, &emit2).await;
    let _ = drain_events(&ev_rx2);

    svc_origin
        .backend()
        .fail_bypass
        .store(true, Ordering::SeqCst);
    assert!(coord_origin.update_effective_bypass(
        vec!["127.0.0.1".into(), "user.test".into()],
        17890,
        UpdateBypassOrigin::User,
    ));
    // Background /etc/hosts sync arrives while User UpdateBypass is in-flight.
    assert!(coord_origin.update_effective_bypass(
        vec!["127.0.0.1".into(), "user.test".into(), "hosts.test".into()],
        17890,
        UpdateBypassOrigin::SystemHostsSync,
    ));
    drive_coord_until_idle(&mut coord_origin, &emit2).await;
    let events2 = drain_events(&ev_rx2);
    assert!(
        events2
            .iter()
            .any(|e| matches!(e, BackendEvent::Toast(t) if t.level == ToastLevel::Error)),
        "SystemHostsSync superseding in-flight User UpdateBypass must still emit User error toast: {events2:?}"
    );
}

#[tokio::test]
async fn drain_records_the_completed_bypass_and_discards_the_queued_replacement() {
    let mock = MockSystemProxy::new(OsProxySnapshot::default(), vec![]);
    let service = Arc::new(SystemProxyService::new(mock));
    let mut coord = SysproxyCoordinator::new(Arc::clone(&service), SystemProxyState::Off)
        .with_effective_bypass(vec!["first.test".into()]);
    coord.request_toggle(17890);
    assert!(coord.update_effective_bypass(
        vec!["queued.test".into()],
        17890,
        UpdateBypassOrigin::User
    ));
    coord.drain_for_shutdown().await;
    assert!(!coord.is_busy());
    assert_eq!(coord.known_state(), &SystemProxyState::Ours { port: 17890 });
    assert!(!coord.update_effective_bypass(
        vec!["first.test".into()],
        17890,
        UpdateBypassOrigin::User
    ));
    assert!(coord.update_effective_bypass(
        vec!["queued.test".into()],
        17890,
        UpdateBypassOrigin::User
    ));
    coord.drain_for_shutdown().await;
    assert_eq!(service.backend().write_calls.load(Ordering::SeqCst), 2);
    assert!(coord.writes.try_join_next().is_none());
}

#[tokio::test]
async fn failed_bypass_refresh_restores_os_state_and_only_notifies_the_user_for_manual_edits() {
    let proxy = MockSystemProxy::new(OsProxySnapshot::default(), vec![]);
    let service = Arc::new(SystemProxyService::new(proxy));
    let (emit, events) = test_emitter();
    let mut coord = SysproxyCoordinator::new(Arc::clone(&service), SystemProxyState::Off);
    coord.request_toggle(17890);
    drive_coord_until_idle(&mut coord, &emit).await;
    drain_events(&events);
    *service.backend().fail_writes_only.lock().unwrap() = Some("write failed".into());
    for origin in [
        UpdateBypassOrigin::SystemHostsSync,
        UpdateBypassOrigin::User,
    ] {
        assert!(coord.update_effective_bypass(vec!["retry.test".into()], 17890, origin));
        drive_coord_until_idle(&mut coord, &emit).await;
        let replies = drain_events(&events);
        assert!(matches!(
            replies.first(),
            Some(BackendEvent::SystemProxy(SystemProxyState::Ours {
                port: 17890
            }))
        ));
        if origin == UpdateBypassOrigin::User {
            assert!(
                matches!(replies.get(1), Some(BackendEvent::Toast(t)) if t.level == ToastLevel::Error && t.title == "更新系统代理绕过列表失败")
            );
        } else {
            assert_eq!(replies.len(), 1);
        }
    }
}

#[tokio::test]
async fn takeover_requires_a_running_core_and_never_arms_a_deferred_toggle() {
    let (_temp, mut rt, events) = validated_runtime();
    rt.machine = CoreMachine::new();
    rt.handle_command(UiCommand::ForceTakeoverSystemProxy).await;
    assert!(!rt.sysproxy_coord.is_busy());
    assert!(!rt.sysproxy_coord.restore_when_ready);
    assert!(!rt.dirs.settings_json.exists());
    assert!(matches!(events.try_recv(), Ok(BackendEvent::Toast(t))
        if t.level == ToastLevel::Warning && t.title.contains("请等待内核运行")));
    for intended in [true, false] {
        rt.handle_command(UiCommand::ToggleSystemProxy).await;
        assert!(!rt.sysproxy_coord.is_busy());
        assert_eq!(rt.sysproxy_coord.restore_when_ready, intended);
        let saved = crate::load_settings_with_env(&rt.dirs, false, None);
        assert_eq!(saved.last_session_sysproxy_enabled, Some(intended));
        assert!(
            matches!(events.try_recv(), Ok(BackendEvent::Toast(t)) if t.level == ToastLevel::Info)
        );
    }
    assert!(events.try_recv().is_err());
}
