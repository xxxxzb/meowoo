use super::*;

#[tokio::test]
async fn live_backend_hibernation_popover_traffic_only_and_reopen_immediate_refresh() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().to_path_buf());
    if CoreStore::new(dirs.clone(), None).resolve_binary().is_err() {
        return;
    }
    dirs.ensure_layout().expect("layout");

    let port1 = pick_free_port();
    let port2 = pick_free_port();
    let (cmd_tx, cmd_rx) = async_mpsc::channel::<UiCommand>(64);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
    let wake_count = Arc::new(AtomicUsize::new(0));
    let wake_counter = Arc::clone(&wake_count);
    let waker: SharedWaker = Arc::new(Mutex::new(Some(Box::new(move || {
        wake_counter.fetch_add(1, Ordering::Relaxed);
    }))));

    struct SharedMockSystemProxy(Arc<MockSystemProxy>);
    impl SystemProxyBackend for SharedMockSystemProxy {
        fn current(&self) -> Result<OsProxySnapshot, SystemProxyError> {
            self.0.current()
        }
        fn set(&self, host: &str, port: u16, bypass: &[&str]) -> Result<(), SystemProxyError> {
            self.0.set(host, port, bypass)
        }
        fn clear(&self, our_port: u16) -> Result<(), SystemProxyError> {
            self.0.clear(our_port)
        }
        fn is_loopback_endpoint_alive(&self, host: &str, port: u16) -> bool {
            self.0.is_loopback_endpoint_alive(host, port)
        }
    }

    let mock_sysproxy = Arc::new(MockSystemProxy::new(OsProxySnapshot::default(), vec![]));
    let sysproxy_svc = Arc::new(SystemProxyService::new(SharedMockSystemProxy(Arc::clone(
        &mock_sysproxy,
    ))));
    let helper_bridge = HelperBridge::new(
        HelperEndpointPolicy::DisabledForIsolation {
            reason: "hibernation integration test",
        },
        Arc::new(MacHelperInstaller),
        false,
    );

    cmd_tx
        .try_send(UiCommand::SetUiVisibility {
            main_visible: false,
            popover_visible: false,
        })
        .expect("queue initial background visibility");

    let actor = tokio::spawn(run_backend_with_deps(
        BackendDeps {
            dirs: dirs.clone(),
            settings: AppSettings {
                mixed_port: port1,
                ..AppSettings::default()
            },
            allow_auto_app_update: false,
            sysproxy: sysproxy_svc,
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

    let dl = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut saw_running = false;
    while tokio::time::Instant::now() < dl {
        while let Ok(ev) = ev_rx.try_recv() {
            if matches!(ev, BackendEvent::CoreStatus(CoreStatus::Running { .. })) {
                saw_running = true;
            }
        }
        if saw_running {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        saw_running,
        "core failed to start in background hibernation"
    );

    tokio::time::sleep(Duration::from_millis(400)).await;
    let _ = drain_events(&ev_rx);
    let wakes_before_idle = wake_count.load(Ordering::Relaxed);

    tokio::time::sleep(Duration::from_millis(3200)).await;
    let idle_events = drain_events(&ev_rx);
    for ev in &idle_events {
        assert!(
            !matches!(
                ev,
                BackendEvent::Traffic(_)
                    | BackendEvent::ProcessMemory(_)
                    | BackendEvent::Connections(_)
                    | BackendEvent::Rules(_)
                    | BackendEvent::LogsBatch(_)
            ),
            "hibernating backend must not emit telemetry event: {ev:?}"
        );
    }
    assert_eq!(
        wake_count.load(Ordering::Relaxed),
        wakes_before_idle,
        "unchanged idle sysproxy polls must not spuriously wake hidden UI"
    );

    let other_ep = ProxyEndpoint {
        enabled: true,
        host: "127.0.0.1".into(),
        port: 9999,
    };
    mock_sysproxy.set_snapshot(OsProxySnapshot {
        http: other_ep.clone(),
        https: other_ep.clone(),
        socks: other_ep,
        auto_config: false,
    });
    let conflict_dl = tokio::time::Instant::now() + Duration::from_secs(6);
    let mut saw_other_app = false;
    while tokio::time::Instant::now() < conflict_dl {
        for ev in drain_events(&ev_rx) {
            if matches!(
                ev,
                BackendEvent::SystemProxy(SystemProxyState::OtherApp { .. })
            ) {
                saw_other_app = true;
            }
        }
        if saw_other_app {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        saw_other_app,
        "external system proxy conflict polling must remain active while hibernating"
    );

    let _ = drain_events(&ev_rx);
    cmd_tx
        .try_send(UiCommand::SetUiVisibility {
            main_visible: false,
            popover_visible: true,
        })
        .expect("send popover visible");
    let pop_dl = tokio::time::Instant::now() + Duration::from_secs(4);
    let mut saw_pop_proxies = false;
    let mut saw_pop_traffic = false;
    while tokio::time::Instant::now() < pop_dl {
        for ev in drain_events(&ev_rx) {
            match ev {
                BackendEvent::Proxies(_) => saw_pop_proxies = true,
                BackendEvent::Traffic(_) => saw_pop_traffic = true,
                BackendEvent::Connections(_)
                | BackendEvent::ProcessMemory(_)
                | BackendEvent::LogsBatch(_) => {
                    panic!("popover-only visibility must not emit heavy telemetry: {ev:?}");
                }
                _ => {}
            }
        }
        if saw_pop_proxies && saw_pop_traffic {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(saw_pop_proxies, "popover open must refresh proxies");
    assert!(saw_pop_traffic, "popover open must stream /traffic");

    cmd_tx
        .try_send(UiCommand::SetUiVisibility {
            main_visible: false,
            popover_visible: false,
        })
        .expect("send hide popover");
    tokio::time::sleep(Duration::from_millis(200)).await;
    let _ = drain_events(&ev_rx);

    cmd_tx
        .try_send(UiCommand::SetMixedPort(port2))
        .expect("change mixed port while hibernating");
    let port_dl = tokio::time::Instant::now() + Duration::from_secs(8);
    let mut saw_port2 = false;
    while tokio::time::Instant::now() < port_dl {
        for ev in drain_events(&ev_rx) {
            if matches!(ev, BackendEvent::ActivePort(p) if p == port2) {
                saw_port2 = true;
            }
        }
        if saw_port2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        saw_port2,
        "SetMixedPort did not update ActivePort while hibernating"
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    let _ = drain_events(&ev_rx);
    tokio::time::sleep(Duration::from_millis(1600)).await;
    for ev in drain_events(&ev_rx) {
        assert!(
            !matches!(
                ev,
                BackendEvent::Traffic(_)
                    | BackendEvent::Connections(_)
                    | BackendEvent::ProcessMemory(_)
            ),
            "port restart while hibernating must keep streams closed: {ev:?}"
        );
    }

    cmd_tx
        .try_send(UiCommand::SetUiVisibility {
            main_visible: true,
            popover_visible: false,
        })
        .expect("reopen main window");
    let reopen_dl = tokio::time::Instant::now() + Duration::from_secs(3);
    let mut saw_mem = false;
    let mut saw_conns = false;
    let mut saw_rules = false;
    let mut saw_reopen_traffic = false;
    while tokio::time::Instant::now() < reopen_dl {
        for ev in drain_events(&ev_rx) {
            match ev {
                BackendEvent::ProcessMemory(m)
                    if m.client_bytes.is_some() && m.core_bytes.is_some() =>
                {
                    saw_mem = true;
                }
                BackendEvent::Connections(_) => saw_conns = true,
                BackendEvent::Rules(_) => saw_rules = true,
                BackendEvent::Traffic(_) => saw_reopen_traffic = true,
                _ => {}
            }
        }
        if saw_mem && saw_conns && saw_rules && saw_reopen_traffic {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        saw_mem,
        "reopen must trigger immediate dual ProcessMemory sample"
    );
    assert!(saw_conns, "reopen must refresh connections immediately");
    assert!(saw_rules, "reopen must refresh rules immediately");
    assert!(saw_reopen_traffic, "reopen must reconnect /traffic stream");

    cmd_tx.try_send(UiCommand::Quit).expect("quit");
    tokio::time::timeout(Duration::from_secs(6), actor)
        .await
        .expect("shutdown timeout")
        .expect("actor panic");
    assert!(
        !dirs.pid_file.exists(),
        "meow.pid should be cleaned up on quit"
    );
    assert!(
        !dirs.control_sock.exists(),
        "controller.sock should be cleaned up on quit"
    );
}

#[tokio::test]
async fn live_backend_rapid_open_close_and_settings_change_respect_visibility_gating() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().to_path_buf());
    if CoreStore::new(dirs.clone(), None).resolve_binary().is_err() {
        return;
    }
    dirs.ensure_layout().expect("layout");

    let port = pick_free_port();
    let (cmd_tx, cmd_rx) = async_mpsc::channel::<UiCommand>(64);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
    let wake_count = Arc::new(AtomicUsize::new(0));
    let wake_counter = Arc::clone(&wake_count);
    let waker: SharedWaker = Arc::new(Mutex::new(Some(Box::new(move || {
        wake_counter.fetch_add(1, Ordering::Relaxed);
    }))));
    let sysproxy = Arc::new(SystemProxyService::new(MockSystemProxy::new(
        OsProxySnapshot::default(),
        vec![],
    )));
    let helper_bridge = HelperBridge::new(
        HelperEndpointPolicy::DisabledForIsolation {
            reason: "visibility gating integration test",
        },
        Arc::new(MacHelperInstaller),
        false,
    );

    cmd_tx
        .try_send(UiCommand::SetUiVisibility {
            main_visible: false,
            popover_visible: false,
        })
        .expect("initial hibernate");

    let actor = tokio::spawn(run_backend_with_deps(
        BackendDeps {
            dirs: dirs.clone(),
            settings: AppSettings {
                mixed_port: port,
                ..AppSettings::default()
            },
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

    let dl = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut running = false;
    while tokio::time::Instant::now() < dl {
        for ev in drain_events(&ev_rx) {
            if matches!(ev, BackendEvent::CoreStatus(CoreStatus::Running { .. })) {
                running = true;
            }
        }
        if running {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(running, "core failed to start");
    tokio::time::sleep(Duration::from_millis(300)).await;
    let _ = drain_events(&ev_rx);

    let wakes_before_rapid = wake_count.load(Ordering::Relaxed);
    cmd_tx
        .try_send(UiCommand::SetUiVisibility {
            main_visible: true,
            popover_visible: false,
        })
        .expect("open main");
    cmd_tx
        .try_send(UiCommand::SetUiVisibility {
            main_visible: false,
            popover_visible: false,
        })
        .expect("close main immediately");
    tokio::time::sleep(Duration::from_millis(600)).await;
    let rapid_leaked: Vec<BackendEvent> = drain_events(&ev_rx)
        .into_iter()
        .filter(|ev| {
            matches!(
                ev,
                BackendEvent::Connections(_)
                    | BackendEvent::DnsResults(_)
                    | BackendEvent::Rules(_)
                    | BackendEvent::RuleProviders(_)
                    | BackendEvent::Statistics(_)
                    | BackendEvent::Capabilities { .. }
                    | BackendEvent::LogsBatch(_)
            )
        })
        .collect();
    assert!(
        rapid_leaked.is_empty(),
        "rapid [open, close] leaked main-only events while hibernating: {rapid_leaked:?}"
    );
    assert_eq!(
        wake_count.load(Ordering::Relaxed),
        wakes_before_rapid,
        "coalesced [open, close] must not spuriously wake hibernating UI"
    );

    cmd_tx
        .try_send(UiCommand::SetAllowLan(true))
        .expect("settings change while hibernating");
    tokio::time::sleep(Duration::from_millis(700)).await;
    for ev in drain_events(&ev_rx) {
        assert!(
            !matches!(
                ev,
                BackendEvent::Proxies(_)
                    | BackendEvent::Rules(_)
                    | BackendEvent::RuleProviders(_)
                    | BackendEvent::DnsResults(_)
                    | BackendEvent::Statistics(_)
            ),
            "hibernating SetAllowLan must skip snapshots: {ev:?}"
        );
    }

    cmd_tx
        .try_send(UiCommand::SetUiVisibility {
            main_visible: false,
            popover_visible: true,
        })
        .expect("open popover only");
    tokio::time::sleep(Duration::from_millis(300)).await;
    let _ = drain_events(&ev_rx);

    cmd_tx
        .try_send(UiCommand::SetAllowLan(false))
        .expect("settings change while popover visible");
    let pop_dl = tokio::time::Instant::now() + Duration::from_secs(3);
    let mut saw_pop_proxies = false;
    while tokio::time::Instant::now() < pop_dl {
        for ev in drain_events(&ev_rx) {
            match ev {
                BackendEvent::Proxies(_) => saw_pop_proxies = true,
                BackendEvent::Rules(_)
                | BackendEvent::RuleProviders(_)
                | BackendEvent::DnsResults(_)
                | BackendEvent::Statistics(_) => {
                    panic!("popover-only SetAllowLan must skip heavy snapshots: {ev:?}");
                }
                _ => {}
            }
        }
        if saw_pop_proxies {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert!(
        saw_pop_proxies,
        "popover-only SetAllowLan must still refresh proxies"
    );

    cmd_tx
        .try_send(UiCommand::SetUiVisibility {
            main_visible: true,
            popover_visible: false,
        })
        .expect("open main");
    tokio::time::sleep(Duration::from_millis(400)).await;
    let _ = drain_events(&ev_rx);

    cmd_tx
        .try_send(UiCommand::SetAllowLan(true))
        .expect("settings change while main visible");
    let full_dl = tokio::time::Instant::now() + Duration::from_secs(3);
    let mut saw_full_rules = false;
    let mut saw_full_stats = false;
    while tokio::time::Instant::now() < full_dl {
        for ev in drain_events(&ev_rx) {
            match ev {
                BackendEvent::Rules(_) => saw_full_rules = true,
                BackendEvent::Statistics(_) => saw_full_stats = true,
                _ => {}
            }
        }
        if saw_full_rules && saw_full_stats {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert!(
        saw_full_rules && saw_full_stats,
        "main-visible SetAllowLan must refresh full snapshots"
    );

    cmd_tx.try_send(UiCommand::Quit).expect("quit");
    tokio::time::timeout(Duration::from_secs(6), actor)
        .await
        .expect("shutdown timeout")
        .expect("actor panic");
}

#[cfg(unix)]
#[tokio::test]
async fn live_backend_privileged_helper_reopen_preserves_and_refreshes_core_memory() {
    use meowoo_helper_proto::{
        HelperRequest, HelperResponse, HelperStatus, PROTOCOL_VERSION, decode_request,
        encode_response,
    };
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

    if sample_os_process_memory(1) != ProcessMemorySample::PermissionDenied {
        return;
    }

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

    let core_slot: Arc<tokio::sync::Mutex<Option<ManagedCore>>> =
        Arc::new(tokio::sync::Mutex::new(None));
    let server_cancel = CancellationToken::new();
    let api_proxy_task = spawn_mock_helper_api_proxy(
        helper_api_sock.clone(),
        helper_dirs.control_sock.clone(),
        helper_secret,
        server_cancel.clone(),
    );

    let listener = tokio::net::UnixListener::bind(&helper_sock).expect("bind mock helper sock");
    let srv_core = Arc::clone(&core_slot);
    let srv_cancel = server_cancel.clone();
    let srv_dirs = helper_dirs.clone();
    let srv_api_sock = helper_api_sock.clone();
    let srv_meow = real_meow.clone();
    let server_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = srv_cancel.cancelled() => break,
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { continue };
                    let core_slot = Arc::clone(&srv_core);
                    let hdirs = srv_dirs.clone();
                    let api_sock = srv_api_sock.clone();
                    let meow_bin = srv_meow.clone();
                    tokio::spawn(async move {
                        let (r, mut w) = stream.into_split();
                        let mut reader = BufReader::new(r);
                        let mut line = String::new();
                        if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                            return;
                        }
                        let resp = match decode_request(line.as_bytes()) {
                            Ok(HelperRequest::Ping | HelperRequest::Status) => {
                                let guard = core_slot.lock().await;
                                let running = guard.is_some();
                                HelperResponse::Ok {
                                    status: HelperStatus {
                                        protocol_version: PROTOCOL_VERSION,
                                        core_running: running,
                                        core_version: Some("0.30.0".into()),
                                        core_pid: running.then_some(1),
                                        tun_enabled: false,
                                        restart_count: 0,
                                        gave_up: false,
                                        control_socket_path: Some(
                                            api_sock.display().to_string(),
                                        ),
                                    },
                                }
                            }
                            Ok(HelperRequest::ApplyCore { config_yaml, .. }) => {
                                let mut guard = core_slot.lock().await;
                                if guard.is_none() {
                                    atomic_write_private(
                                        &hdirs.config_yaml,
                                        config_yaml.as_bytes(),
                                    )
                                    .expect("write helper config");
                                    let child = ManagedCore::spawn(&meow_bin, &hdirs)
                                        .expect("spawn helper meow");
                                    let dl = std::time::Instant::now() + Duration::from_secs(5);
                                    while !hdirs.control_sock.exists()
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
                                        core_pid: Some(1),
                                        tun_enabled: false,
                                        restart_count: 0,
                                        gave_up: false,
                                        control_socket_path: Some(
                                            api_sock.display().to_string(),
                                        ),
                                    },
                                }
                            }
                            Ok(HelperRequest::StopCore) => {
                                if let Some(mut c) = core_slot.lock().await.take() {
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
                                            api_sock.display().to_string(),
                                        ),
                                    },
                                }
                            }
                            _ => HelperResponse::Error {
                                code: "unsupported".into(),
                                message: "unsupported".into(),
                            },
                        };
                        let encoded = encode_response(&resp).expect("encode resp");
                        let _ = w.write_all(&encoded).await;
                        let _ = w.flush().await;
                    });
                }
            }
        }
        if let Some(mut c) = srv_core.lock().await.take() {
            c.stop_gracefully().await;
        }
    });

    let port = pick_free_port();
    let (cmd_tx, cmd_rx) = async_mpsc::channel::<UiCommand>(32);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
    let waker: SharedWaker = Arc::new(Mutex::new(None));
    let sysproxy = Arc::new(SystemProxyService::new(MockSystemProxy::new(
        OsProxySnapshot::default(),
        vec![],
    )));
    let helper_bridge = HelperBridge::new(
        HelperEndpointPolicy::IsolatedOverride(helper_sock),
        Arc::new(MacHelperInstaller),
        false,
    );

    let actor = tokio::spawn(run_backend_with_deps(
        BackendDeps {
            dirs: dirs.clone(),
            settings: AppSettings {
                mixed_port: port,
                ..AppSettings::default()
            },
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

    let dl = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut initial_core_mem = None;
    while tokio::time::Instant::now() < dl {
        for ev in drain_events(&ev_rx) {
            if let BackendEvent::ProcessMemory(m) = ev
                && let Some(bytes) = m.core_bytes
            {
                initial_core_mem = Some(bytes);
            }
        }
        if initial_core_mem.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        initial_core_mem.is_some(),
        "expected live core memory via /memory WS fallback"
    );

    cmd_tx
        .try_send(UiCommand::SetUiVisibility {
            main_visible: false,
            popover_visible: false,
        })
        .expect("hibernate");
    tokio::time::sleep(Duration::from_millis(250)).await;
    let _ = drain_events(&ev_rx);

    cmd_tx
        .try_send(UiCommand::SetUiVisibility {
            main_visible: true,
            popover_visible: false,
        })
        .expect("reopen");
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let mem_events: Vec<ProcessMemorySnapshot> = drain_events(&ev_rx)
        .into_iter()
        .filter_map(|ev| match ev {
            BackendEvent::ProcessMemory(m) => Some(m),
            _ => None,
        })
        .collect();

    cmd_tx.try_send(UiCommand::Quit).expect("quit");
    let _ = tokio::time::timeout(Duration::from_secs(6), actor).await;
    server_cancel.cancel();
    let _ = server_task.await;
    let _ = api_proxy_task.await;

    assert!(
        !mem_events.is_empty(),
        "reopen must emit ProcessMemory promptly"
    );
    assert!(
        mem_events.iter().all(|m| m.core_bytes.is_some()),
        "reopening main under privileged helper must never wipe core_bytes to None: {mem_events:?}"
    );
}

#[tokio::test]
async fn live_backend_hidden_window_takeover_streams_traffic_for_tray_and_hibernates_when_off() {
    use meowoo_platform::InMemoryCredentialStore;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().to_path_buf());
    if CoreStore::new(dirs.clone(), None).resolve_binary().is_err() {
        return;
    }
    dirs.ensure_layout().expect("layout");

    // Local sink so traffic routed through `mixed_port` generates real non-zero throughput.
    let sink_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind sink");
    let sink_port = sink_listener.local_addr().expect("sink addr").port();
    let net_cancel = CancellationToken::new();
    let sink_cancel = net_cancel.clone();
    let sink_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = sink_cancel.cancelled() => break,
                res = sink_listener.accept() => {
                    let Ok((mut conn, _)) = res else { break };
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let Ok(Ok(n)) = tokio::time::timeout(Duration::from_secs(3), conn.read(&mut buf)).await else { return };
                        if n == 0 { return; }
                        let reply = vec![b'R'; 32 * 1024];
                        let _ = conn.write_all(&reply).await;
                        let _ = conn.flush().await;
                    });
                }
            }
        }
    });

    let mut settings = AppSettings::default();
    let port_probe = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    settings.mixed_port =
        Port::try_new(port_probe.local_addr().expect("port").port()).expect("valid port");
    drop(port_probe);
    let (cmd_tx, cmd_rx) = async_mpsc::channel::<UiCommand>(64);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
    cmd_tx
        .try_send(UiCommand::SetUiVisibility {
            main_visible: false,
            popover_visible: false,
        })
        .expect("send initial hidden visibility");

    let sysproxy = Arc::new(SystemProxyService::new(
        meowoo_platform::InMemorySystemProxy::default(),
    ));
    let helper = HelperBridge::new(
        HelperEndpointPolicy::DisabledForIsolation {
            reason: "unit test",
        },
        Arc::new(MacHelperInstaller),
        false,
    );
    let actor = tokio::spawn(run_backend_with_deps(
        BackendDeps {
            dirs: dirs.clone(),
            settings,
            allow_auto_app_update: false,
            sysproxy,
            helper,
            keychain: Arc::new(InMemoryCredentialStore::default()),
            intervals: BackendIntervals::PRODUCTION,
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        cmd_rx,
        ev_tx,
        Arc::new(Mutex::new(None)),
    ));

    let mut app = meowoo_model::AppState::default();
    let start_dl = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < start_dl {
        for ev in drain_events(&ev_rx) {
            app.apply_event(ev);
        }
        if app.core_status.is_running() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(app.core_status.is_running(), "core must reach Running");
    assert!(
        !app.is_taking_over_traffic(),
        "initial takeover must be Off"
    );

    tokio::time::sleep(Duration::from_millis(1400)).await;
    let idle_events = drain_events(&ev_rx);
    let idle_traffic_count = idle_events
        .iter()
        .filter(|ev| matches!(ev, BackendEvent::Traffic(_)))
        .count();
    for ev in idle_events {
        app.apply_event(ev);
    }
    assert_eq!(
        idle_traffic_count, 0,
        "closed window with no takeover must stay hibernated (zero /traffic events)"
    );

    cmd_tx
        .try_send(UiCommand::ToggleSystemProxy)
        .expect("enable system proxy");
    let sp_dl = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < sp_dl {
        for ev in drain_events(&ev_rx) {
            app.apply_event(ev);
        }
        if app.is_taking_over_traffic() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(app.is_taking_over_traffic(), "system proxy must be Ours");

    let mixed_port = app.active_mixed_port().get();
    let traffic_driver = tokio::spawn(async move {
        drive_http_connect_traffic(
            mixed_port,
            "127.0.0.1",
            sink_port,
            16 * 1024,
            32 * 1024,
            Duration::from_millis(200),
        )
        .await;
    });

    let mut saw_nonzero_rate = false;
    let rate_dl = tokio::time::Instant::now() + Duration::from_secs(6);
    while tokio::time::Instant::now() < rate_dl {
        for ev in drain_events(&ev_rx) {
            if let BackendEvent::Traffic(sample) = &ev
                && (sample.up > 0 || sample.down > 0)
            {
                saw_nonzero_rate = true;
            }
            app.apply_event(ev);
        }
        if saw_nonzero_rate {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    let _ = traffic_driver.await;
    assert!(
        saw_nonzero_rate,
        "closed window with active system proxy must receive live non-zero /traffic samples for tray"
    );

    cmd_tx
        .try_send(UiCommand::ToggleSystemProxy)
        .expect("disable system proxy");
    let off_dl = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < off_dl {
        for ev in drain_events(&ev_rx) {
            app.apply_event(ev);
        }
        if !app.is_taking_over_traffic() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!app.is_taking_over_traffic(), "system proxy must be Off");
    // Drain any in-flight event right around teardown, then assert silence over >1.3s.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let _ = drain_events(&ev_rx);
    tokio::time::sleep(Duration::from_millis(1400)).await;
    let post_off_traffic = drain_events(&ev_rx)
        .into_iter()
        .filter(|ev| matches!(ev, BackendEvent::Traffic(_)))
        .count();
    assert_eq!(
        post_off_traffic, 0,
        "disabling takeover while hidden must stop /traffic stream and hibernate"
    );

    cmd_tx.try_send(UiCommand::Quit).expect("quit");
    tokio::time::timeout(Duration::from_secs(6), actor)
        .await
        .expect("shutdown timeout")
        .expect("actor panic");
    net_cancel.cancel();
    let _ = sink_task.await;
}
