use super::*;

#[tokio::test]
async fn slow_core_download_allows_channel_change_and_rejects_stale_upgrade() {
    let temp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(temp.path().into());
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let mut settings = AppSettings {
        mixed_port: Port::try_new(listener.local_addr().unwrap().port()).unwrap(),
        ..Default::default()
    };
    let (emit, events) = test_emitter();
    let mut jobs = CoreUpdateJobs::default();
    let credentials = Arc::new(meowoo_platform::InMemoryCredentialStore::default());
    let start = UiCommand::StartCoreUpgrade {
        version: "0.31.0".into(),
        channel: UpdateChannel::Stable,
    };
    tokio::time::timeout(Duration::from_secs(3), async {
        dispatch_isolated(
            start.clone(),
            &dirs,
            &mut settings,
            &credentials,
            &mut jobs,
            &emit,
        )
        .await;
        let (_held, _) = listener.accept().await.unwrap();
        assert_eq!(jobs.downloads.len(), 1);
        assert!(
            !drain_events(&events)
                .iter()
                .any(|ev| matches!(ev, BackendEvent::Toast(_)))
        );
        dispatch_isolated(
            UiCommand::SetUpdateChannel(UpdateChannel::Alpha),
            &dirs,
            &mut settings,
            &credentials,
            &mut jobs,
            &emit,
        )
        .await;
        dispatch_isolated(start, &dirs, &mut settings, &credentials, &mut jobs, &emit).await;
    })
    .await
    .expect("download blocked the command handler");
    assert_eq!(settings.update_channel, UpdateChannel::Alpha);
    assert!(jobs.downloads.is_empty());
    assert!(
        drain_events(&events)
            .iter()
            .any(|ev| matches!(ev, BackendEvent::CoreStatus(CoreStatus::Running { .. })))
    );
}

#[tokio::test]
async fn core_upgrade_download_drives_core_machine_guards_and_recovers_if_old_core_exits() {
    let temp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(temp.path().into());
    dirs.ensure_layout().unwrap();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let settings = AppSettings {
        mixed_port: Port::try_new(listener.local_addr().unwrap().port()).unwrap(),
        ..Default::default()
    };
    let port = settings.mixed_port;
    let mode = OutboundMode::Rule;
    let mut machine = CoreMachine::new();
    let _ = step_supervision_running(&mut machine, "0.30.0".into(), Some(42), false);
    let (emit, events) = test_emitter();
    let (tx, _rx) = async_mpsc::channel(8);
    let service = Arc::new(SystemProxyService::new(
        meowoo_platform::InMemorySystemProxy::new(),
    ));
    let mut rt = BackendRuntime {
        dirs: dirs.clone(),
        store: CoreStore::new(dirs.clone(), None),
        sysproxy_coord: SysproxyCoordinator::new(service, SystemProxyState::Off),
        system_hosts_path: dirs.root.join("system-hosts.isolated"),
        system_hosts: SystemHostsSnapshot::default(),
        system_hosts_fingerprint: None,
        keychain: Arc::new(meowoo_platform::InMemoryCredentialStore::default()),
        settings,
        active_port: port,
        mode,
        machine,
        managed_core: None,
        pending_core: Default::default(),
        helper: isolated_helper(),
        client: None,
        streams: StreamSupervisor::new(),
        accounting: TrafficAccountingRuntime::load(dirs.traffic_ledger_json.clone(), unix_now()),
        delay_test: None,
        backoff_deadline: None,
        internal_tx: tx,
        app_updater: AppUpdateRuntime::new(&dirs, false, false, &emit),
        core_updates: CoreUpdateJobs::default(),
        subscriptions: SubscriptionJobs::default(),
        queries: QueryJobs::default(),
        shutdown: CancellationToken::new(),
        emit: Arc::clone(&emit),
    };

    rt.handle_command(UiCommand::StartCoreUpgrade {
        version: "0.31.0".into(),
        channel: UpdateChannel::Stable,
    })
    .await;
    let (_held, _) = listener.accept().await.unwrap();
    assert!(
        matches!(
            rt.machine.status,
            CoreStatus::Upgrading {
                stage: UpgradeStage::Downloading,
                ..
            }
        ),
        "StartCoreUpgrade must transition CoreMachine into Upgrading(Downloading), got {:?}",
        rt.machine.status
    );
    drain_events(&events);

    rt.handle_command(UiCommand::ToggleTun).await;
    let tun_events = drain_events(&events);
    assert!(
        tun_events.iter().any(|ev| matches!(
            ev,
            BackendEvent::Toast(t) if t.title.contains("升级或回滚进行中")
        )),
        "ToggleTun must be blocked during download: {tun_events:?}"
    );

    let next_port = pick_free_port();
    rt.handle_command(UiCommand::SetMixedPort(next_port)).await;
    let port_events = drain_events(&events);
    assert!(
        port_events.iter().any(|ev| matches!(
            ev,
            BackendEvent::Toast(t) if t.title.contains("等待内核运行")
        )),
        "SetMixedPort must be blocked during download: {port_events:?}"
    );

    let exit_fx = rt.machine.step(CoreEvent::ProcessExited {
        code: Some(137),
        reason: "killed during download".into(),
    });
    assert_eq!(exit_fx, vec![CoreEffect::DisconnectStreams]);

    rt.handle_command(UiCommand::SetUpdateChannel(UpdateChannel::Alpha))
        .await;
    assert!(
        matches!(rt.machine.status, CoreStatus::Backoff { attempt: 1, .. }),
        "aborting download after pre-swap ProcessExited must enter Backoff, got {:?}",
        rt.machine.status
    );
    assert!(
        rt.backoff_deadline.is_some(),
        "Backoff transition must schedule retry timer"
    );
}

