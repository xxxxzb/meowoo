use super::*;
use meowoo_model::LogLevel;
use meowoo_platform::{InMemoryCredentialStore, InMemorySystemProxy};

#[tokio::test]
async fn deferred_restore_accepts_explicit_enable_then_cancel_before_retry() {
    let service = Arc::new(SystemProxyService::new(InMemorySystemProxy::new()));
    let mut coordinator = SysproxyCoordinator::new(Arc::clone(&service), SystemProxyState::Off);
    let (emit, _events) = test_emitter();
    coordinator.restore_when_ready = true;
    assert!(coordinator.toggle_for_core(false, 17890, &emit));
    assert!(!coordinator.is_busy());
    assert!(!coordinator.toggle_for_core(false, 17890, &emit));
    let mut machine = CoreMachine::new();
    step_supervision_running(&mut machine, "0.30.0".into(), Some(1), false);
    coordinator
        .reconcile_core(&machine.status, 17890, &emit)
        .await;
    assert!(!coordinator.is_busy());
    assert_eq!(service.inspect(17890).unwrap(), SystemProxyState::Off);
}

#[tokio::test]
async fn superseded_subscription_edits_keep_one_receipt_per_id_even_after_download() {
    let mut jobs = SubscriptionJobs::default();
    let (emit, events) = test_emitter();
    let edit = |id: &str| SubscriptionRequest::Edit(id.into());
    let finished = || async {
        Download::Profile {
            name: "ignored".into(),
            url: String::new(),
            result: Err(meowoo_core_manager::ConfigGenError::NotAMapping),
        }
    };
    jobs.start(edit("a"), finished());
    let ready = jobs.tasks.join_next_with_id().await.unwrap();
    jobs.start(edit("b"), finished());
    jobs.cancel_edit("a", &emit);
    jobs.cancel_edit("a", &emit);
    assert!(jobs.complete(ready, &emit).is_none());
    assert!(
        matches!(events.try_recv(), Ok(BackendEvent::SubscriptionEditFinished{id,ok:false,error:Some(message)}) if id=="a" && message=="编辑已取消")
    );
    assert!(events.try_recv().is_err());
    let b = jobs.tasks.join_next_with_id().await.unwrap();
    assert!(jobs.complete(b, &emit).is_some());
    assert!(events.try_recv().is_err());
    jobs.start(edit("a"), async { panic!("intentional aborted edit") });
    let failed = jobs.tasks.join_next_with_id().await.unwrap();
    assert!(jobs.complete(failed, &emit).is_none());
    assert!(
        matches!(events.try_recv(), Ok(BackendEvent::SubscriptionEditFinished{id,ok:false,error:Some(message)}) if id=="a" && message=="订阅请求异常中断")
    );
    assert!(matches!(events.try_recv(),Ok(BackendEvent::Toast(t)) if t.level==ToastLevel::Error));
    assert!(events.try_recv().is_err());
}

#[tokio::test]
async fn independent_imports_finish_without_overriding_a_later_choice() {
    let mut jobs = SubscriptionJobs::default();
    let (emit, _events) = test_emitter();
    for name in ["first", "second"] {
        jobs.start(SubscriptionRequest::Import(None), async move {
            Download::Profile {
                name: name.into(),
                url: String::new(),
                result: Err(meowoo_core_manager::ConfigGenError::NotAMapping),
            }
        });
    }
    jobs.preserve_selection();
    let mut names = Vec::new();
    while let Some(result) = jobs.tasks.join_next_with_id().await {
        let completed = jobs.complete(result, &emit).unwrap();
        assert!(!completed.activate);
        if let Download::Profile { name, .. } = completed.download {
            names.push(name);
        }
    }
    names.sort();
    assert_eq!(names, ["first", "second"]);
}

