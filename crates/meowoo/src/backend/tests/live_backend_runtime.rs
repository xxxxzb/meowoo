use super::*;

#[tokio::test]
async fn live_backend_failed_upgrade_restarts_current_without_rewinding_pointer() {
    let temp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(temp.path().into());
    dirs.ensure_layout().unwrap();
    let store = CoreStore::new(dirs.clone(), None);
    let Ok(binary) = store.resolve_binary() else {
        eprintln!("skipping rollback test: no meow binary installed");
        return;
    };
    let settings = AppSettings {
        mixed_port: pick_free_port(),
        ..Default::default()
    };
    let (emit, _events) = test_emitter();
    let (tx, mut rx) = async_mpsc::channel(8);
    for version in ["0.30.0", "0.31.0"] {
        let current = store.binary_path_for_version(version);
        std::fs::create_dir_all(current.parent().unwrap()).unwrap();
        std::fs::copy(&binary, &current).unwrap();
        let pointer = store.commit_version(version, "current").unwrap();
        let mut machine = CoreMachine::new();
        let _ = step_supervision_running(&mut machine, version.into(), Some(1), false);
        machine.step(CoreEvent::UpgradeRequested {
            target_version: "0.32.0".into(),
        });
        let effects = machine.step(CoreEvent::UpgradeFailed {
            reason: "candidate failed".into(),
        });
        let managed = if pointer.previous.is_some() {
            Some(ManagedCore::spawn(&binary, &dirs).unwrap())
        } else {
            None
        };
        let helper = isolated_helper();
        let client = if managed.is_some() {
            let candidate = make_core_client(&dirs, ensure_secret_file(&dirs).unwrap());
            health_check(
                &candidate,
                settings.mixed_port.get(),
                Duration::from_secs(5),
            )
            .await
            .unwrap();
            Some(candidate)
        } else {
            None
        };
        let service = Arc::new(SystemProxyService::new(
            meowoo_platform::InMemorySystemProxy::new(),
        ));
        let mut rt = BackendRuntime {
            dirs: dirs.clone(),
            store: store.clone(),
            sysproxy_coord: SysproxyCoordinator::new(service, SystemProxyState::Off),
            system_hosts_path: dirs.root.join("system-hosts.isolated"),
            system_hosts: SystemHostsSnapshot::default(),
            system_hosts_fingerprint: None,
            keychain: Arc::new(meowoo_platform::InMemoryCredentialStore::default()),
            settings: settings.clone(),
            active_port: settings.mixed_port,
            mode: OutboundMode::Rule,
            machine,
            managed_core: managed,
            pending_core: Default::default(),
            helper,
            client,
            streams: StreamSupervisor::new(),
            accounting: TrafficAccountingRuntime::load(
                dirs.traffic_ledger_json.clone(),
                unix_now(),
            ),
            delay_test: None,
            backoff_deadline: None,
            internal_tx: tx.clone(),
            app_updater: AppUpdateRuntime::new(&dirs, false, false, &emit),
            core_updates: CoreUpdateJobs::default(),
            subscriptions: SubscriptionJobs::default(),
            queries: QueryJobs::default(),
            shutdown: CancellationToken::new(),
            emit: Arc::clone(&emit),
        };
        rt.execute_effects(effects).await;
        assert!(matches!(
            rx.try_recv().unwrap(),
            CoreEvent::RollbackSucceeded(..)
        ));
        assert_eq!(store.read_pointer().unwrap().unwrap(), pointer);
        let mut recovered = rt.managed_core.unwrap();
        assert_eq!(recovered.binary(), store.resolve_binary().unwrap());
        recovered.stop_gracefully().await;
    }
}

