use super::*;

#[cfg(unix)]
#[tokio::test]
async fn helper_tun_port_change_orchestrates_three_steps_retries_and_degrades_cleanly() {
    use meowoo_helper_proto::{
        HelperRequest, HelperResponse, HelperStatus, PROTOCOL_VERSION, decode_request,
        encode_response,
    };
    use meowoo_platform::InMemoryCredentialStore;
    use meowoo_platform::helper::{HelperInstallError, HelperInstallRequest};
    use std::sync::atomic::AtomicU32;
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

    struct NoopInstaller;
    impl HelperServiceInstaller for NoopInstaller {
        fn install(&self, _req: &HelperInstallRequest) -> Result<(), HelperInstallError> {
            Ok(())
        }
        fn uninstall(&self, _helper_bin: Option<&Path>) -> Result<(), HelperInstallError> {
            Ok(())
        }
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().join("app"));
    dirs.ensure_layout().expect("layout");
    let helper_sock = tmp.path().join("mock-helper.sock");

    let recorded_calls: Arc<Mutex<Vec<(u16, bool)>>> = Arc::new(Mutex::new(Vec::new()));
    let fail_tun_enable_remaining = Arc::new(AtomicU32::new(0));
    let port_failures = Arc::new(AtomicU32::new(0));
    let port_errors = Arc::clone(&port_failures);
    let api_path = tmp.path().join("api.sock").to_string_lossy().into_owned();
    let server_cancel = CancellationToken::new();

    let listener = tokio::net::UnixListener::bind(&helper_sock).expect("bind mock helper sock");
    let srv_calls = Arc::clone(&recorded_calls);
    let srv_fails = Arc::clone(&fail_tun_enable_remaining);
    let srv_cancel = server_cancel.clone();
    let server_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = srv_cancel.cancelled() => break,
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { continue };
                    let calls = Arc::clone(&srv_calls);
                    let fails = Arc::clone(&srv_fails);
                    let rebind_errors = Arc::clone(&port_errors);
                    let control_path = api_path.clone();
                    tokio::spawn(async move {
                        let (r, mut w) = stream.into_split();
                        let mut reader = BufReader::new(r);
                        let mut line = String::new();
                        if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                            return;
                        }
                        let resp = match decode_request(line.as_bytes()) {
                            Ok(HelperRequest::ApplyCore {
                                config_yaml,
                                tun_enabled,
                            }) => {
                                let parsed: serde_json::Value =
                                    serde_saphyr::from_str(&config_yaml)
                                        .expect("valid yaml in ApplyCore");
                                let port = parsed
                                    .get("mixed-port")
                                    .and_then(serde_json::Value::as_u64)
                                    .and_then(|p| u16::try_from(p).ok())
                                    .expect("mixed-port in yaml");
                                calls.lock().unwrap().push((port, tun_enabled));

                                if rebind_errors.try_update(Ordering::AcqRel, Ordering::Acquire, |left| left.checked_sub(1)).is_ok() {
                                    HelperResponse::Error {code:"spawn_failed".into(), message:"simulated port failure".into()}
                                } else if tun_enabled
                                    && fails
                                        .try_update(
                                            Ordering::AcqRel,
                                            Ordering::Acquire,
                                            |cur| cur.checked_sub(1),
                                        )
                                        .is_ok()
                                {
                                    HelperResponse::Error {
                                        code: "tun_apply_failed".into(),
                                        message: "simulated utun teardown race".into(),
                                    }
                                } else {
                                    HelperResponse::Ok {
                                        status: HelperStatus {
                                            protocol_version: PROTOCOL_VERSION,
                                            core_running: true,
                                            core_version: Some("0.30.0".into()),
                                            core_pid: Some(4242),
                                            tun_enabled,
                                            restart_count: 0,
                                            gave_up: false,
                                            control_socket_path: Some(control_path),
                                        },
                                    }
                                }
                            }
                            _ => HelperResponse::Error {
                                code: "unexpected".into(),
                                message: "unexpected helper request".into(),
                            },
                        };
                        let bytes = encode_response(&resp).expect("encode helper response");
                        let _ = w.write_all(&bytes).await;
                        let _ = w.shutdown().await;
                    });
                }
            }
        }
    });

    let port_a = pick_free_port();
    let port_b = pick_free_port();
    let port_c = pick_free_port();
    let port_d = pick_free_port();

    let (emit, ev_rx) = test_emitter();
    let store = CoreStore::new(dirs.clone(), None);
    let init_snap = OsProxySnapshot {
        http: ProxyEndpoint {
            enabled: true,
            host: "127.0.0.1".into(),
            port: port_a.get(),
        },
        https: ProxyEndpoint {
            enabled: true,
            host: "127.0.0.1".into(),
            port: port_a.get(),
        },
        socks: ProxyEndpoint {
            enabled: true,
            host: "127.0.0.1".into(),
            port: port_a.get(),
        },
        ..OsProxySnapshot::default()
    };
    let sysproxy = Arc::new(SystemProxyService::new(MockSystemProxy::new(
        init_snap,
        vec![],
    )));
    let sysproxy_coord = SysproxyCoordinator::new(
        Arc::clone(&sysproxy),
        SystemProxyState::Ours { port: port_a.get() },
    );
    let settings = AppSettings {
        mixed_port: port_a,
        ..AppSettings::default()
    };
    let mut machine = CoreMachine::new();
    let _ = step_supervision_running(&mut machine, "0.30.0".into(), Some(4242), true);
    let mut helper = HelperBridge::new(
        HelperEndpointPolicy::IsolatedOverride(helper_sock.clone()),
        Arc::new(NoopInstaller),
        true,
    );
    helper.service_state = HelperServiceState::Installed;
    helper.tun_desired = true;
    helper.tun_status = TunStatus::Running;
    helper.core_pid = Some(4242);
    let (internal_tx, _internal_rx) = async_mpsc::channel(8);
    let mut rt = BackendRuntime {
        dirs: dirs.clone(),
        store,
        sysproxy_coord,
        system_hosts_path: dirs.root.join("system-hosts.isolated"),
        system_hosts: SystemHostsSnapshot::default(),
        system_hosts_fingerprint: None,
        keychain: Arc::new(InMemoryCredentialStore::default()),
        settings,
        active_port: port_a,
        mode: OutboundMode::Rule,
        machine,
        managed_core: None,
        pending_under_helper: false,
        pending_core_version: None,
        helper,
        client: None,
        streams: StreamSupervisor::new(),
        accounting: TrafficAccountingRuntime::load(
            dirs.root.join("traffic-ledger.json"),
            unix_now(),
        ),
        delay_test: None,
        backoff_deadline: None,
        internal_tx,
        app_updater: AppUpdateRuntime::new(&dirs, false, false, &emit),
        core_updates: CoreUpdateJobs::default(),
        subscriptions: SubscriptionJobs::default(),
        rule_provider_refresh: None,
        shutdown: CancellationToken::new(),
        emit: Arc::clone(&emit),
    };

    // Scenario 1: Happy path 3-step sequence: (old, false) -> (new, false) -> (new, true).
    rt.handle_command(UiCommand::SetMixedPort(port_b)).await;
    drive_coord_until_idle(&mut rt.sysproxy_coord, &emit).await;

    assert_eq!(
        *recorded_calls.lock().unwrap(),
        vec![
            (port_a.get(), false),
            (port_b.get(), false),
            (port_b.get(), true),
        ]
    );
    assert_eq!(rt.active_port, port_b);
    assert_eq!(rt.settings.mixed_port, port_b);
    assert!(rt.helper.tun_desired);
    assert_eq!(rt.helper.tun_status, TunStatus::Running);
    let evs1 = drain_events(&ev_rx);
    assert!(evs1.iter().any(|ev| matches!(
        ev,
        BackendEvent::SystemProxy(SystemProxyState::Ours { port }) if *port == port_b.get()
    )));
    assert!(evs1.iter().any(|ev| matches!(
        ev,
        BackendEvent::Toast(t)
            if t.level == ToastLevel::Success
                && t.title.contains(&port_b.get().to_string())
    )));

    // Scenario 2: Step 3 fails once with tun_apply_failed, succeeds on retry.
    recorded_calls.lock().unwrap().clear();
    fail_tun_enable_remaining.store(1, Ordering::Release);
    rt.handle_command(UiCommand::SetMixedPort(port_c)).await;
    drive_coord_until_idle(&mut rt.sysproxy_coord, &emit).await;

    assert_eq!(
        *recorded_calls.lock().unwrap(),
        vec![
            (port_b.get(), false),
            (port_c.get(), false),
            (port_c.get(), true),
            (port_c.get(), true),
        ]
    );
    assert_eq!(rt.active_port, port_c);
    assert_eq!(rt.settings.mixed_port, port_c);
    assert!(rt.helper.tun_desired);
    assert_eq!(rt.helper.tun_status, TunStatus::Running);
    let evs2 = drain_events(&ev_rx);
    assert!(evs2.iter().any(|ev| matches!(
        ev,
        BackendEvent::SystemProxy(SystemProxyState::Ours { port }) if *port == port_c.get()
    )));

    // Scenario 3: Step 3 fails permanently -> keep new port, degrade TUN to Off, sysproxy
    // follows new port, and emit degradation toast without conflicting success toast.
    recorded_calls.lock().unwrap().clear();
    fail_tun_enable_remaining.store(10, Ordering::Release);
    rt.handle_command(UiCommand::SetMixedPort(port_d)).await;
    drive_coord_until_idle(&mut rt.sysproxy_coord, &emit).await;

    assert_eq!(
        *recorded_calls.lock().unwrap(),
        vec![
            (port_c.get(), false),
            (port_d.get(), false),
            (port_d.get(), true),
            (port_d.get(), true),
        ]
    );
    assert_eq!(
        rt.active_port, port_d,
        "new port must be kept when TUN restore fails"
    );
    assert_eq!(rt.settings.mixed_port, port_d);
    assert!(!rt.helper.tun_desired);
    assert_eq!(rt.helper.tun_status, TunStatus::Off);
    let evs3 = drain_events(&ev_rx);
    assert!(
        evs3.iter()
            .any(|ev| matches!(ev, BackendEvent::Tun(TunStatus::Off)))
    );
    assert!(evs3.iter().any(|ev| matches!(
        ev,
        BackendEvent::SystemProxy(SystemProxyState::Ours { port }) if *port == port_d.get()
    )));
    assert!(evs3.iter().any(|ev| matches!(
        ev,
        BackendEvent::Toast(t)
            if t.level == ToastLevel::Error
                && t.title.contains("代理端口已切换，但恢复 TUN 模式失败")
    )));
    assert!(
        !evs3.iter().any(|ev| matches!(
            ev,
            BackendEvent::Toast(t) if t.level == ToastLevel::Success
        )),
        "must not emit conflicting success toast when TUN degraded"
    );

    for failures in [1, 2] {
        port_failures.store(failures, Ordering::Release);
        recorded_calls.lock().unwrap().clear();
        let target = pick_free_port();
        rt.handle_command(UiCommand::SetMixedPort(target)).await;
        assert_eq!(
            *recorded_calls.lock().unwrap(),
            vec![(target.get(), false), (port_d.get(), false)]
        );
        assert_eq!(rt.active_port, port_d);
        if failures == 1 {
            assert!(rt.machine.status.is_running() && rt.client.is_some());
            assert_eq!(rt.machine.status.running_pid(), rt.helper.core_pid);
            assert!(rt.sysproxy_coord.known_state().is_ours());
        } else {
            assert!(matches!(rt.machine.status, CoreStatus::Backoff { .. }));
            assert!(rt.client.is_none() && rt.backoff_deadline.is_some());
            assert_eq!(rt.sysproxy_coord.known_state(), &SystemProxyState::Off);
        }
    }

    server_cancel.cancel();
    let _ = server_task.await;
}

