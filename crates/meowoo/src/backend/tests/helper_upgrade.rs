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
        pending_core: Default::default(),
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
        queries: QueryJobs::default(),
        shutdown: CancellationToken::new(),
        emit: Arc::clone(&emit),
    };

    rt.helper.allow_installer_in_override = false;
    rt.handle_install_helper().await;
    rt.handle_uninstall_helper();
    assert!(matches!(drain_events(&ev_rx).as_slice(),
        [BackendEvent::Toast(install), BackendEvent::Toast(uninstall)]
        if install.title == "当前隔离模式已禁用宿主机特权助手安装"
        && uninstall.title == "当前隔离模式已禁用宿主机特权助手卸载"
    ));
    let previous = rt.machine.status.clone();
    rt.machine.step(CoreEvent::UpgradeRequested {
        target_version: "0.34.0".into(),
    });
    rt.handle_install_helper().await;
    rt.handle_uninstall_helper();
    rt.handle_toggle_tun().await;
    let blocked = drain_events(&ev_rx);
    assert_eq!(blocked.len(), 3);
    for (notice, action) in
        blocked
            .iter()
            .zip(["安装或修复特权助手", "卸载特权助手", "切换 TUN 模式"])
    {
        assert!(matches!(notice, BackendEvent::Toast(t)
            if t.title == "内核升级或回滚进行中"
            && t.summary.as_deref().is_some_and(|message| message.contains(action))));
    }
    assert!(!rt.helper.busy());
    assert!(rt.helper.tun_desired && rt.helper.tun_status.is_active());
    assert!(recorded_calls.lock().unwrap().is_empty());
    rt.machine.step(CoreEvent::UpgradeCanceled);
    assert_eq!(rt.machine.status, previous);
    rt.helper.allow_installer_in_override = true;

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
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(
        &staged_bin,
        "#!/bin/sh\ntest \"$1\" = -t && test \"$2\" = --no-external-plugins && test -s \"$6\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&staged_bin, std::fs::Permissions::from_mode(0o700)).unwrap();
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
    helper_cancel.helper_binary_override = Some(helper_bin.clone());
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
        pending_core: Default::default(),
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
        queries: QueryJobs::default(),
        shutdown: CancellationToken::new(),
        emit: Arc::clone(&emit),
    };

    let staged = || PreparedCore {
        release: CoreRelease {
            channel: UpdateChannel::Stable,
            version: "0.99.0".into(),
            actual_version: CoreVersion::new(0, 99, 0),
            sha: "deadbeef".into(),
        },
        binary: staged_bin.clone(),
    };
    let mut invalid = staged();
    invalid.binary = tmp.path().join("missing-candidate");
    rt.run_upgrade_flow(invalid).await;
    let rejected = internal_rx.try_recv().unwrap();
    assert!(
        matches!(&rejected, CoreEvent::UpgradeAborted {reason} if reason.contains("配置无法通过"))
    );
    assert!(captured_cancel.lock().unwrap().is_empty());
    assert_eq!(
        drain_events(&ev_rx),
        [BackendEvent::CoreUpgradeStage(UpgradeStage::Validating)]
    );
    rt.handle_core_event(rejected).await;
    assert_eq!(rt.machine.status.running_pid(), Some(42));
    assert!(!dirs.config_yaml.exists());
    drain_events(&ev_rx);
    rt.machine.step(CoreEvent::UpgradeRequested {
        target_version: "0.99.0".into(),
    });
    rt.run_upgrade_flow(staged()).await;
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
    rt.run_upgrade_flow(staged()).await;
    let failed = internal_rx.recv().await.unwrap();
    assert!(matches!(failed, CoreEvent::UpgradeFailed { .. }));
    rt.handle_core_event(failed).await;
    let restored = internal_rx.recv().await.unwrap();
    assert!(
        matches!(
            restored,
            CoreEvent::RollbackSucceeded(
                _,
                CoreSession {
                    pid: Some(4242),
                    under_helper: true,
                    ..
                }
            )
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
        .sample_interval(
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
    rt.run_upgrade_flow(staged()).await;
    assert!(started.elapsed() >= Duration::from_secs(2));
    {
        let mut state = server.state.lock().await;
        assert!(!state.timeout_next_probe);
        state.download_total = 900;
    }
    rt.accounting
        .sample_interval(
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
    helper_ok.helper_binary_override = Some(helper_bin.clone());
    helper_ok.tun_desired = true;
    helper_ok.tun_status = TunStatus::Running;
    rt.helper = helper_ok;

    rt.run_upgrade_flow(staged()).await;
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
            UpgradeStage::Validating,
            UpgradeStage::Authorizing,
            UpgradeStage::Restarting,
            UpgradeStage::HealthChecking
        ],
        "UI must see the stages live and in order: {ui_events:?}"
    );
    let ev = internal_rx.recv().await.expect("success event");
    assert!(matches!(
        ev,
        CoreEvent::UpgradeSucceeded(ref version, CoreSession {  pid: Some(4242), under_helper: true, .. }) if version == "0.99.0"
    ));
    {
        let reqs = captured_ok.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        assert_eq!(
            reqs[0].source_core_binary.as_deref(),
            Some(staged_bin.as_path())
        );
        assert_eq!(reqs[0].source_geodata_files, vec![mmdb]);
        assert_eq!(reqs[0].source_helper_binary, helper_bin);
        assert_eq!(reqs[0].allow_uid, current_effective_uid().unwrap());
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
    rt.run_upgrade_flow(PreparedCore {
        release: CoreRelease {
            channel: UpdateChannel::Alpha,
            version: "0.99.0-alpha+bad".into(),
            actual_version: "0.99.0-alpha+bad".parse().unwrap(),
            sha: "deadbeef".into(),
        },
        binary: staged_bin,
    })
    .await;
    assert_eq!(store.read_pointer().unwrap().unwrap().version, "0.99.0");
    let client = rt.client.as_ref().unwrap();
    let expected = CoreVersion::new(0, 99, 0);
    let original_mode = rt.mode;
    for (mode, tun) in [(OutboundMode::Rule, false), (OutboundMode::Global, true)] {
        rt.mode = mode;
        assert!(
            rt.verify_upgraded_core(client, tun, &expected)
                .await
                .is_err()
        );
    }
    rt.mode = original_mode;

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

#[tokio::test]
async fn install_mismatch_retains_desired_tun_but_uninstall_mismatch_reprobes_isolated_service() {
    let temp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(temp.path().into());
    let (emit, events) = test_emitter();
    let mut rt = isolated_runtime(&dirs, &AppSettings::default(), &Default::default(), &emit);
    let mismatch = || HelperOpError::VersionMismatch {
        installed: 1,
        expected: 2,
    };
    rt.helper.tun_desired = true;
    rt.helper.start(
        HelperAction::Install {
            enable_tun_after: true,
        },
        async move { Err(mismatch()) },
    );
    assert!(rt.helper.busy());
    let (action, result) = rt.helper.next().await;
    rt.handle_helper_async_msg(action, result).await;
    assert!(!rt.helper.busy());
    assert!(rt.helper.tun_desired);
    assert!(matches!(drain_events(&events).as_slice(), [
        BackendEvent::HelperService(HelperServiceState::VersionMismatch { installed: 1, expected: 2 }),
        BackendEvent::Tun(TunStatus::HelperVersionMismatch { installed: 1, expected: 2 }),
        BackendEvent::Toast(t),
    ] if t.title == "特权助手版本不匹配"));
    rt.helper
        .start(HelperAction::Uninstall, async move { Err(mismatch()) });
    assert!(rt.helper.busy());
    let (action, result) = rt.helper.next().await;
    rt.handle_helper_async_msg(action, result).await;
    assert!(!rt.helper.busy());
    assert!(!rt.helper.tun_desired);
    assert!(matches!(drain_events(&events).as_slice(), [
        BackendEvent::HelperService(HelperServiceState::NotInstalled),
        BackendEvent::Tun(TunStatus::Off),
        BackendEvent::Toast(t),
    ] if t.title == "卸载特权助手失败"));
}

#[tokio::test]
async fn cancelling_helper_receive_keeps_the_same_installation_and_delivers_one_receipt() {
    let mut helper = isolated_helper();
    let (send, wait) = tokio::sync::oneshot::channel();
    helper.start(
        HelperAction::Install {
            enable_tun_after: true,
        },
        async move {
            wait.await.unwrap();
            Err(HelperOpError::UserCanceled)
        },
    );
    tokio::select! {
        biased;
        _=helper.next()=>panic!("operation is pending"),
        _=std::future::ready(())=>{}
    }
    assert!(helper.busy());
    send.send(()).unwrap();
    assert!(matches!(
        helper.next().await,
        (
            HelperAction::Install {
                enable_tun_after: true
            },
            Err(HelperOpError::UserCanceled)
        )
    ));
    assert!(!helper.busy());
}

#[tokio::test]
async fn helper_task_panic_clears_busy_and_preserves_the_operation_in_the_error() {
    let mut helper = isolated_helper();
    helper.start(HelperAction::Uninstall, async {
        panic!("simulated uninstall failure")
    });
    assert!(
        matches!(helper.next().await,(HelperAction::Uninstall,Err(HelperOpError::Failed(message))) if message.starts_with("卸载任务异常中断: "))
    );
    assert!(!helper.busy());
}

#[cfg(unix)]
#[tokio::test]
async fn helper_takeover_never_announces_recovery_after_both_modes_failed() {
    let (temp, mut rt, events) = validated_runtime();
    let helper = RestartMockHelper::start(temp.path()).await;
    helper.fail_tun_apply_remaining.store(1, Ordering::Release);
    rt.helper.policy = HelperEndpointPolicy::IsolatedOverride(helper.socket.clone());
    let held = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    rt.active_port = Port::try_new(held.local_addr().unwrap().port()).unwrap();
    std::fs::create_dir(&rt.dirs.current_json).unwrap();
    rt.handle_command(UiCommand::ToggleTun).await;
    assert_eq!(
        helper
            .applied_calls
            .lock()
            .unwrap()
            .iter()
            .map(|call| call.2)
            .collect::<Vec<_>>(),
        [true, false]
    );
    assert!(matches!(rt.machine.status, CoreStatus::Backoff { .. }));
    assert!(rt.client.is_none() && rt.managed_core.is_none());
    assert!(!rt.helper.wants_tun());
    let notices: Vec<_> = events
        .try_iter()
        .filter_map(|ev| match ev {
            BackendEvent::Toast(notice) => Some(notice.title),
            _ => None,
        })
        .collect();
    assert_eq!(notices, ["切换至特权助手失败，普通内核未能恢复"]);
    helper.shutdown().await;
}

#[test]
fn activation_requires_a_running_core_matching_tun_and_a_control_endpoint() {
    use meowoo_helper_proto::{HelperStatus, PROTOCOL_VERSION};
    let status = HelperStatus {
        protocol_version: PROTOCOL_VERSION,
        core_running: true,
        core_version: Some("0.30.0".into()),
        core_pid: Some(42),
        tun_enabled: true,
        restart_count: 0,
        gave_up: false,
        control_socket_path: Some("isolated.sock".into()),
    };
    assert!(HelperActivation::confirmed(status.clone(), String::new(), true).is_ok());
    assert!(HelperActivation::confirmed(status.clone(), String::new(), false).is_err());
    for invalid in [
        HelperStatus {
            core_running: false,
            ..status.clone()
        },
        HelperStatus {
            control_socket_path: Some(String::new()),
            ..status.clone()
        },
        HelperStatus {
            control_socket_path: None,
            ..status
        },
    ] {
        assert!(HelperActivation::confirmed(invalid, String::new(), true).is_err());
    }
}

#[test]
fn installer_probe_preserves_isolation_and_requires_root_on_the_host_socket() {
    let mut helper = isolated_helper();
    assert!(helper.installation_probe().is_none());
    let host = meowoo_platform::helper::DEFAULT_HELPER_SOCKET_PATH;
    helper.policy = HelperEndpointPolicy::IsolatedOverride(host.into());
    assert_eq!(helper.installation_probe().unwrap().expected_peer_uid(), 0);
    helper.policy = HelperEndpointPolicy::IsolatedOverride("isolated.sock".into());
    assert_eq!(
        helper.installation_probe().unwrap().expected_peer_uid(),
        helper.client().unwrap().expected_peer_uid()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn failed_rebind_reconfirms_plain_old_port_after_tun_rollback_fails() {
    let (temp, mut rt, events) = validated_runtime();
    let server = RestartMockHelper::start(temp.path()).await;
    let old = pick_free_port();
    server
        .seed_running_core(old, OutboundMode::Rule, true)
        .await;
    let held = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let new = Port::try_new(held.local_addr().unwrap().port()).unwrap();
    rt.helper.policy = HelperEndpointPolicy::IsolatedOverride(server.socket.clone());
    rt.helper.probe().await;
    rt.settings.mixed_port = old;
    rt.active_port = old;
    step_supervision_running(&mut rt.machine, "0.30.5".into(), Some(4242), true);
    server.fail_tun_apply_remaining.store(1, Ordering::Release);
    let error = rt.restart_core_on_port(new, old).await.unwrap_err();
    assert!(error.contains("spawn_failed"), "{error}");
    assert_eq!(
        server
            .applied_calls
            .lock()
            .unwrap()
            .iter()
            .map(|(p, _, tun)| (*p, *tun))
            .collect::<Vec<_>>(),
        [
            (old.get(), false),
            (new.get(), false),
            (old.get(), false),
            (old.get(), true),
            (old.get(), false)
        ]
    );
    assert_eq!(rt.machine.status.running_pid(), Some(4242));
    assert!(!rt.helper.wants_tun());
    let cfg = rt.client.as_ref().unwrap().configs().await.unwrap();
    assert_eq!(cfg.mixed_port, old.get());
    assert!(!cfg.tun_enable);
    assert!(
        events
            .try_iter()
            .any(|ev| ev == BackendEvent::Tun(TunStatus::Off))
    );
    server.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn update_quit_only_claims_the_recorded_running_helper_pid() {
    let (temp, mut rt, _) = validated_runtime();
    let server = RestartMockHelper::start(temp.path()).await;
    let port = pick_free_port();
    server
        .seed_running_core(port, OutboundMode::Rule, true)
        .await;
    rt.helper.policy = HelperEndpointPolicy::IsolatedOverride(server.socket.clone());
    let session = serde_json::from_value::<UpdateSession>(serde_json::json!({
        "pid": 4242,
        "under_helper": true,
        "version": "0.30.5",
        "port": port,
        "started_at_unix": 7,
        "accounting": rt.accounting.checkpoint_for_update(unix_now()).unwrap()
    }))
    .unwrap();
    for (running, pid) in [(true, Some(4243)), (true, None), (false, Some(4242))] {
        {
            let mut state = server.state.lock().await;
            state.core_running = running;
            state.core_pid = pid;
        }
        assert!(!rt.confirm_update_owner_for_quit(Some(&session)).await);
        assert!(rt.helper.core_pid.is_none() && !rt.helper.wants_tun());
    }
    server.state.lock().await.core_running = true;
    assert!(rt.confirm_update_owner_for_quit(Some(&session)).await);
    assert_eq!(rt.helper.core_pid, Some(4242));
    assert!(rt.helper.tun_desired);
    assert_eq!(server.stop_calls.load(Ordering::Acquire), 0);
    server.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn isolated_tun_activation_distinguishes_missing_and_outdated_helpers() {
    use meowoo_helper_proto::{HelperResponse, PROTOCOL_VERSION, encode_response};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let (temp, mut rt, events) = validated_runtime();
    let path = temp.path().join("isolated.sock");
    rt.helper.policy = HelperEndpointPolicy::IsolatedOverride(path.clone());
    assert!(!rt.helper.can_run_installer());
    rt.handle_toggle_tun().await;
    assert!(!rt.helper.busy());
    assert_eq!(rt.helper.tun_status, TunStatus::Off);
    assert!(
        events
            .try_iter()
            .any(|event| matches!(event, BackendEvent::Toast(t)
        if t.title == "隔离测试特权助手未运行" && t.detail.is_some()))
    );

    let listener = tokio::net::UnixListener::bind(path).unwrap();
    let installed = PROTOCOL_VERSION + 1;
    let reply = HelperResponse::VersionMismatch {
        installed,
        expected: PROTOCOL_VERSION,
    };
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut line = String::new();
        BufReader::new(&mut socket)
            .read_line(&mut line)
            .await
            .unwrap();
        assert_eq!(
            meowoo_helper_proto::decode_request(line.as_bytes()).unwrap(),
            meowoo_helper_proto::HelperRequest::Ping
        );
        socket
            .write_all(&encode_response(&reply).unwrap())
            .await
            .unwrap();
    });
    rt.handle_toggle_tun().await;
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
    assert!(!rt.helper.busy());
    assert_eq!(
        rt.helper.service_state,
        HelperServiceState::VersionMismatch {
            installed,
            expected: PROTOCOL_VERSION
        }
    );
    assert_eq!(
        rt.helper.tun_status,
        TunStatus::HelperVersionMismatch {
            installed,
            expected: PROTOCOL_VERSION
        }
    );
    assert!(
        events
            .try_iter()
            .any(|event| matches!(event, BackendEvent::Toast(t)
        if t.title == "特权助手协议版本不匹配" && t.level == ToastLevel::Error))
    );
    assert!(!rt.machine.status.is_under_helper());
}

#[cfg(unix)]
#[tokio::test]
async fn shutdown_during_tun_backoff_leaves_the_warmed_plain_core_untouched() {
    let (temp, mut rt, events) = validated_runtime();
    let helper = RestartMockHelper::start(temp.path()).await;
    helper.fail_tun_apply_remaining.store(1, Ordering::Release);
    rt.helper.policy = HelperEndpointPolicy::IsolatedOverride(helper.socket.clone());
    rt.helper.service_state = HelperServiceState::Installed;
    rt.helper.tun_desired = true;
    rt.active_port = pick_free_port();
    rt.shutdown.cancel();

    let error = rt.prepare_and_spawn_core().await.unwrap_err();
    assert!(error.to_string().contains("shutting_down"), "{error}");
    assert_eq!(
        *helper.applied_calls.lock().unwrap(),
        [
            (rt.active_port.get(), "rule".to_string(), false),
            (rt.active_port.get(), "rule".to_string(), true),
        ]
    );
    assert_eq!(rt.helper.core_pid, Some(4242));
    assert!(rt.helper.tun_desired && !rt.helper.tun_status.is_active());
    assert_eq!(
        std::fs::read_to_string(&rt.dirs.config_yaml).unwrap(),
        rt.render_active(None, false).unwrap()
    );
    assert!(drain_events(&events).is_empty());
    helper.shutdown().await;
}

#[tokio::test]
async fn uninstall_receipt_clears_helper_before_a_failed_user_restart_enters_backoff() {
    let (_temp, mut rt, events) = validated_runtime();
    rt.active_port = pick_free_port();
    rt.helper.service_state = HelperServiceState::Installed;
    rt.helper.core_pid = Some(4242);
    rt.helper.tun_desired = true;
    rt.helper.tun_status = TunStatus::Running;
    step_supervision_running(&mut rt.machine, "0.30.0".into(), Some(4242), true);
    std::fs::write(&rt.dirs.control_sock, "stale").unwrap();
    std::fs::create_dir(&rt.dirs.config_yaml).unwrap();

    rt.handle_helper_async_msg(HelperAction::Uninstall, Ok(()))
        .await;

    assert!(matches!(drain_events(&events).as_slice(), [
        BackendEvent::HelperService(HelperServiceState::NotInstalled),
        BackendEvent::Tun(TunStatus::Off),
        BackendEvent::CoreStatus(CoreStatus::Backoff { attempt: 1, reason, .. })
    ] if reason.starts_with("迁回普通内核失败")));
    assert!(!rt.dirs.control_sock.exists());
    assert!(rt.backoff_deadline.is_some());
    assert!(rt.helper.core_pid.is_none() && !rt.helper.wants_tun());
    assert!(rt.client.is_none() && rt.managed_core.is_none());
}