#[tokio::test]
async fn live_backend_starts_real_meow_streams_traffic_handles_commands_and_quits_cleanly() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().to_path_buf());
    if CoreStore::new(dirs.clone(), None).resolve_binary().is_err() {
        return;
    }
    dirs.ensure_layout().expect("layout");

    let settings = AppSettings {
        mixed_port: pick_free_port(),
        ..AppSettings::default()
    };

    let (cmd_tx, cmd_rx) = async_mpsc::channel::<UiCommand>(32);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
    let waker: SharedWaker = Arc::new(Mutex::new(None));

    let actor = tokio::spawn(run_backend_with_launch(
        BackendLaunch {
            tray_usage: None,
            after_app_update: false,
            dirs: dirs.clone(),
            settings,
            allow_auto_app_update: false,
            helper_policy: HelperEndpointPolicy::DisabledForIsolation {
                reason: "live backend test",
            },
            sysproxy_policy: SystemProxyPolicy::DisabledForIsolation {
                reason: "live backend test",
            },
            system_hosts_path: dirs.root.join("isolated-etc-hosts"),
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        cmd_rx,
        ev_tx,
        waker,
    ));

    let mut saw_running = false;
    let mut saw_caps = false;
    let mut saw_proxies = false;
    let mut saw_traffic = false;
    let mut saw_dual_memory = false;
    let mut saw_dns_answer = false;
    let mut saw_global_mode = false;
    let mut sent_cmds = false;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(12);
    while tokio::time::Instant::now() < deadline {
        while let Ok(ev) = ev_rx.try_recv() {
            match ev {
                BackendEvent::CoreStatus(CoreStatus::Running { version, .. }) => {
                    let parsed = meowoo_model::CoreVersion::parse_api_version(&version)
                        .expect("valid CoreVersion");
                    assert_eq!(parsed.major, 0);
                    assert!(parsed.minor >= 30);
                    saw_running = true;
                    if !sent_cmds {
                        sent_cmds = true;
                        cmd_tx
                            .try_send(UiCommand::SetMode(OutboundMode::Global))
                            .expect("send mode");
                        cmd_tx
                            .try_send(UiCommand::QueryDns("localhost".into()))
                            .expect("send dns query");
                    }
                }
                BackendEvent::Capabilities { capabilities, .. } => {
                    assert!(capabilities.statistics);
                    assert!(capabilities.rules_disable);
                    assert!(capabilities.dns_results);
                    assert!(!capabilities.dns_cache_stats);
                    saw_caps = true;
                }
                BackendEvent::Proxies(proxies) => {
                    assert_eq!(
                        proxies.leaf_node_count(),
                        0,
                        "bootstrap config without subscriptions must report 0 leaf nodes"
                    );
                    saw_proxies = true;
                }
                BackendEvent::Traffic(_) => {
                    saw_traffic = true;
                }
                BackendEvent::ProcessMemory(mem) => {
                    if let (Some(client), Some(core)) = (mem.client_bytes, mem.core_bytes) {
                        assert!(
                            (256 * 1024..8 * 1024 * 1024 * 1024).contains(&client),
                            "client memory out of plausible byte range: {client}"
                        );
                        assert!(
                            (256 * 1024..8 * 1024 * 1024 * 1024).contains(&core),
                            "core memory out of plausible byte range: {core}"
                        );
                        saw_dual_memory = true;
                    }
                }
                BackendEvent::Config(cfg) => {
                    if OutboundMode::parse_lenient(&cfg.mode) == OutboundMode::Global {
                        saw_global_mode = true;
                    }
                }
                BackendEvent::DnsQueryAnswer(ans) => {
                    assert_eq!(ans.name, "localhost");
                    saw_dns_answer = true;
                }
                _ => {}
            }
        }
        if saw_running
            && saw_caps
            && saw_proxies
            && saw_traffic
            && saw_dual_memory
            && saw_dns_answer
            && saw_global_mode
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    assert!(saw_running, "backend never reported CoreStatus::Running");
    assert!(saw_caps, "backend never probed CoreCapabilities");
    assert!(saw_proxies, "backend never loaded /proxies snapshot");
    assert!(
        saw_traffic,
        "backend never received live /traffic WebSocket sample"
    );
    assert!(
        saw_dual_memory,
        "backend never emitted live dual ProcessMemory (client + core)"
    );
    assert!(
        saw_global_mode,
        "UiCommand::SetMode(Global) must emit BackendEvent::Config with global mode so resident IPC/tray stay synced"
    );
    assert!(saw_dns_answer, "backend never answered UiCommand::QueryDns");

    cmd_tx.try_send(UiCommand::Quit).expect("send quit");
    tokio::time::timeout(Duration::from_secs(5), actor)
        .await
        .expect("backend shutdown timed out")
        .expect("backend task panicked");

    assert!(
        !dirs.pid_file.exists(),
        "meow.pid was not cleaned up on quit"
    );
    assert!(
        !dirs.control_sock.exists(),
        "controller.sock was not cleaned up on quit"
    );
}

#[tokio::test]
async fn live_backend_rebinds_mixed_port_imports_uri_rejects_broken_and_deletes() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().to_path_buf());
    if CoreStore::new(dirs.clone(), None).resolve_binary().is_err() {
        return;
    }
    dirs.ensure_layout().expect("layout");

    let port_a = pick_free_port();
    let port_b = pick_free_port();
    let settings = AppSettings {
        mixed_port: port_a,
        ..AppSettings::default()
    };

    let (cmd_tx, cmd_rx) = async_mpsc::channel::<UiCommand>(32);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
    let waker: SharedWaker = Arc::new(Mutex::new(None));
    let actor = tokio::spawn(run_backend_with_launch(
        BackendLaunch {
            tray_usage: None,
            after_app_update: false,
            dirs: dirs.clone(),
            settings,
            allow_auto_app_update: false,
            helper_policy: HelperEndpointPolicy::DisabledForIsolation {
                reason: "live backend test",
            },
            sysproxy_policy: SystemProxyPolicy::DisabledForIsolation {
                reason: "live backend test",
            },
            system_hosts_path: dirs.root.join("isolated-etc-hosts"),
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        cmd_rx,
        ev_tx,
        waker,
    ));

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut running = false;
    while tokio::time::Instant::now() < deadline {
        while let Ok(ev) = ev_rx.try_recv() {
            if matches!(ev, BackendEvent::CoreStatus(CoreStatus::Running { .. })) {
                running = true;
            }
        }
        if running {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(running, "core did not start");

    cmd_tx
        .try_send(UiCommand::SetMixedPort(port_b))
        .expect("send port");
    let port_deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    let mut port_synced = false;
    let mut saw_post_rebind_memory = false;
    while tokio::time::Instant::now() < port_deadline {
        while let Ok(ev) = ev_rx.try_recv() {
            match ev {
                BackendEvent::Config(cfg) if cfg.mixed_port == port_b.get() => {
                    port_synced = true;
                }
                BackendEvent::ProcessMemory(mem)
                    if port_synced
                        && mem.client_bytes.is_some_and(|b| b >= 256 * 1024)
                        && mem.core_bytes.is_some_and(|b| b >= 256 * 1024) =>
                {
                    saw_post_rebind_memory = true;
                }
                _ => {}
            }
        }
        if port_synced && saw_post_rebind_memory {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(port_synced, "SetMixedPort did not emit synced Config");
    assert!(
        saw_post_rebind_memory,
        "SetMixedPort restart did not sample dual memory for the newly spawned core PID"
    );
    assert!(
        tokio::net::TcpStream::connect(("127.0.0.1", port_b.get()))
            .await
            .is_ok(),
        "meow did not actually bind new mixed port"
    );

    cmd_tx
        .try_send(UiCommand::AddProxyLinks {
            name: "Bad".into(),
            content: "not valid yaml or uri :::".into(),
        })
        .expect("send bad");

    cmd_tx
        .try_send(UiCommand::AddProxyLinks {
            name: "My Node".into(),
            content: "trojan://pw@example.com:443#当前流量：31.77G%20/%20150.00G\ntrojan://pw@example.com:443?sni=example.com#JP%20Test".into(),
        })
        .expect("send valid uri");

    let sub_deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    let mut imported_id: Option<String> = None;
    let mut saw_node = false;
    while tokio::time::Instant::now() < sub_deadline {
        while let Ok(ev) = ev_rx.try_recv() {
            match ev {
                BackendEvent::Subscriptions(subs, active) => {
                    assert!(
                        !subs.iter().any(|s| s.name == "Bad"),
                        "invalid profile leaked"
                    );
                    if let Some(sub) = subs.iter().find(|s| s.name == "My Node") {
                        assert_eq!(sub.node_count, 1);
                        assert_eq!(active.as_deref(), Some(sub.id.as_str()));
                        imported_id = Some(sub.id.clone());
                    }
                }
                BackendEvent::Proxies(p) if p.proxies.contains_key("JP Test") => {
                    assert!(!p.proxies.keys().any(|name| name.contains("当前流量")));
                    saw_node = true;
                }
                _ => {}
            }
        }
        if imported_id.is_some() && saw_node {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let sub_id = imported_id.expect("valid trojan URI was not imported");
    assert!(saw_node, "imported node JP Test did not appear in /proxies");

    cmd_tx
        .try_send(UiCommand::AppendRule {
            request_id: 78,
            subscription_id: Some(sub_id.clone()),
            rule: "DOMAIN,rollback.test,DIRECT".into(),
        })
        .unwrap();
    let revision = wait_edited_revision(&ev_rx, Some(&sub_id), |rules| {
        rules.first().is_some_and(|r| r.payload == "rollback.test")
    })
    .await;
    cmd_tx
        .try_send(UiCommand::ToggleRule {
            revision,
            index: 0,
            disabled: true,
        })
        .unwrap();
    let old_rules = tokio::time::timeout(Duration::from_secs(6), async {
        loop {
            for event in drain_events(&ev_rx) {
                if let BackendEvent::Rules(snapshot) = event
                    && snapshot
                        .rules
                        .first()
                        .is_some_and(|rule| rule.payload == "rollback.test" && rule.extra.disabled)
                {
                    return rule_summary(&snapshot);
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("rule was not disabled before delete");
    let old_config = std::fs::read(&dirs.config_yaml).unwrap();
    let old_settings = std::fs::read(&dirs.settings_json).unwrap();
    let settings_bak = dirs.root.join("settings.json.bak");
    std::fs::rename(&dirs.settings_json, &settings_bak).unwrap();
    std::os::unix::fs::symlink(&settings_bak, &dirs.settings_json).unwrap();
    cmd_tx
        .try_send(UiCommand::DeleteSubscription(sub_id.clone()))
        .unwrap();
    tokio::time::timeout(Duration::from_secs(6), async {
        loop {
            if drain_events(&ev_rx).iter().any(|event| {
                matches!(event, BackendEvent::Toast(notice)
                    if notice.level == ToastLevel::Error && notice.title.contains("已撤销变更"))
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("missing persistence failure");
    assert!(dirs.profile_path(&sub_id).exists());
    assert_eq!(std::fs::read(&dirs.settings_json).unwrap(), old_settings);
    assert_eq!(std::fs::read(&dirs.config_yaml).unwrap(), old_config);
    let client = make_core_client(&dirs, ensure_secret_file(&dirs).unwrap());
    assert_eq!(rule_summary(&client.rules().await.unwrap()), old_rules);
    assert!(
        client
            .proxies()
            .await
            .unwrap()
            .proxies
            .contains_key("JP Test")
    );
    std::fs::remove_file(&dirs.settings_json).unwrap();
    std::fs::rename(&settings_bak, &dirs.settings_json).unwrap();

    cmd_tx
        .try_send(UiCommand::DeleteSubscription(sub_id.clone()))
        .expect("send delete");
    let del_deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    let mut deleted = false;
    while tokio::time::Instant::now() < del_deadline {
        while let Ok(ev) = ev_rx.try_recv() {
            if let BackendEvent::Subscriptions(subs, _) = ev
                && subs.is_empty()
            {
                deleted = true;
            }
        }
        if deleted {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(deleted, "DeleteSubscription did not remove subscription");
    assert!(!dirs.profile_path(&sub_id).exists());

    cmd_tx.try_send(UiCommand::Quit).expect("quit");
    tokio::time::timeout(Duration::from_secs(5), actor)
        .await
        .expect("shutdown timeout")
        .expect("actor panic");
}