#[cfg(unix)]
#[tokio::test]
async fn helper_upgrade_sync_passes_staged_core_and_geodata_and_preserves_tun() {
    use meowoo_platform::helper::{HelperInstallError, HelperInstallRequest};

    struct RecordingInstaller {
        captured: Arc<Mutex<Vec<HelperInstallRequest>>>,
        result: fn() -> Result<(), HelperInstallError>,
    }
    impl HelperServiceInstaller for RecordingInstaller {
        fn install(&self, req: &HelperInstallRequest) -> Result<(), HelperInstallError> {
            self.captured.lock().unwrap().push(req.clone());
            (self.result)()
        }
        fn uninstall(&self, _log: Option<&Path>) -> Result<(), HelperInstallError> {
            Ok(())
        }
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().join("app"));
    dirs.ensure_layout().expect("layout");
    let mmdb = dirs.home_dir.join("Country.mmdb");
    std::fs::write(&mmdb, b"mmdb-seed").expect("write Country.mmdb");
    let staged_bin = dirs.cores_dir.join("0.99.0").join("meow");
    std::fs::create_dir_all(staged_bin.parent().unwrap()).expect("create cores dir");
    std::fs::write(&staged_bin, b"staged-core").expect("write staged core");
    let helper_bin = tmp.path().join("meowoo-helper");
    std::fs::write(&helper_bin, b"helper-bin").expect("write helper bin");

    let server = RestartMockHelper::start_with_version(tmp.path(), "0.99.0").await;
    let helper_sock = server.socket.clone();

    let (emit, ev_rx) = test_emitter();
    let store = CoreStore::new(dirs.clone(), None);
    let settings = AppSettings {
        mixed_port: pick_free_port(),
        ..AppSettings::default()
    };

    // 1. User cancels admin authorization -> aborts cleanly without touching current.json or applying core.
    let captured_cancel = Arc::new(Mutex::new(Vec::new()));
    let cancel_installer = Arc::new(RecordingInstaller {
        captured: Arc::clone(&captured_cancel),
        result: || Err(HelperInstallError::UserCanceled),
    });
    let mut helper_cancel = HelperBridge::new(
        HelperEndpointPolicy::IsolatedOverride(helper_sock.clone()),
        cancel_installer,
        true,
    );
    helper_cancel.service_state = HelperServiceState::Installed;
    helper_cancel.tun_desired = true;
    helper_cancel.tun_status = TunStatus::Running;
    let mut machine = CoreMachine::new();
    let _ = step_supervision_running(&mut machine, "0.30.0".into(), Some(42), true);
    let _ = machine.step(CoreEvent::UpgradeRequested {
        target_version: "0.99.0".into(),
    });
    let (internal_tx, mut internal_rx) = async_mpsc::channel(8);
    let mut rt = BackendRuntime {
        dirs: dirs.clone(),
        store: store.clone(),
        sysproxy_coord: SysproxyCoordinator::new(
            Arc::new(SystemProxyService::new(
                meowoo_platform::InMemorySystemProxy::new(),
            )),
            SystemProxyState::Off,
        ),
        system_hosts_path: dirs.root.join("system-hosts.isolated"),
        system_hosts: SystemHostsSnapshot::default(),
        system_hosts_fingerprint: None,
        keychain: Arc::new(meowoo_platform::InMemoryCredentialStore::default()),
        settings: settings.clone(),
        active_port: settings.mixed_port,
        mode: OutboundMode::Rule,
        machine,
        managed_core: None,
        pending_under_helper: false,
        pending_core_version: None,
        helper: helper_cancel,
        client: None,
        streams: StreamSupervisor::new(),
        accounting: TrafficAccountingRuntime::load(dirs.traffic_ledger_json.clone(), unix_now()),
        delay_test: None,
        backoff_deadline: None,
        internal_tx,
        app_updater: AppUpdateRuntime::new(&dirs, false, false, &emit),
        core_updates: CoreUpdateJobs::default(),
        subscriptions: SubscriptionJobs::default(),
        rule_provider_refresh: None,
        shutdown: CancellationToken::new(),
        emit: Arc::clone(&emit),
    };

    let runtime_yaml =
        meowoo_core_manager::build_runtime_config(&settings, OutboundMode::Rule, true, None)
            .unwrap();
    let sync_request = || HelperCoreSyncRequest {
        channel: UpdateChannel::Stable,
        version: "0.99.0".into(),
        actual_version: CoreVersion::new(0, 99, 0),
        expected_sha: "deadbeef".into(),
        staged_bin: staged_bin.clone(),
        runtime_yaml: runtime_yaml.clone(),
        profile: None,
        source_helper_binary: helper_bin.clone(),
        socket_path: helper_sock.clone(),
        allow_uid: 501,
    };
    rt.sync_verified_core_to_helper(&settings, sync_request())
        .await;
    let ev = internal_rx.recv().await.expect("cancel event");
    assert_eq!(ev, CoreEvent::UpgradeCanceled);
    rt.handle_core_event(ev).await;
    assert_eq!(rt.machine.status.running_pid(), Some(42));
    let events = drain_events(&ev_rx);
    assert!(events.contains(&BackendEvent::CoreUpgradeStage(UpgradeStage::Authorizing)));
    assert!(!events.iter().any(|e| matches!(
        e,
        BackendEvent::Toast(_)
            | BackendEvent::CoreUpgradeStage(
                UpgradeStage::Restarting | UpgradeStage::HealthChecking
            )
    )));
    assert!(server.applied_calls.lock().unwrap().is_empty());
    assert!(store.read_pointer().unwrap().is_none());
    let _ = rt.machine.step(CoreEvent::UpgradeRequested {
        target_version: "0.99.0".into(),
    });

    rt.helper.installer = Arc::new(RecordingInstaller {
        captured: captured_cancel,
        result: || {
            Err(HelperInstallError::Io(std::io::Error::other(
                "bootstrap failed",
            )))
        },
    });
    rt.sync_verified_core_to_helper(&settings, sync_request())
        .await;
    let failed = internal_rx.recv().await.unwrap();
    assert!(matches!(failed, CoreEvent::UpgradeFailed { .. }));
    rt.handle_core_event(failed).await;
    let restored = internal_rx.recv().await.unwrap();
    assert!(
        matches!(
            restored,
            CoreEvent::RollbackSucceeded {
                pid: Some(4242),
                under_helper: true,
                ..
            }
        ),
        "installer already restored the files, avoid a second rollback: {restored:?}"
    );
    assert_eq!(server.rollback_calls.load(Ordering::Acquire), 0);
    rt.handle_core_event(restored).await;
    assert!(server.state.lock().await.tun_enabled);
    assert!(store.read_pointer().unwrap().is_none());
    server.applied_calls.lock().unwrap().clear();
    drain_events(&ev_rx);
    let live_pid = Some(std::process::id());
    rt.helper.core_pid = live_pid;
    {
        let mut state = server.state.lock().await;
        state.core_pid = live_pid;
        state.timeout_next_probe = true;
        state.download_total = 550;
    }
    rt.accounting
        .sample_from_client(
            rt.client.as_ref().unwrap(),
            OutboundMode::Global,
            &settings,
            unix_now(),
            ACCOUNTING_RPC_TIMEOUT,
        )
        .await;
    let before = rt
        .accounting
        .next_summary_to_emit(true, true, unix_now(), &settings)
        .unwrap();
    assert_eq!(before.today.total_down(), 550);
    let _ = rt.machine.step(CoreEvent::UpgradeRequested {
        target_version: "0.99.0".into(),
    });
    let started = tokio::time::Instant::now();
    rt.sync_verified_core_to_helper(&settings, sync_request())
        .await;
    assert!(started.elapsed() >= Duration::from_secs(2));
    {
        let mut state = server.state.lock().await;
        assert!(!state.timeout_next_probe);
        state.download_total = 900;
    }
    rt.accounting
        .sample_from_client(
            rt.client.as_ref().unwrap(),
            OutboundMode::Global,
            &settings,
            unix_now(),
            ACCOUNTING_RPC_TIMEOUT,
        )
        .await;
    let after = rt
        .accounting
        .next_summary_to_emit(true, true, unix_now(), &settings)
        .unwrap();
    assert_eq!(after.today.total_down(), 900);
    let aborted = internal_rx.recv().await.unwrap();
    assert!(matches!(aborted, CoreEvent::UpgradeAborted { .. }));
    rt.handle_core_event(aborted).await;
    assert!(server.applied_calls.lock().unwrap().is_empty());
    let aborted_events = drain_events(&ev_rx);
    assert!(aborted_events.contains(&BackendEvent::CoreUpgradeStage(UpgradeStage::Authorizing)));
    assert!(!aborted_events.contains(&BackendEvent::CoreUpgradeStage(UpgradeStage::Restarting)));

    server.state.lock().await.core_pid = Some(4242);
    let _ = rt.machine.step(CoreEvent::UpgradeRequested {
        target_version: "0.99.0".into(),
    });

    // 2. Authorized sync -> passes staged_bin + Country.mmdb, preserves TUN, commits pointer, emits UpgradeSucceeded.
    let captured_ok = Arc::new(Mutex::new(Vec::new()));
    let ok_installer = Arc::new(RecordingInstaller {
        captured: Arc::clone(&captured_ok),
        result: || Ok(()),
    });
    let mut helper_ok = HelperBridge::new(
        HelperEndpointPolicy::IsolatedOverride(helper_sock.clone()),
        ok_installer,
        true,
    );
    helper_ok.service_state = HelperServiceState::Installed;
    helper_ok.tun_desired = true;
    helper_ok.tun_status = TunStatus::Running;
    rt.helper = helper_ok;

    rt.sync_verified_core_to_helper(&settings, sync_request())
        .await;
    assert!(
        !rt.machine.has_live_core(),
        "post-swap helper sync must transition CoreMachine out of live pre-swap stages before terminal event drains"
    );

    // Authorized sync reports the switch and health-check stages straight to the UI (they must
    // not be queued on the actor loop, which is still awaiting this flow), then commits the
    // terminal event on the internal channel.
    let ui_events = drain_events(&ev_rx);
    let stages: Vec<UpgradeStage> = ui_events
        .iter()
        .filter_map(|e| match e {
            BackendEvent::CoreUpgradeStage(stage) => Some(*stage),
            _ => None,
        })
        .collect();
    assert_eq!(
        stages,
        vec![
            UpgradeStage::Authorizing,
            UpgradeStage::Restarting,
            UpgradeStage::HealthChecking
        ],
        "UI must see the stages live and in order: {ui_events:?}"
    );
    let ev = internal_rx.recv().await.expect("success event");
    assert!(matches!(
        ev,
        CoreEvent::UpgradeSucceeded {
            ref version,
            pid: Some(4242),
            under_helper: true,
            ..
        } if version == "0.99.0"
    ));
    {
        let reqs = captured_ok.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        assert_eq!(
            reqs[0].source_core_binary.as_deref(),
            Some(staged_bin.as_path())
        );
        assert_eq!(reqs[0].source_geodata_files, vec![mmdb]);
    }
    assert_eq!(
        *server.applied_calls.lock().unwrap(),
        vec![(settings.mixed_port.get(), "rule".into(), true)]
    );
    assert_eq!(
        store.read_pointer().unwrap().map(|p| p.version),
        Some("0.99.0".to_string())
    );

    rt.rollback_pending_helper_core().await.unwrap();
    assert_eq!(server.rollback_calls.load(Ordering::Acquire), 0);
    rt.handle_core_event(ev).await;
    rt.helper.core_pid = live_pid;
    server.state.lock().await.core_pid = live_pid;
    let _ = rt.machine.step(CoreEvent::UpgradeRequested {
        target_version: "0.99.0-alpha+bad".into(),
    });
    rt.sync_verified_core_to_helper(
        &settings,
        HelperCoreSyncRequest {
            channel: UpdateChannel::Alpha,
            version: "0.99.0-alpha+bad".into(),
            actual_version: "0.99.0-alpha+bad".parse().unwrap(),
            expected_sha: "deadbeef".into(),
            staged_bin,
            runtime_yaml,
            profile: None,
            source_helper_binary: tmp.path().join("meowoo-helper"),
            socket_path: server.socket.clone(),
            allow_uid: 501,
        },
    )
    .await;
    assert_eq!(store.read_pointer().unwrap().unwrap().version, "0.99.0");
    let client = rt.client.as_ref().unwrap();
    let expected = CoreVersion::new(0, 99, 0);
    for (mode, tun) in [(OutboundMode::Rule, false), (OutboundMode::Global, true)] {
        assert!(
            verify_upgraded_core(client, &settings, mode, tun, &expected)
                .await
                .is_err()
        );
    }

    let endpoint = std::mem::replace(
        &mut rt.helper.policy,
        HelperEndpointPolicy::DisabledForIsolation {
            reason: "helper temporarily unavailable",
        },
    );
    assert!(rt.rollback_pending_helper_core().await.is_err());
    rt.helper.policy = endpoint;
    rt.shutdown.cancel();
    rt.teardown_core_and_proxy().await;
    assert_eq!(server.rollback_calls.load(Ordering::Acquire), 1);
    assert!(matches!(
        internal_rx.recv().await,
        Some(CoreEvent::UpgradeFailed { reason }) if reason.contains("版本不匹配")
    ));

    server.shutdown().await;
}