#[tokio::test]
async fn pre_swap_core_download_preserves_live_streams_across_visibility_log_level_takeover_and_abort()
 {
    use meowoo_model::LogLevel;
    use tokio::net::TcpListener;

    let control_server = MockControlWsServer::spawn().await;

    async fn wait_for_traffic_frame(events: &mpsc::Receiver<BackendEvent>) {
        let dl = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < dl {
            if drain_events(events).into_iter().any(|ev| {
                matches!(ev, BackendEvent::Traffic(sample) if sample.up == 123 && sample.down == 456)
            }) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("timed out waiting for live /traffic frame");
    }

    let full_routes = [
        ("/traffic", 1),
        ("/memory", 1),
        ("/connections", 1),
        ("/logs", 1),
    ];

    let temp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(temp.path().into());
    dirs.ensure_layout().unwrap();
    let proxy_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let settings = AppSettings {
        mixed_port: Port::try_new(proxy_listener.local_addr().unwrap().port()).unwrap(),
        ..Default::default()
    };
    let port = settings.mixed_port;
    let mode = OutboundMode::Rule;
    let mut machine = CoreMachine::new();
    let _ = step_supervision_running(&mut machine, "0.30.0".into(), Some(42), false);
    let (emit, events) = test_emitter();
    let (tx, _rx) = async_mpsc::channel(8);
    let service = Arc::new(SystemProxyService::new(
        meowoo_platform::InMemorySystemProxy::new(),
    ));
    let coord = SysproxyCoordinator::new(service, SystemProxyState::Ours { port: port.get() });
    let client = Some(CoreClient::new(
        ControlEndpoint::Tcp(control_server.addr),
        Some("test-secret".into()),
    ));
    let mut streams = StreamSupervisor::new();
    streams.taking_over = true;
    streams.update(
        StreamChange::Reconcile,
        client.as_ref(),
        settings.log_level,
        &emit,
    );
    control_server.wait_for_routes(&full_routes).await;
    let mut rt = BackendRuntime {
        dirs: dirs.clone(),
        store: CoreStore::new(dirs.clone(), None),
        sysproxy_coord: coord,
        system_hosts_path: dirs.root.join("system-hosts.isolated"),
        system_hosts: SystemHostsSnapshot::default(),
        system_hosts_fingerprint: None,
        keychain: Arc::new(meowoo_platform::InMemoryCredentialStore::default()),
        settings,
        active_port: port,
        mode,
        machine,
        managed_core: None,
        pending_core: Default::default(),
        helper: isolated_helper(),
        client,
        streams,
        accounting: TrafficAccountingRuntime::load(dirs.traffic_ledger_json.clone(), unix_now()),
        delay_test: None,
        backoff_deadline: None,
        internal_tx: tx,
        app_updater: AppUpdateRuntime::new(&dirs, false, false, &emit),
        core_updates: CoreUpdateJobs::default(),
        subscriptions: SubscriptionJobs::default(),
        queries: QueryJobs::default(),
        shutdown: CancellationToken::new(),
        emit: Arc::clone(&emit),
    };

    macro_rules! send_cmd {
        ($cmd:expr) => {
            rt.handle_command($cmd).await
        };
    }

    macro_rules! finish_download {
        ($res:expr) => {
            rt.handle_core_upgrade_download_result($res).await
        };
    }

    send_cmd!(UiCommand::StartCoreUpgrade {
        version: "0.31.0".into(),
        channel: UpdateChannel::Stable,
    });
    let (_held, _) = proxy_listener.accept().await.unwrap();
    assert!(matches!(
        rt.machine.status,
        CoreStatus::Upgrading {
            stage: UpgradeStage::Downloading,
            ..
        }
    ));
    drain_events(&events);

    send_cmd!(UiCommand::SetUiVisibility {
        main_visible: false,
        popover_visible: false,
    });
    assert_eq!(
        rt.streams.active_profile(),
        StreamProfile::TrafficOnly,
        "closing window during pre-swap download while taking over must keep /traffic alive"
    );
    control_server.wait_for_routes(&[("/traffic", 1)]).await;
    wait_for_traffic_frame(&events).await;

    rt.sysproxy_coord.note_observed_state(SystemProxyState::Off);
    rt.sync_streams_taking_over();
    assert_eq!(rt.streams.active_profile(), StreamProfile::Hibernate);
    control_server.wait_for_routes(&[]).await;

    rt.sysproxy_coord
        .note_observed_state(SystemProxyState::Ours { port: port.get() });
    rt.sync_streams_taking_over();
    assert_eq!(rt.streams.active_profile(), StreamProfile::TrafficOnly);
    control_server.wait_for_routes(&[("/traffic", 1)]).await;

    send_cmd!(UiCommand::SetUiVisibility {
        main_visible: true,
        popover_visible: false,
    });
    assert_eq!(
        rt.streams.active_profile(),
        StreamProfile::Full,
        "reopening window during pre-swap download must restore full live streams"
    );
    control_server.wait_for_routes(&full_routes).await;

    send_cmd!(UiCommand::SetLogLevel(LogLevel::Debug));
    assert_eq!(
        rt.streams.active_profile(),
        StreamProfile::Full,
        "changing log level during pre-swap download must keep live streams connected"
    );
    control_server
        .wait_for_path("/logs?level=debug&format=structured")
        .await;

    send_cmd!(UiCommand::SetUpdateChannel(UpdateChannel::Alpha));
    assert!(
        rt.machine.status.is_running(),
        "canceling pre-swap download must restore Running, got {:?}",
        rt.machine.status
    );
    assert_eq!(rt.streams.active_profile(), StreamProfile::Full);
    control_server.wait_for_routes(&full_routes).await;

    send_cmd!(UiCommand::StartCoreUpgrade {
        version: "0.32.0".into(),
        channel: UpdateChannel::Alpha,
    });
    let (held_abort, _) = proxy_listener.accept().await.unwrap();
    send_cmd!(UiCommand::SetUiVisibility {
        main_visible: false,
        popover_visible: false,
    });
    assert_eq!(rt.streams.active_profile(), StreamProfile::TrafficOnly);
    control_server.wait_for_routes(&[("/traffic", 1)]).await;

    drop(held_abort);
    rt.core_updates.downloads.shutdown().await;
    finish_download!(Ok(Err("download timed out".into())));
    assert!(
        rt.machine.status.is_running(),
        "pre-swap UpgradeAborted with live core must restore Running, got {:?}",
        rt.machine.status
    );
    assert_eq!(
        rt.streams.active_profile(),
        StreamProfile::TrafficOnly,
        "UpgradeAborted while hidden with takeover active must keep /traffic connected"
    );
    control_server.wait_for_routes(&[("/traffic", 1)]).await;

    send_cmd!(UiCommand::StartCoreUpgrade {
        version: "0.33.0".into(),
        channel: UpdateChannel::Alpha,
    });
    let (held_exit, _) = proxy_listener.accept().await.unwrap();
    let exit_fx = rt.machine.step(CoreEvent::ProcessExited {
        code: Some(137),
        reason: "killed during download".into(),
    });
    assert!(!rt.machine.has_live_core());
    rt.execute_effects(exit_fx).await;
    assert_eq!(rt.streams.active_profile(), StreamProfile::Hibernate);
    control_server.wait_for_routes(&[]).await;

    send_cmd!(UiCommand::SetUiVisibility {
        main_visible: true,
        popover_visible: false,
    });
    assert_eq!(
        rt.streams.active_profile(),
        StreamProfile::Hibernate,
        "reopening window after pre-swap ProcessExited must not reconnect streams to dead core"
    );
    control_server.wait_for_routes(&[]).await;

    drop(held_exit);
    rt.core_updates.downloads.shutdown().await;
    finish_download!(Ok(Err("download timed out".into())));
    assert!(matches!(
        rt.machine.status,
        CoreStatus::Backoff { attempt: 1, .. }
    ));
    assert_eq!(rt.streams.active_profile(), StreamProfile::Hibernate);
    control_server.wait_for_routes(&[]).await;

    control_server.shutdown().await;
}

#[tokio::test]
async fn isolated_helper_upgrade_aborts_before_configuration_or_process_changes() {
    let (_temp, mut rt, events) = validated_runtime();
    rt.helper.policy = HelperEndpointPolicy::IsolatedOverride(rt.dirs.root.join("mock.sock"));
    rt.helper.service_state = HelperServiceState::Installed;
    rt.helper.core_pid = Some(4242);
    step_supervision_running_since(&mut rt.machine, "0.30.0".into(), Some(4242), true, 123);
    let original = rt.machine.status.clone();
    rt.machine.step(CoreEvent::UpgradeRequested {
        target_version: "0.31.0".into(),
    });
    let (tx, mut rx) = async_mpsc::channel(4);
    rt.internal_tx = tx;
    std::fs::write(&rt.dirs.config_yaml, "unchanged").unwrap();
    rt.run_upgrade_flow(PreparedCore {
        binary: rt.dirs.root.join("not-executable"),
        release: CoreRelease {
            channel: UpdateChannel::Stable,
            version: "0.31.0".into(),
            actual_version: CoreVersion::new(0, 31, 0),
            sha: "uncommitted".into(),
        },
    })
    .await;
    let receipt = rx.try_recv().unwrap();
    assert!(
        matches!(&receipt, CoreEvent::UpgradeAborted { reason } if reason.contains("隔离模式"))
    );
    assert!(rx.try_recv().is_err());
    rt.handle_core_event(receipt).await;
    assert_eq!(rt.machine.status, original);
    assert_eq!(
        std::fs::read_to_string(&rt.dirs.config_yaml).unwrap(),
        "unchanged"
    );
    assert_eq!(rt.helper.core_pid, Some(4242));
    assert!(rt.store.read_pointer().unwrap().is_none());
    let stages = events
        .try_iter()
        .filter_map(|ev| match ev {
            BackendEvent::CoreUpgradeStage(stage) => Some(stage),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(stages, [UpgradeStage::Validating]);
}

#[tokio::test]
async fn late_download_keeps_the_current_session_and_publishes_status_before_the_error() {
    let (_temp, mut rt, events) = validated_runtime();
    let original = rt.machine.status.clone();
    rt.core_updates.pending_upgrade_channel = Some(UpdateChannel::Stable);
    let (tx, mut rx) = async_mpsc::channel(4);
    rt.internal_tx = tx;
    let candidate = PreparedCore {
        binary: rt.dirs.root.join("stale"),
        release: CoreRelease {
            channel: rt.settings.update_channel,
            version: "0.34.0".into(),
            actual_version: CoreVersion::new(0, 34, 0),
            sha: "not-committed".into(),
        },
    };
    rt.handle_core_upgrade_download_result(Ok(Ok(candidate)))
        .await;
    assert_eq!(rt.machine.status, original);
    assert_eq!(rt.core_updates.pending_upgrade_channel, None);
    assert!(rx.try_recv().is_err());
    assert!(!rt.dirs.config_yaml.exists());
    assert!(matches!(drain_events(&events).as_slice(),
        [BackendEvent::CoreStatus(status), BackendEvent::Toast(notice)]
        if *status == original && notice.level == ToastLevel::Error && notice.title == "内核升级未执行"
    ));
}

#[tokio::test]
async fn invalid_candidate_keeps_the_old_config_and_never_crosses_the_swap_boundary() {
    let (_temp, mut rt, events) = validated_runtime();
    let (tx, mut rx) = async_mpsc::channel(4);
    rt.internal_tx = tx;
    step_supervision_running_since(&mut rt.machine, "0.30.0".into(), Some(77), false, 123);
    let original = rt.machine.status.clone();
    std::fs::write(&rt.dirs.config_yaml, "previous").unwrap();
    rt.machine.step(CoreEvent::UpgradeRequested {
        target_version: "0.34.0".into(),
    });
    rt.run_upgrade_flow(PreparedCore {
        binary: rt.dirs.root.join("absent-candidate"),
        release: CoreRelease {
            channel: rt.settings.update_channel,
            version: "0.34.0".into(),
            actual_version: CoreVersion::new(0, 34, 0),
            sha: "not-committed".into(),
        },
    })
    .await;
    let receipt = rx.try_recv().unwrap();
    assert!(
        matches!(&receipt, CoreEvent::UpgradeAborted {reason} if reason.contains("配置无法通过"))
    );
    assert!(rx.try_recv().is_err());
    assert_eq!(
        drain_events(&events),
        [BackendEvent::CoreUpgradeStage(UpgradeStage::Validating)]
    );
    rt.handle_core_event(receipt).await;
    assert_eq!(rt.machine.status, original);
    assert_eq!(
        std::fs::read_to_string(&rt.dirs.config_yaml).unwrap(),
        "previous"
    );
    assert!(!rt.dirs.root.join("config.candidate.yaml").exists());
    assert!(rt.store.read_pointer().unwrap().is_none());
}

#[tokio::test]
async fn spawn_failure_after_validation_requests_rollback_once_without_committing() {
    let (temp, mut rt, events) = validated_runtime();
    let binary = temp.path().join("validate");
    std::fs::write(
        &binary,
        "#!/bin/sh\ntest \"$1\" = -t && test -s \"$6\" && /bin/chmod 600 \"$0\"\n",
    )
    .unwrap();
    let (tx, mut rx) = async_mpsc::channel(4);
    rt.internal_tx = tx;
    rt.machine.step(CoreEvent::UpgradeRequested {
        target_version: "0.34.0".into(),
    });
    rt.run_upgrade_flow(PreparedCore {
        binary,
        release: CoreRelease {
            channel: rt.settings.update_channel,
            version: "0.34.0".into(),
            actual_version: CoreVersion::new(0, 34, 0),
            sha: "not-committed".into(),
        },
    })
    .await;
    assert!(matches!(rx.try_recv(), Ok(CoreEvent::UpgradeFailed { reason }) if !reason.is_empty()));
    assert!(rx.try_recv().is_err());
    assert_eq!(
        drain_events(&events),
        [
            BackendEvent::CoreUpgradeStage(UpgradeStage::Validating),
            BackendEvent::CoreUpgradeStage(UpgradeStage::Restarting),
        ]
    );
    assert!(rt.managed_core.is_none());
    assert!(rt.core_updates.pending_upgrade_channel.is_none());
    assert!(rt.store.read_pointer().unwrap().is_none());
    assert!(!rt.dirs.root.join("config.candidate.yaml").exists());
}
