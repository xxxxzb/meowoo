use super::*;

#[tokio::test]
async fn backend_sysproxy_bypass_hot_update_and_system_hosts_sync_preserve_rules_alignment() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().to_path_buf());
    dirs.ensure_layout().expect("ensure layout");
    let store = CoreStore::new(dirs.clone(), None);
    if store.resolve_binary().is_err() {
        eprintln!("skipping backend bypass & /etc/hosts live test: no meow binary installed");
        return;
    }

    let hosts_path = tmp.path().join("etc-hosts.test");
    std::fs::write(
        &hosts_path,
        "127.0.0.1 localhost\n0.0.0.0 ad.blackhole.test\n127.0.0.1 api.dev.test\n",
    )
    .expect("write initial hosts");

    let sub_yaml = r#"
dns:
  enable: true
  use-hosts: false
  use-system-hosts: false
  nameserver:
    - https://223.5.5.5/dns-query
hosts:
  "api.dev.test": 198.51.100.99
  "*.dev.test": 198.51.100.88
proxies: []
rules:
  - DOMAIN-SUFFIX,alpha.test,节点选择
  - DOMAIN-SUFFIX,beta.test,DIRECT
  - MATCH,节点选择
"#;
    std::fs::write(dirs.profile_path("sub-1"), sub_yaml).expect("write profile");

    let port = pick_free_port();
    let settings = AppSettings {
        mixed_port: port,
        active_subscription_id: Some("sub-1".into()),
        subscriptions: vec![SubscriptionMeta {
            id: "sub-1".into(),
            name: "测试订阅".into(),
            kind: SubscriptionKind::LocalFile,
            source_label: "sub-1.yaml".into(),
            has_local_source: false,
            node_count: 0,
            ..SubscriptionMeta::default()
        }],
        ..AppSettings::default()
    };
    save_settings(&dirs, &settings).expect("save initial settings");

    let sysproxy = Arc::new(SystemProxyService::new(
        meowoo_platform::InMemorySystemProxy::new(),
    ));
    let (cmd_tx, cmd_rx) = async_mpsc::channel::<UiCommand>(64);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
    let waker: SharedWaker = Arc::new(Mutex::new(None));
    let shutdown = CancellationToken::new();

    let actor = tokio::spawn(run_backend_with_deps_and_hosts(
        BackendDeps {
            dirs: dirs.clone(),
            settings,
            allow_auto_app_update: false,
            sysproxy: Arc::clone(&sysproxy),
            helper: isolated_helper(),
            keychain: Arc::new(meowoo_platform::InMemoryCredentialStore::default()),
            intervals: BackendIntervals {
                system_hosts_poll: Duration::from_millis(60),
                ..BackendIntervals::PRODUCTION
            },
            on_before_app_update_handoff: None,
            shutdown: shutdown.clone(),
        },
        hosts_path.clone(),
        false,
        None,
        cmd_rx,
        ev_tx,
        waker,
    ));

    let deadline = tokio::time::Instant::now() + Duration::from_secs(12);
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
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(running, "backend core did not reach Running");

    // 1. Toggle system proxy ON -> InMemorySystemProxy must merge defaults + api.dev.test,
    //    while settings.system_proxy_bypass stays unpolluted.
    cmd_tx
        .try_send(UiCommand::ToggleSystemProxy)
        .expect("send ToggleSystemProxy");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut proxy_on = false;
    while tokio::time::Instant::now() < deadline {
        while let Ok(ev) = ev_rx.try_recv() {
            if matches!(ev, BackendEvent::SystemProxy(SystemProxyState::Ours { .. })) {
                proxy_on = true;
            }
        }
        if proxy_on {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(proxy_on, "system proxy did not turn on");
    let applied_initial = sysproxy.backend().bypass_domains();
    assert!(applied_initial.iter().any(|d| d == "127.0.0.1"));
    assert!(
        applied_initial.iter().any(|d| d == "api.dev.test"),
        "expected /etc/hosts domain merged into effective bypass: {applied_initial:?}"
    );
    assert!(!applied_initial.iter().any(|d| d == "ad.blackhole.test"));
    let loaded_settings = crate::load_settings_with_env(&dirs, false, None);
    assert!(
        !loaded_settings
            .system_proxy_bypass
            .iter()
            .any(|d| d == "api.dev.test"),
        "user-editable system_proxy_bypass must not be polluted by /etc/hosts"
    );

    // 2. Reject invalid CLI-flag bypass entry without mutating settings or OS bypass.
    cmd_tx
        .try_send(UiCommand::SetSystemProxyBypass(vec!["-setwebproxy".into()]))
        .expect("send invalid bypass");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let mut saw_invalid_toast = false;
    while tokio::time::Instant::now() < deadline {
        while let Ok(ev) = ev_rx.try_recv() {
            if matches!(
                ev,
                BackendEvent::Toast(ref t)
                    if t.level == ToastLevel::Error && t.title.contains("绕过列表")
            ) {
                saw_invalid_toast = true;
            }
        }
        if saw_invalid_toast {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        saw_invalid_toast,
        "invalid bypass entry must emit error toast"
    );
    assert_eq!(sysproxy.backend().bypass_domains(), applied_initial);

    // 3. Hot-update custom user bypass -> persisted and merged with /etc/hosts live.
    cmd_tx
        .try_send(UiCommand::SetSystemProxyBypass(vec![
            "127.0.0.1".into(),
            "corp.local".into(),
        ]))
        .expect("send valid custom bypass");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        if sysproxy.backend().bypass_domains() == vec!["127.0.0.1", "corp.local", "api.dev.test"] {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        sysproxy.backend().bypass_domains(),
        vec!["127.0.0.1", "corp.local", "api.dev.test"]
    );
    let saved_custom = crate::load_settings_with_env(&dirs, false, None);
    assert_eq!(
        saved_custom.system_proxy_bypass,
        vec!["127.0.0.1", "corp.local"]
    );

    let revision = make_core_client(&dirs, ensure_secret_file(&dirs).unwrap())
        .rules()
        .await
        .unwrap()
        .edit_revision(Some("sub-1"));
    // 4. Toggle & Reorder a user rule with /etc/hosts prefix present (index 0 is api.dev.test,
    //    index 1 is alpha.test, index 2 is beta.test, index 3 is MATCH).
    cmd_tx
        .try_send(UiCommand::ToggleRule {
            revision,
            index: 1,
            disabled: true,
        })
        .expect("toggle alpha.test");
    let revision = wait_edited_revision(&ev_rx, Some("sub-1"), |rules| {
        rules.get(1).is_some_and(|r| r.extra.disabled)
    })
    .await;
    cmd_tx
        .try_send(UiCommand::ReorderRule {
            revision,
            from: 2,
            to: 1,
        })
        .expect("move beta.test above alpha.test");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        let on_disk = crate::load_settings_with_env(&dirs, false, None);
        if on_disk
            .active_rule_overlay()
            .is_some_and(|ov| !ov.disabled_rules.is_empty() && !ov.moves.is_empty())
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let overlay_saved = crate::load_settings_with_env(&dirs, false, None);
    let ov = overlay_saved
        .active_rule_overlay()
        .expect("overlay persisted");
    assert_eq!(
        ov.disabled_rules,
        vec![meowoo_model::RuleRef::new(
            "DOMAIN-SUFFIX,alpha.test,节点选择",
            0
        )]
    );

    // 5. Modify hosts file on disk (changing len + mtime) -> auto-sync updates config.yaml,
    //    live /rules (keeping alpha.test disabled at shifted index!), and sysproxy bypass!
    std::fs::write(
        &hosts_path,
        "127.0.0.1 localhost\n127.0.0.1 api.dev.test\n10.0.0.7 db.dev.test\n",
    )
    .expect("update hosts file");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    while tokio::time::Instant::now() < deadline {
        if sysproxy.backend().bypass_domains()
            == vec!["127.0.0.1", "corp.local", "api.dev.test", "db.dev.test"]
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert_eq!(
        sysproxy.backend().bypass_domains(),
        vec!["127.0.0.1", "corp.local", "api.dev.test", "db.dev.test"],
        "periodic /etc/hosts watcher must sync effective bypass automatically"
    );
    let runtime_yaml = std::fs::read_to_string(&dirs.config_yaml).expect("read config.yaml");
    assert!(
        runtime_yaml.contains("DOMAIN,db.dev.test,DIRECT"),
        "updated /etc/hosts domain must be injected into runtime config.yaml:\n{runtime_yaml}"
    );
    let secret = ensure_secret_file(&dirs).expect("secret");
    let client = make_core_client(&dirs, secret);
    let live_rules = client.rules().await.expect("live rules after hosts sync");
    assert_eq!(live_rules.rules.len(), 5);
    assert_eq!(live_rules.rules[0].payload, "api.dev.test");
    assert_eq!(live_rules.rules[1].payload, "db.dev.test");
    assert_eq!(live_rules.rules[2].payload, "beta.test");
    assert!(!live_rules.rules[2].extra.disabled);
    assert_eq!(live_rules.rules[3].payload, "alpha.test");
    assert!(
        live_rules.rules[3].extra.disabled,
        "disabled user rule alpha.test must stay disabled at its shifted index after /etc/hosts hot sync"
    );

    // 6. Cleanly clear user bypass -> user list is empty, /etc/hosts domains stay in effective bypass.
    cmd_tx
        .try_send(UiCommand::SetSystemProxyBypass(Vec::new()))
        .expect("send empty bypass");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        if sysproxy.backend().bypass_domains() == vec!["api.dev.test", "db.dev.test"] {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        sysproxy.backend().bypass_domains(),
        vec!["api.dev.test", "db.dev.test"]
    );
    assert!(
        crate::load_settings_with_env(&dirs, false, None)
            .system_proxy_bypass
            .is_empty()
    );

    cmd_tx.try_send(UiCommand::Quit).expect("send Quit");
    tokio::time::timeout(Duration::from_secs(10), actor)
        .await
        .expect("backend shutdown timeout")
        .expect("backend join");
}

#[tokio::test]
async fn backend_rules_lock_system_hosts_prefix_against_reorder_and_toggle() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().to_path_buf());
    let store = CoreStore::new(dirs.clone(), None);
    if store.resolve_binary().is_err() {
        eprintln!("skipping system-hosts rule lock live test: no meow binary installed");
        return;
    }
    dirs.ensure_layout().expect("layout");

    let hosts_path = tmp.path().join("etc-hosts");
    std::fs::write(
        &hosts_path,
        "127.0.0.1 localhost\n127.0.0.1 api.dev.test\n10.0.0.9 db.dev.test\n",
    )
    .expect("write hosts");

    let sub_id = "sub-lock-test";
    let profile_yaml = r#"proxies:
  - name: "Mock Direct"
    type: direct
proxy-groups:
  - name: "节点选择"
    type: select
    proxies:
      - Mock Direct
      - DIRECT
rules:
  - DOMAIN-SUFFIX,alpha.test,节点选择
  - DOMAIN-SUFFIX,beta.test,DIRECT
  - MATCH,节点选择
"#;
    std::fs::write(dirs.profile_path(sub_id), profile_yaml).expect("write profile");

    let port = pick_free_port();
    let settings = AppSettings {
        mixed_port: port,
        subscriptions: vec![SubscriptionMeta {
            id: sub_id.into(),
            name: "Lock Test".into(),
            kind: SubscriptionKind::LocalFile,
            source_label: "lock.yaml".into(),
            has_local_source: false,
            node_count: 1,
            ..SubscriptionMeta::default()
        }],
        active_subscription_id: Some(sub_id.into()),
        ..AppSettings::default()
    };
    save_settings(&dirs, &settings).expect("save settings");

    let sysproxy = Arc::new(SystemProxyService::new(
        meowoo_platform::InMemorySystemProxy::new(),
    ));
    let (cmd_tx, cmd_rx) = async_mpsc::channel::<UiCommand>(64);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
    let actor = tokio::spawn(run_backend_with_deps_and_hosts(
        BackendDeps {
            dirs: dirs.clone(),
            settings,
            allow_auto_app_update: false,
            sysproxy,
            helper: isolated_helper(),
            keychain: Arc::new(meowoo_platform::InMemoryCredentialStore::default()),
            intervals: BackendIntervals {
                system_hosts_poll: Duration::from_millis(60),
                ..BackendIntervals::PRODUCTION
            },
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        hosts_path,
        false,
        None,
        cmd_rx,
        ev_tx,
        Arc::new(Mutex::new(None)),
    ));

    let mut saw_hosts_count = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut running = false;
    while tokio::time::Instant::now() < deadline && !(running && saw_hosts_count == Some(2)) {
        for ev in drain_events(&ev_rx) {
            match ev {
                BackendEvent::CoreStatus(CoreStatus::Running { .. }) => running = true,
                BackendEvent::SystemHostsRuleCount(n) => saw_hosts_count = Some(n),
                _ => {}
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(running, "meow core did not reach Running");
    assert_eq!(saw_hosts_count, Some(2));

    let secret = ensure_secret_file(&dirs).expect("secret");
    let client = make_core_client(&dirs, secret);

    let revision = client.rules().await.unwrap().edit_revision(Some(sub_id));
    // 1. Attempting to disable or cross `/etc/hosts` prefix rules must be rejected without
    //    mutating live meow or corrupting RuleOverlay.
    cmd_tx
        .try_send(UiCommand::ToggleRule {
            revision,
            index: 0,
            disabled: true,
        })
        .unwrap();
    cmd_tx
        .try_send(UiCommand::ReorderRule {
            revision,
            from: 2,
            to: 1,
        })
        .unwrap();
    cmd_tx
        .try_send(UiCommand::ReorderRule {
            revision,
            from: 0,
            to: 1,
        })
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut info_toasts = 0usize;
    while tokio::time::Instant::now() < deadline && info_toasts < 3 {
        for ev in drain_events(&ev_rx) {
            if matches!(ev, BackendEvent::Toast(ref t) if t.level == ToastLevel::Info && t.title.contains("/etc/hosts"))
            {
                info_toasts += 1;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        info_toasts, 3,
        "all 3 prefix-touching operations must be rejected with Info toast"
    );

    let live_after_reject = client.rules().await.expect("live rules");
    let payloads: Vec<&str> = live_after_reject
        .rules
        .iter()
        .map(|r| r.payload.as_str())
        .collect();
    assert_eq!(
        payloads,
        vec!["api.dev.test", "db.dev.test", "alpha.test", "beta.test", ""],
        "live rules must remain untouched after rejecting prefix mutations"
    );
    assert!(
        !live_after_reject.rules[0].extra.disabled,
        "/etc/hosts prefix rule must remain enabled in live meow"
    );
    assert!(
        crate::load_settings_with_env(&dirs, false, None)
            .active_rule_overlay()
            .is_none(),
        "rejected prefix mutations must not write RuleOverlay"
    );

    // 2. Valid managed-rule reorder (beta 3 -> 2) and disable (beta at 2) stay consistent across
    //    live meow, RuleOverlay, and config.yaml.
    cmd_tx
        .try_send(UiCommand::ReorderRule {
            revision,
            from: 3,
            to: 2,
        })
        .unwrap();
    let revision = wait_edited_revision(&ev_rx, Some(sub_id), |rules| {
        rules.get(2).is_some_and(|r| r.payload == "beta.test")
    })
    .await;
    cmd_tx
        .try_send(UiCommand::ToggleRule {
            revision,
            index: 2,
            disabled: true,
        })
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        let on_disk = crate::load_settings_with_env(&dirs, false, None);
        if on_disk
            .active_rule_overlay()
            .is_some_and(|ov| !ov.moves.is_empty() && !ov.disabled_rules.is_empty())
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let live_after_valid = client.rules().await.expect("live rules after valid ops");
    let payloads_after: Vec<(&str, bool)> = live_after_valid
        .rules
        .iter()
        .map(|r| (r.payload.as_str(), r.extra.disabled))
        .collect();
    assert_eq!(
        payloads_after,
        vec![
            ("api.dev.test", false),
            ("db.dev.test", false),
            ("beta.test", true),
            ("alpha.test", false),
            ("", false),
        ]
    );
    let saved_settings = crate::load_settings_with_env(&dirs, false, None);
    let resolved = resolve_runtime_rules_with_system_hosts(
        Some(profile_yaml),
        saved_settings.active_rule_overlay(),
        &meowoo_model::parse_system_hosts(
            "127.0.0.1 localhost\n127.0.0.1 api.dev.test\n10.0.0.9 db.dev.test\n",
        ),
    )
    .expect("resolve rules");
    assert_eq!(
        resolved.raw_rules(),
        vec![
            "DOMAIN,api.dev.test,DIRECT",
            "DOMAIN,db.dev.test,DIRECT",
            "DOMAIN-SUFFIX,beta.test,DIRECT",
            "DOMAIN-SUFFIX,alpha.test,节点选择",
            "MATCH,节点选择",
        ],
        "persisted RuleOverlay must match live meow order identically"
    );

    cmd_tx.try_send(UiCommand::Quit).expect("send Quit");
    tokio::time::timeout(Duration::from_secs(10), actor)
        .await
        .expect("shutdown timeout")
        .expect("actor join");
}

#[tokio::test]
async fn backend_system_hosts_sync_retries_after_transient_failure_and_reload_failure_does_not_split_sysproxy()
 {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().to_path_buf());
    let store = CoreStore::new(dirs.clone(), None);
    if store.resolve_binary().is_err() {
        eprintln!("skipping system-hosts recovery live test: no meow binary installed");
        return;
    }
    dirs.ensure_layout().expect("layout");

    let hosts_path = tmp.path().join("etc-hosts");
    std::fs::write(&hosts_path, "127.0.0.1 initial.dev.test\n").expect("write hosts");

    let sub_id = "sub-hosts-recovery";
    let local_source = tmp.path().join("source.yaml");
    let valid_yaml = r#"proxies:
  - name: "Mock Direct"
    type: direct
proxy-groups:
  - name: "节点选择"
    type: select
    proxies:
      - Mock Direct
      - DIRECT
rules:
  - MATCH,节点选择
"#;
    std::fs::write(&local_source, valid_yaml).expect("write source");
    std::fs::write(dirs.profile_path(sub_id), valid_yaml).expect("write profile");
    write_local_profile_source(&dirs, sub_id, &local_source).expect("link local source");

    let port = pick_free_port();
    let sub = SubscriptionMeta {
        id: sub_id.into(),
        name: "Recovery Local".into(),
        kind: SubscriptionKind::LocalFile,
        source_label: "source.yaml".into(),
        has_local_source: true,
        node_count: 1,
        ..SubscriptionMeta::default()
    };
    let settings = AppSettings {
        mixed_port: port,
        system_proxy_bypass: vec!["127.0.0.1".into()],
        subscriptions: vec![sub],
        active_subscription_id: Some(sub_id.into()),
        ..AppSettings::default()
    };
    save_settings(&dirs, &settings).expect("save settings");

    let sysproxy = Arc::new(SystemProxyService::new(
        meowoo_platform::InMemorySystemProxy::new(),
    ));
    let (cmd_tx, cmd_rx) = async_mpsc::channel::<UiCommand>(64);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
    let actor = tokio::spawn(run_backend_with_deps_and_hosts(
        BackendDeps {
            dirs: dirs.clone(),
            settings,
            allow_auto_app_update: false,
            sysproxy: Arc::clone(&sysproxy),
            helper: isolated_helper(),
            keychain: Arc::new(meowoo_platform::InMemoryCredentialStore::default()),
            intervals: BackendIntervals {
                system_hosts_poll: Duration::from_millis(60),
                ..BackendIntervals::PRODUCTION
            },
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        hosts_path.clone(),
        false,
        None,
        cmd_rx,
        ev_tx,
        Arc::new(Mutex::new(None)),
    ));

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut running = false;
    while tokio::time::Instant::now() < deadline && !running {
        for ev in drain_events(&ev_rx) {
            if matches!(ev, BackendEvent::CoreStatus(CoreStatus::Running { .. })) {
                running = true;
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(running, "meow core did not reach Running");

    cmd_tx.try_send(UiCommand::ToggleSystemProxy).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        if sysproxy.backend().bypass_domains() == vec!["127.0.0.1", "initial.dev.test"] {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        sysproxy.backend().bypass_domains(),
        vec!["127.0.0.1", "initial.dev.test"]
    );

    // 1. Break local source file, update /etc/hosts, and trigger ReloadConfig:
    //    ReloadConfig must fail cleanly, roll back system_hosts + fingerprint, and NOT split
    //    sysproxy bypass ahead of meow core!
    std::fs::remove_file(&local_source).expect("remove source");
    // Corrupt stored profile briefly too so the periodic poll also hits a transient failure.
    std::fs::write(dirs.profile_path(sub_id), "not: [valid: yaml").expect("corrupt profile");
    std::fs::write(
        &hosts_path,
        "127.0.0.1 initial.dev.test\n10.0.0.55 retry.dev.test\n",
    )
    .expect("update hosts");
    cmd_tx.try_send(UiCommand::ReloadConfig).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut saw_reload_err = false;
    while tokio::time::Instant::now() < deadline && !saw_reload_err {
        for ev in drain_events(&ev_rx) {
            if matches!(ev, BackendEvent::Toast(t) if t.level == ToastLevel::Error) {
                saw_reload_err = true;
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        saw_reload_err,
        "ReloadConfig with missing source must emit Error toast"
    );
    // Allow at least 2 FAST_TEST system-hosts poll ticks (200ms each) while profile is broken.
    tokio::time::sleep(Duration::from_millis(450)).await;
    assert_eq!(
        sysproxy.backend().bypass_domains(),
        vec!["127.0.0.1", "initial.dev.test"],
        "failed ReloadConfig and failed hosts hot-apply must NOT split sysproxy bypass from core"
    );

    // 2. Restore profile WITHOUT modifying /etc/hosts again: because fingerprint was NOT poisoned
    //    on transient failure, the periodic watcher must retry and apply `retry.dev.test`!
    std::fs::write(dirs.profile_path(sub_id), valid_yaml).expect("restore profile");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    while tokio::time::Instant::now() < deadline {
        if sysproxy.backend().bypass_domains()
            == vec!["127.0.0.1", "initial.dev.test", "retry.dev.test"]
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert_eq!(
        sysproxy.backend().bypass_domains(),
        vec!["127.0.0.1", "initial.dev.test", "retry.dev.test"],
        "system_hosts watcher must retry after transient failure without touching /etc/hosts again"
    );
    let runtime_yaml = std::fs::read_to_string(&dirs.config_yaml).expect("read config.yaml");
    assert!(
        runtime_yaml.contains("DOMAIN,retry.dev.test,DIRECT"),
        "retried /etc/hosts domain must land in config.yaml:\n{runtime_yaml}"
    );

    cmd_tx.try_send(UiCommand::Quit).expect("send Quit");
    tokio::time::timeout(Duration::from_secs(10), actor)
        .await
        .expect("shutdown timeout")
        .expect("actor join");
}

#[tokio::test]
async fn failed_manual_reload_does_not_consume_the_next_automatic_hosts_update() {
    let (_temp, mut rt, events) = validated_runtime();
    let initial = rt.system_hosts.clone();
    std::fs::write(&rt.system_hosts_path, "192.0.2.1 retry.test\n").unwrap();
    std::fs::create_dir(&rt.dirs.settings_json).unwrap();
    rt.handle_command(UiCommand::ReloadConfig).await;
    assert_eq!(rt.system_hosts, initial);
    assert!(rt.system_hosts_fingerprint.is_none());
    assert!(!rt.dirs.config_yaml.exists());
    assert!(matches!(drain_events(&events).as_slice(), [
        BackendEvent::RouteChanged { selection_complete: false },
        BackendEvent::Toast(notice)
    ] if notice.level == ToastLevel::Error && notice.title.contains("已撤销变更")));

    rt.reload_config(network::Reload::HostsChanged).await;
    assert_eq!(rt.system_hosts.routing_domains, ["retry.test"]);
    assert!(rt.system_hosts_fingerprint.is_some());
    assert!(
        std::fs::read_to_string(&rt.dirs.config_yaml)
            .unwrap()
            .contains("DOMAIN,retry.test,DIRECT")
    );
    assert!(matches!(
        drain_events(&events).as_slice(),
        [
            BackendEvent::RouteChanged {
                selection_complete: false
            },
            BackendEvent::SystemHostsRuleCount(1)
        ]
    ));
    rt.reload_config(network::Reload::HostsChanged).await;
    assert!(events.try_recv().is_err());

    std::fs::remove_dir(&rt.dirs.settings_json).unwrap();
    rt.handle_command(UiCommand::ReloadConfig).await;
    assert!(rt.dirs.settings_json.is_file());
    assert!(matches!(drain_events(&events).as_slice(), [
        BackendEvent::RouteChanged { selection_complete: false },
        BackendEvent::Settings(_),
        BackendEvent::ProxyDialers(_),
        BackendEvent::Toast(notice),
        BackendEvent::SystemHostsRuleCount(1)
    ] if notice.title == "配置已重新载入"));
}