#[tokio::test]
async fn explicit_usage_sync_supersedes_headers_without_cancelling_profile_refresh() {
    let (emit, _events) = test_emitter();
    for usage_first in [true, false] {
        let mut jobs = SubscriptionJobs::default();
        for sync in [usage_first, !usage_first] {
            if sync {
                jobs.cancel_usage("active");
                jobs.start(usage_request("active"), async {
                    Download::Usage(Ok(Default::default()))
                });
            } else {
                jobs.cancel_refresh("active");
                jobs.start(SubscriptionRequest::Refresh("active".into()), async {
                    Download::Profile {
                        name: String::new(),
                        url: String::new(),
                        result: Err(meowoo_core_manager::ConfigGenError::NotAMapping),
                    }
                });
            }
        }
        let mut count = 0;
        while let Some(result) = jobs.tasks.join_next_with_id().await {
            let completed = jobs.complete(result, &emit).unwrap();
            assert_eq!(
                completed.update_usage,
                matches!(completed.download, Download::Usage(_))
            );
            count += 1;
        }
        assert_eq!(count, 2);
    }
}

#[tokio::test]
async fn failed_counter_read_at_switch_preserves_global_bytes_without_billing_new_profile() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let temp = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = CoreClient::new(ControlEndpoint::Tcp(listener.local_addr().unwrap()), None);
    let server = tokio::spawn(async move {
        for (status, total) in [
            (200, 100),
            (503, 600),
            (200, 600),
            (200, 650),
            (503, 700),
            (200, 715),
            (200, 716),
            (200, 717),
            (200, 717),
            (200, 718),
        ] {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = [0; 2048];
            assert!(stream.read(&mut buffer).await.unwrap() > 0);
            let node = if total >= 715 { "香港 0.5x" } else { "proxy" };
            let body = format!(
                r#"{{"downloadTotal":{total},"connections":[{{"id":"test","chains":["{node}"],"download":{total}}}]}}"#
            );
            let response = format!(
                "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        }
    });
    let now = unix_now();
    let mut runtime = TrafficAccountingRuntime::load(temp.path().join("ledger.json"), now);
    let mut settings = AppSettings {
        active_subscription_id: Some("first".into()),
        ..Default::default()
    };
    let mode = OutboundMode::Rule;
    runtime
        .sample_interval(&client, mode, &settings, now, ACCOUNTING_RPC_TIMEOUT)
        .await;
    runtime
        .finish_subscription_interval(&client, mode, &settings, now)
        .await;
    settings.active_subscription_id = Some("second".into());
    for _ in 0..2 {
        runtime
            .sample_interval(&client, mode, &settings, now, ACCOUNTING_RPC_TIMEOUT)
            .await;
    }
    let summary = runtime
        .next_summary_to_emit(true, true, now, &settings)
        .unwrap();
    assert_eq!(summary.today.proxy_down, 650);
    assert_eq!(
        summary.subscription_usages["first"].cycle_weighted_proxy_bytes,
        100
    );
    assert_eq!(
        summary.subscription_usages["second"].cycle_weighted_proxy_bytes,
        50
    );
    runtime
        .finish_subscription_interval(&client, mode, &settings, now)
        .await;
    let saved = runtime.checkpoint_for_update(now).unwrap();
    let cursor = serde_json::from_slice(&serde_json::to_vec(&saved).unwrap()).unwrap();
    let mut after_update = TrafficAccountingRuntime::load(temp.path().join("ledger.json"), now);
    after_update
        .resume_live_core(&client, mode, &settings, now, Some(cursor))
        .await;
    let summary = after_update
        .next_summary_to_emit(true, true, now, &settings)
        .unwrap();
    assert_eq!(summary.today.proxy_down, 715);
    assert_eq!(
        summary.subscription_usages["second"].cycle_weighted_proxy_bytes,
        50
    );
    after_update
        .finish_subscription_interval(&client, mode, &settings, now)
        .await;
    settings.active_subscription_id = Some("third".into());
    after_update
        .sample_interval(&client, mode, &settings, now, ACCOUNTING_RPC_TIMEOUT)
        .await;
    let summary = after_update
        .next_summary_to_emit(true, true, now, &settings)
        .unwrap();
    assert_eq!(summary.today.proxy_down, 717);
    assert_eq!(
        summary.subscription_usages["second"].cycle_weighted_proxy_bytes,
        51
    );
    assert_eq!(
        summary.subscription_usages["third"].cycle_weighted_proxy_bytes,
        1
    );
    after_update
        .finish_subscription_interval(&client, mode, &settings, now)
        .await;
    settings.active_subscription_id = Some("second".into());
    let cursor = after_update.checkpoint_for_update(now).unwrap();
    let mut resumed = TrafficAccountingRuntime::load(temp.path().join("ledger.json"), now);
    resumed
        .resume_live_core(&client, mode, &settings, now, Some(cursor))
        .await;
    let summary = resumed
        .next_summary_to_emit(true, true, now, &settings)
        .unwrap();
    assert_eq!(summary.today.proxy_down, 718);
    assert_eq!(
        summary.subscription_usages["second"].cycle_weighted_proxy_bytes,
        51
    );
    server.await.unwrap();
}

#[tokio::test]
async fn missing_profile_does_not_redirect_traffic_during_startup() {
    let temp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(temp.path().into());
    let port = pick_free_port();
    let settings = AppSettings {
        mixed_port: port,
        last_session_sysproxy_enabled: Some(true),
        active_subscription_id: Some("missing".into()),
        ..Default::default()
    };
    let (commands, receiver) = async_mpsc::channel::<UiCommand>(16);
    let (sender, events) = mpsc::sync_channel(64);
    let service = Arc::new(SystemProxyService::new(InMemorySystemProxy::new()));
    let task = tokio::spawn(run_backend_with_deps(
        BackendDeps {
            dirs,
            settings,
            allow_auto_app_update: false,
            sysproxy: Arc::clone(&service),
            helper: isolated_helper(),
            keychain: Arc::new(PlatformKeychain),
            intervals: BackendIntervals::PRODUCTION,
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        receiver,
        sender,
        Arc::new(Mutex::new(None)),
    ));
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            for event in events.try_iter() {
                assert!(!matches!(
                    event,
                    BackendEvent::SystemProxy(SystemProxyState::Ours { .. })
                ));
                if matches!(
                    event,
                    BackendEvent::CoreStatus(CoreStatus::Starting { attempt: 2 })
                ) {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(service.inspect(port.get()).unwrap(), SystemProxyState::Off);
    commands.try_send(UiCommand::Quit).unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn terminal_failure_releases_proxy_and_retries_only_after_health_passes() {
    let port = pick_free_port().get();
    let service = Arc::new(SystemProxyService::new(InMemorySystemProxy::new()));
    let initial = service.force_takeover(port).unwrap();
    let mut coordinator = SysproxyCoordinator::new(Arc::clone(&service), initial);
    let (emit, _events) = test_emitter();
    coordinator
        .reconcile_core(
            &CoreStatus::GaveUp {
                reason: "failed".into(),
            },
            port,
            &emit,
        )
        .await;
    coordinator
        .reconcile_core(&CoreStatus::Starting { attempt: 1 }, port, &emit)
        .await;
    assert_eq!(service.inspect(port).unwrap(), SystemProxyState::Off);
    assert!(!coordinator.is_busy());
    let mut machine = CoreMachine::new();
    step_supervision_running(&mut machine, "0.30.0".into(), Some(1), false);
    coordinator
        .reconcile_core(&machine.status, port, &emit)
        .await;
    drive_coord_until_idle(&mut coordinator, &emit).await;
    assert!(service.inspect(port).unwrap().is_ours());
}

#[tokio::test]
async fn shutdown_waits_for_a_write_slower_than_three_seconds() {
    let service = Arc::new(SystemProxyService::new(SlowSystemProxy {
        snapshot: Mutex::default(),
        delay: Duration::from_millis(3200),
    }));
    let mut coordinator = SysproxyCoordinator::new(Arc::clone(&service), SystemProxyState::Off);
    coordinator.request_toggle(17890);
    coordinator.drain_for_shutdown().await;
    assert!(service.inspect(17890).unwrap().is_ours());
    disable_sysproxy_if_ours(&service, 17890).await.unwrap();
    assert_eq!(service.inspect(17890).unwrap(), SystemProxyState::Off);
}

#[tokio::test]
async fn stale_enable_completion_cannot_replace_the_last_disable_on_disk() {
    let temp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(temp.path().into());
    let mut settings = AppSettings::default();
    let (emit, _events) = test_emitter();
    let service = Arc::new(SystemProxyService::new(InMemorySystemProxy::new()));
    let mut coordinator = SysproxyCoordinator::new(service, SystemProxyState::Off);
    for intended in [true, false] {
        coordinator.request_toggle(17890);
        LAST_PROXY.save(&mut settings, &dirs, &emit, intended);
    }
    let first = coordinator.writes.join_next().await.unwrap();
    coordinator.finish_task(first, &mut settings, &dirs, &emit);
    assert!(coordinator.is_busy());
    coordinator.drain_for_shutdown().await;
    assert_eq!(
        crate::load_settings_with_env(&dirs, false, None).last_session_sysproxy_enabled,
        Some(false)
    );
}

#[tokio::test]
async fn pending_subscription_never_delays_quit() {
    let temp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(temp.path().into());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (commands, receiver) = async_mpsc::channel::<UiCommand>(16);
    let (events, _rx) = mpsc::sync_channel(64);
    let settings = AppSettings {
        mixed_port: pick_free_port(),
        active_subscription_id: Some("missing".into()),
        ..Default::default()
    };
    let task = tokio::spawn(run_backend_with_deps(
        BackendDeps {
            dirs,
            settings,
            allow_auto_app_update: false,
            sysproxy: Arc::new(SystemProxyService::new(InMemorySystemProxy::new())),
            helper: isolated_helper(),
            keychain: Arc::new(InMemoryCredentialStore::default()),
            intervals: BackendIntervals::PRODUCTION,
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        receiver,
        events,
        Arc::new(Mutex::new(None)),
    ));
    commands
        .try_send(UiCommand::AddRemoteSubscription {
            name: "slow".into(),
            url: format!("http://{}/slow", listener.local_addr().unwrap()),
        })
        .unwrap();
    let (_connection, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
        .await
        .unwrap()
        .unwrap();
    commands.try_send(UiCommand::Quit).unwrap();
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn cancelled_subscription_result_cannot_reappear_after_delete() {
    let mut jobs = SubscriptionJobs::default();
    let (emit, _events) = test_emitter();
    jobs.start(usage_request("gone"), async {
        Download::Usage(Ok(Default::default()))
    });
    let completed = jobs.tasks.join_next_with_id().await.unwrap();
    jobs.cancel_usage("gone");
    assert!(jobs.complete(completed, &emit).is_none());
}

#[tokio::test]
async fn snapshot_poll_is_concurrent_single_flight_and_cancelled_on_disconnect() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = CoreClient::new(ControlEndpoint::Tcp(listener.local_addr().unwrap()), None);
    let mut streams = StreamSupervisor::new();
    streams.poll_snapshots(&client);
    streams.poll_snapshots(&client);
    assert_eq!(streams.snapshots.len(), 1);
    let mut held = Vec::new();
    tokio::time::timeout(Duration::from_secs(1), async {
        for _ in 0..5 {
            held.push(listener.accept().await.unwrap());
        }
    })
    .await
    .unwrap();
    streams.disconnect();
    assert!(streams.snapshots.is_empty());
}

#[tokio::test]
async fn authorization_completion_does_not_drop_a_pending_accounting_sample_or_hide_core_exit() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let temp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(temp.path().into());
    let settings = AppSettings::default();
    let (emit, events) = test_emitter();
    let (sender, _receiver) = async_mpsc::channel(8);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = CoreClient::new(ControlEndpoint::Tcp(listener.local_addr().unwrap()), None);
    let mut rt = BackendRuntime {
        dirs: dirs.clone(),
        store: CoreStore::new(dirs.clone(), None),
        sysproxy_coord: SysproxyCoordinator::new(
            Arc::new(SystemProxyService::new(InMemorySystemProxy::new())),
            SystemProxyState::Off,
        ),
        system_hosts_path: dirs.root.join("system-hosts.isolated"),
        system_hosts: SystemHostsSnapshot::default(),
        system_hosts_fingerprint: None,
        keychain: Arc::new(InMemoryCredentialStore::default()),
        settings: settings.clone(),
        active_port: settings.mixed_port,
        mode: OutboundMode::Rule,
        machine: CoreMachine::new(),
        managed_core: None,
        pending_core: Default::default(),
        helper: isolated_helper(),
        client: Some(client),
        streams: StreamSupervisor::new(),
        accounting: TrafficAccountingRuntime::load(dirs.traffic_ledger_json.clone(), unix_now()),
        delay_test: None,
        backoff_deadline: None,
        internal_tx: sender,
        app_updater: AppUpdateRuntime::new(&dirs, false, false, &emit),
        core_updates: CoreUpdateJobs::default(),
        subscriptions: SubscriptionJobs::default(),
        queries: QueryJobs::default(),
        shutdown: CancellationToken::new(),
        emit: Arc::clone(&emit),
    };
    step_supervision_running(&mut rt.machine, "0.30.0".into(), Some(42), true);
    rt.machine.step(CoreEvent::UpgradeRequested {
        target_version: "0.31.0".into(),
    });
    rt.advance_upgrade_stage(UpgradeStage::Authorizing);
    let cancel = tokio::spawn(async move {
        let (mut connections, _) = listener.accept().await.unwrap();
        let mut buf = [0; 1024];
        assert!(connections.read(&mut buf).await.unwrap() > 0);
        let body = r#"{"downloadTotal":550,"connections":[]}"#;
        connections
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let (mut statistics, _) = listener.accept().await.unwrap();
        let n = statistics.read(&mut buf).await.unwrap();
        assert!(String::from_utf8_lossy(&buf[..n]).contains("/statistics"));
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            let _ = statistics
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                .await;
        });
        Err(HelperInstallError::UserCanceled)
    });
    let result = tokio::time::timeout(Duration::from_secs(3), rt.await_helper_install(cancel))
        .await
        .unwrap();
    assert!(matches!(result, Err(HelperInstallError::UserCanceled)));
    let summary = rt
        .accounting
        .next_summary_to_emit(true, true, unix_now(), &settings)
        .unwrap();
    assert_eq!(summary.today.total_down(), 550);
    assert!(rt.machine.has_live_core());

    rt.client = None;
    let mut child = tokio::process::Command::new("/bin/sleep")
        .arg("10")
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let old_pid = child.id();
    rt.helper.core_pid = old_pid;
    rt.helper.tun_status = TunStatus::Running;
    let (finish, ready) = tokio::sync::oneshot::channel();
    let install = tokio::spawn(async move {
        ready.await.unwrap();
        Err(HelperInstallError::UserCanceled)
    });
    let observe = async {
        child.kill().await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while !drain_events(&events)
                .contains(&BackendEvent::CoreUpgradeStage(UpgradeStage::Restarting))
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        finish.send(()).unwrap();
    };
    let (result, ()) = tokio::join!(biased; rt.await_helper_install(install), observe);
    assert!(matches!(result, Err(HelperInstallError::UserCanceled)));
    assert!(!rt.machine.has_live_core());
    rt.handle_core_event(CoreEvent::UpgradeCanceled).await;
    assert!(matches!(rt.machine.status, CoreStatus::Backoff { .. }));
    assert!(rt.helper.core_pid.is_none());
    assert_eq!(rt.helper.tun_status, TunStatus::Off);
    assert!(dirs.traffic_ledger_json.is_file());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let next = CoreClient::new(ControlEndpoint::Tcp(listener.local_addr().unwrap()), None);
    let response = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buf = [0; 1024];
        assert!(stream.read(&mut buf).await.unwrap() > 0);
        let body = r#"{"downloadTotal":900,"connections":[]}"#;
        stream
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
    });
    rt.accounting
        .sample_interval(
            &next,
            OutboundMode::Global,
            &settings,
            unix_now(),
            ACCOUNTING_RPC_TIMEOUT,
        )
        .await;
    response.await.unwrap();
    let summary = rt
        .accounting
        .next_summary_to_emit(true, true, unix_now(), &settings)
        .unwrap();
    assert_eq!(summary.today.total_down(), 550 + 900);

    step_supervision_running(&mut rt.machine, "0.30.0".into(), old_pid, true);
    rt.machine.step(CoreEvent::UpgradeRequested {
        target_version: "0.31.0".into(),
    });
    rt.helper.core_pid = old_pid;
    let canceled = tokio::spawn(async { Err(HelperInstallError::UserCanceled) });
    let result = rt.await_helper_install(canceled).await;
    assert!(matches!(result, Err(HelperInstallError::UserCanceled)));
    assert!(rt.helper.core_pid.is_none());
    assert!(!rt.machine.has_live_core());
    rt.handle_core_event(CoreEvent::UpgradeCanceled).await;
    assert!(matches!(rt.machine.status, CoreStatus::Backoff { .. }));
}

#[tokio::test]
async fn live_backend_upgrade_keeps_live_config_and_failed_port_write_keeps_old_listener() {
    let temp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(temp.path().into());
    let store = CoreStore::new(dirs.clone(), None);
    let Ok(binary) = store.resolve_binary() else {
        eprintln!("skipping real meow upgrade test: no binary installed");
        return;
    };
    let mut settings = AppSettings {
        mixed_port: pick_free_port(),
        ..Default::default()
    };
    let mut streams = StreamSupervisor::new();
    streams.visibility.main_visible = false;
    let (emit, _events) = test_emitter();
    let (sender, mut receiver) = async_mpsc::channel(8);
    let port = settings.mixed_port;
    let mut rt = BackendRuntime {
        dirs: dirs.clone(),
        store: store.clone(),
        sysproxy_coord: SysproxyCoordinator::new(
            Arc::new(SystemProxyService::new(InMemorySystemProxy::new())),
            SystemProxyState::Off,
        ),
        system_hosts_path: dirs.root.join("system-hosts.isolated"),
        system_hosts: SystemHostsSnapshot::default(),
        system_hosts_fingerprint: None,
        keychain: Arc::new(InMemoryCredentialStore::default()),
        settings: settings.clone(),
        active_port: port,
        mode: OutboundMode::Rule,
        machine: CoreMachine::new(),
        managed_core: None,
        pending_core: Default::default(),
        helper: isolated_helper(),
        client: None,
        streams,
        accounting: TrafficAccountingRuntime::load(dirs.traffic_ledger_json.clone(), unix_now()),
        delay_test: None,
        backoff_deadline: None,
        internal_tx: sender,
        app_updater: AppUpdateRuntime::new(&dirs, false, false, &emit),
        core_updates: CoreUpdateJobs::default(),
        subscriptions: SubscriptionJobs::default(),
        queries: QueryJobs::default(),
        shutdown: CancellationToken::new(),
        emit: Arc::clone(&emit),
    };
    rt.prepare_and_spawn_core().await.unwrap();
    let control = rt.client.as_ref().unwrap().clone();
    let version = health_check(&control, port.get(), Duration::from_secs(5))
        .await
        .unwrap();
    step_supervision_running(
        &mut rt.machine,
        version.clone(),
        rt.managed_core.as_ref().unwrap().pid(),
        false,
    );
    let mode = OutboundMode::Global;
    rt.mode = mode;
    control.set_mode(mode).await.unwrap();
    settings.log_level = LogLevel::Warning;
    rt.settings.log_level = LogLevel::Warning;
    control.set_log_level(settings.log_level).await.unwrap();
    rt.machine.step(CoreEvent::UpgradeRequested {
        target_version: version.clone(),
    });
    let staged_binary = store.binary_path_for_version(version.trim_start_matches(['v', 'V']));
    std::fs::create_dir_all(staged_binary.parent().unwrap()).unwrap();
    std::fs::copy(&binary, &staged_binary).unwrap();
    let actual_version = validate_version(&staged_binary).await.unwrap();
    let candidate = PreparedCore {
        release: CoreRelease {
            channel: UpdateChannel::Stable,
            version,
            actual_version,
            sha: "fixture".into(),
        },
        binary: staged_binary,
    };
    rt.run_upgrade_flow(candidate).await;
    let completed = receiver.recv().await.unwrap();
    assert!(
        matches!(completed, CoreEvent::UpgradeSucceeded(..)),
        "{completed:?}"
    );
    rt.machine.step(completed);
    let live = control.configs().await.unwrap();
    assert_eq!(
        (live.mode.as_str(), live.log_level.as_str()),
        ("global", "warning")
    );
    let pid = rt.machine.status.running_pid();
    // Point config.yaml through a symlink to a backup copy so `atomic_write_private` fails cleanly
    // at commit time while keeping the original config readable.
    let backup_cfg = dirs.root.join("config.yaml.bak");
    std::fs::rename(&dirs.config_yaml, &backup_cfg).unwrap();
    std::os::unix::fs::symlink(&backup_cfg, &dirs.config_yaml).unwrap();
    let target = pick_free_port();
    let result = rt.restart_core_on_port(target, port).await;
    assert!(result.is_err());
    assert_eq!(rt.managed_core.as_ref().unwrap().pid(), pid);
    assert_eq!(rt.machine.status.running_pid(), pid);
    assert_eq!(control.configs().await.unwrap().mixed_port, port.get());
    assert!(!is_loopback_port_free(port.get()));
    assert!(is_loopback_port_free(target.get()));
    rt.managed_core.unwrap().stop_gracefully().await;
}

#[test]
fn degrade_subscription_usage_preserves_provider_source_instead_of_manual() {
    use meowoo_model::{LedgerCalibrationSource, SubscriptionKind, SubscriptionMeta};

    let tmp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(tmp.path().to_path_buf());
    dirs.ensure_layout().unwrap();
    let (emit, _events) = test_emitter();

    let synced_at = 1_796_304_000u64;
    let now_unix = 1_796_390_400u64;
    let settings = AppSettings {
        active_subscription_id: Some("sub-remote".into()),
        subscriptions: vec![SubscriptionMeta {
            id: "sub-remote".into(),
            name: "Remote".into(),
            kind: SubscriptionKind::Remote,
            used_bytes: Some(50 * 1_073_741_824),
            total_bytes: Some(200 * 1_073_741_824),
            userinfo_synced_at_unix: Some(synced_at),
            ..Default::default()
        }],
        ..Default::default()
    };
    let mut rt = isolated_runtime(&dirs, &settings, &Default::default(), &emit);
    assert!(rt.degrade_subscription_usage_to_local(
        "sub-remote",
        "订阅链接返回 HTTP 403",
        now_unix,
        None,
    ));

    let summary = rt
        .accounting
        .next_summary_to_emit(true, true, now_unix, &rt.settings)
        .expect("summary emitted");
    let sub_sum = &summary.subscription_usages["sub-remote"];
    assert_eq!(
        sub_sum.calibration.source,
        LedgerCalibrationSource::ProviderHeader,
        "fallback preserving cached provider usage must remain ProviderHeader, not Manual"
    );
    assert_eq!(sub_sum.calibration.calibrated_at_unix, synced_at);
    assert_eq!(
        rt.settings.subscriptions[0].usage_sync_error.as_deref(),
        Some("订阅链接返回 HTTP 403")
    );
}
