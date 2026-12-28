use super::*;

async fn wait_for_rules_match(
    ev_rx: &mpsc::Receiver<BackendEvent>,
    expected: &[(String, String, String, bool)],
    timeout: Duration,
) -> meowoo_model::RulesSnapshot {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut last = None;
    while tokio::time::Instant::now() < deadline {
        while let Ok(ev) = ev_rx.try_recv() {
            if let BackendEvent::Rules(r) = ev {
                if rule_summary(&r) == expected {
                    return r;
                }
                last = Some(r);
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!(
        "timed out waiting for expected rules {expected:?}; last observed: {:?}",
        last.as_ref().map(rule_summary)
    );
}

#[tokio::test]
async fn live_backend_persists_rule_add_reorder_disable_across_hot_apply_port_rebind_and_restart() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().to_path_buf());
    if CoreStore::new(dirs.clone(), None).resolve_binary().is_err() {
        eprintln!("skipping real meow rule persistence test: no meow binary installed");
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
    let actor = tokio::spawn(run_backend_with_launch(
        BackendLaunch {
            tray_usage: None,
            after_app_update: false,
            dirs: dirs.clone(),
            settings,
            allow_auto_app_update: false,
            helper_policy: HelperEndpointPolicy::DisabledForIsolation {
                reason: "live backend rule persistence test",
            },
            sysproxy_policy: SystemProxyPolicy::DisabledForIsolation {
                reason: "live backend rule persistence test",
            },
            system_hosts_path: dirs.root.join("isolated-etc-hosts"),
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        cmd_rx,
        ev_tx,
        Arc::new(Mutex::new(None)),
    ));

    let initial_expected = vec![("Match".into(), "".into(), "节点选择".into(), false)];
    let original = wait_for_rules_match(&ev_rx, &initial_expected, Duration::from_secs(12)).await;

    // Invalid rule must be rejected by core and never persisted to settings.json.
    cmd_tx
        .try_send(UiCommand::AppendRule {
            request_id: 78,
            subscription_id: None,
            rule: "NOT_A_VALID_RULE".into(),
        })
        .expect("send invalid rule");
    let dl = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut saw_error_toast = false;
    while tokio::time::Instant::now() < dl {
        while let Ok(ev) = ev_rx.try_recv() {
            if let BackendEvent::Toast(t) = ev
                && t.level == ToastLevel::Error
                && t.title.contains("添加规则失败")
            {
                saw_error_toast = true;
            }
        }
        if saw_error_toast {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(saw_error_toast, "invalid rule must emit error toast");
    assert!(
        !dirs.settings_json.exists(),
        "rejected rule must not create/persist settings overlay"
    );

    // Newly added rules are immediately reachable before MATCH.
    cmd_tx
        .try_send(UiCommand::AppendRule {
            request_id: 78,
            subscription_id: None,
            rule: "DOMAIN-SUFFIX,alpha.test,DIRECT".into(),
        })
        .expect("append alpha");
    cmd_tx
        .try_send(UiCommand::AppendRule {
            request_id: 78,
            subscription_id: None,
            rule: "DOMAIN,beta.test,节点选择".into(),
        })
        .expect("append beta");
    let after_append = vec![
        (
            "DomainSuffix".into(),
            "alpha.test".into(),
            "DIRECT".into(),
            false,
        ),
        (
            "Domain".into(),
            "beta.test".into(),
            "节点选择".into(),
            false,
        ),
        ("Match".into(), "".into(), "节点选择".into(), false),
    ];
    let snapshot = wait_for_rules_match(&ev_rx, &after_append, Duration::from_secs(6)).await;
    let revision = snapshot.edit_revision(None);
    for stale in [
        original.edit_revision(None),
        snapshot.edit_revision(Some("other")),
    ] {
        cmd_tx
            .try_send(UiCommand::ToggleRule {
                revision: stale,
                index: 0,
                disabled: true,
            })
            .unwrap();
        let _ = wait_for_rules_match(&ev_rx, &after_append, Duration::from_secs(6)).await;
    }

    cmd_tx
        .try_send(UiCommand::ReorderRule {
            revision,
            from: 1,
            to: 0,
        })
        .expect("reorder beta to top");
    let revision = wait_edited_revision(&ev_rx, None, |rules| {
        rules.first().is_some_and(|r| r.payload == "beta.test")
    })
    .await;
    cmd_tx
        .try_send(UiCommand::ToggleRule {
            revision,
            index: 0,
            disabled: true,
        })
        .expect("disable beta");

    let expected = vec![
        ("Domain".into(), "beta.test".into(), "节点选择".into(), true),
        (
            "DomainSuffix".into(),
            "alpha.test".into(),
            "DIRECT".into(),
            false,
        ),
        ("Match".into(), "".into(), "节点选择".into(), false),
    ];
    let _ = wait_for_rules_match(&ev_rx, &expected, Duration::from_secs(6)).await;

    let secret = std::fs::read_to_string(&dirs.secret_file)
        .expect("read secret")
        .trim()
        .to_string();
    let direct_client = CoreClient::new(
        ControlEndpoint::Unix(dirs.control_sock.clone()),
        Some(secret.clone()),
    );
    assert_eq!(
        rule_summary(&direct_client.rules().await.expect("live /rules")),
        expected
    );

    cmd_tx
        .try_send(UiCommand::SetAllowLan(true))
        .expect("set allow lan");
    let _ = wait_for_rules_match(&ev_rx, &expected, Duration::from_secs(8)).await;
    assert_eq!(
        rule_summary(&direct_client.rules().await.expect("after SetAllowLan")),
        expected,
        "rules must survive SetAllowLan hot_apply_config"
    );

    cmd_tx
        .try_send(UiCommand::ReloadConfig)
        .expect("reload config");
    let dl_reload = tokio::time::Instant::now() + Duration::from_secs(8);
    let mut saw_reloaded = false;
    while tokio::time::Instant::now() < dl_reload {
        while let Ok(ev) = ev_rx.try_recv() {
            if let BackendEvent::Toast(t) = ev
                && t.title.contains("配置已重新载入")
            {
                saw_reloaded = true;
            }
        }
        if saw_reloaded {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(saw_reloaded, "ReloadConfig must succeed");
    assert_eq!(
        rule_summary(&direct_client.rules().await.expect("after ReloadConfig")),
        expected,
        "rules must survive ReloadConfig hot_apply_config"
    );

    cmd_tx
        .try_send(UiCommand::SetMixedPort(port_b))
        .expect("rebind mixed port");
    let dl_port = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut saw_port_b = false;
    while tokio::time::Instant::now() < dl_port {
        while let Ok(ev) = ev_rx.try_recv() {
            if let BackendEvent::ActivePort(p) = ev
                && p == port_b
            {
                saw_port_b = true;
            }
        }
        if saw_port_b {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(saw_port_b, "SetMixedPort must rebind to port_b");
    assert_eq!(
        rule_summary(&direct_client.rules().await.expect("after port rebind")),
        expected,
        "rules must survive SetMixedPort core restart"
    );

    cmd_tx.try_send(UiCommand::Quit).expect("quit session 1");
    tokio::time::timeout(Duration::from_secs(6), actor)
        .await
        .expect("session 1 shutdown timeout")
        .expect("session 1 panic");
    assert!(!dirs.pid_file.exists());
    assert!(!dirs.control_sock.exists());

    let reloaded_settings: AppSettings = serde_json::from_str(
        &std::fs::read_to_string(&dirs.settings_json).expect("read settings.json"),
    )
    .expect("parse persisted settings.json");
    assert!(reloaded_settings.active_rule_overlay().is_some());

    let (cmd_tx2, cmd_rx2) = async_mpsc::channel::<UiCommand>(32);
    let (ev_tx2, ev_rx2) = mpsc::sync_channel::<BackendEvent>(256);
    let actor2 = tokio::spawn(run_backend_with_launch(
        BackendLaunch {
            tray_usage: None,
            after_app_update: false,
            dirs: dirs.clone(),
            settings: reloaded_settings,
            allow_auto_app_update: false,
            helper_policy: HelperEndpointPolicy::DisabledForIsolation {
                reason: "live backend rule persistence restart",
            },
            sysproxy_policy: SystemProxyPolicy::DisabledForIsolation {
                reason: "live backend rule persistence restart",
            },
            system_hosts_path: dirs.root.join("isolated-etc-hosts"),
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        cmd_rx2,
        ev_tx2,
        Arc::new(Mutex::new(None)),
    ));

    let restarted_rules = wait_for_rules_match(&ev_rx2, &expected, Duration::from_secs(12)).await;
    assert_eq!(rule_summary(&restarted_rules), expected);
    let direct_after_restart = direct_client
        .rules()
        .await
        .expect("direct /rules after restart");
    assert_eq!(
        rule_summary(&direct_after_restart),
        expected,
        "live /rules API after full app restart must match pre-restart state exactly"
    );

    cmd_tx2.try_send(UiCommand::Quit).expect("quit session 2");
    tokio::time::timeout(Duration::from_secs(6), actor2)
        .await
        .expect("session 2 shutdown timeout")
        .expect("session 2 panic");
    assert!(!dirs.pid_file.exists());
    assert!(!dirs.control_sock.exists());
}

#[tokio::test]
async fn live_backend_isolates_rule_overlays_per_subscription_and_preserves_across_switch_and_refresh()
 {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().to_path_buf());
    if CoreStore::new(dirs.clone(), None).resolve_binary().is_err() {
        eprintln!("skipping real meow subscription overlay test: no meow binary installed");
        return;
    }
    dirs.ensure_layout().expect("layout");

    let sub_a_yaml = "# original profile A comment\nproxies: []\nproxy-groups:\n  - name: 节点选择\n    type: select\n    proxies: [DIRECT]\nrules:\n  - FINAL,节点选择\n  - DOMAIN-SUFFIX,alpha.test,DIRECT\n  - DOMAIN,beta.test,节点选择\n  - MATCH,节点选择\n";
    let sub_b_yaml = "# original profile B comment\nproxies: []\nproxy-groups:\n  - name: 节点选择\n    type: select\n    proxies: [DIRECT]\nrules:\n  - DOMAIN-SUFFIX,gamma.test,DIRECT\n  - MATCH,节点选择\n";
    let sub_a_path = tmp.path().join("import-a.yaml");
    let sub_b_path = tmp.path().join("import-b.yaml");
    std::fs::write(&sub_a_path, sub_a_yaml).expect("write import-a");
    std::fs::write(&sub_b_path, sub_b_yaml).expect("write import-b");

    let settings = AppSettings {
        mixed_port: pick_free_port(),
        ..AppSettings::default()
    };
    let (cmd_tx, cmd_rx) = async_mpsc::channel::<UiCommand>(32);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
    let actor = tokio::spawn(run_backend_with_launch(
        BackendLaunch {
            tray_usage: None,
            after_app_update: false,
            dirs: dirs.clone(),
            settings,
            allow_auto_app_update: false,
            helper_policy: HelperEndpointPolicy::DisabledForIsolation {
                reason: "live backend subscription overlay test",
            },
            sysproxy_policy: SystemProxyPolicy::DisabledForIsolation {
                reason: "live backend subscription overlay test",
            },
            system_hosts_path: dirs.root.join("isolated-etc-hosts"),
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        cmd_rx,
        ev_tx,
        Arc::new(Mutex::new(None)),
    ));

    let _ = wait_for_rules_match(
        &ev_rx,
        &[("Match".into(), "".into(), "节点选择".into(), false)],
        Duration::from_secs(12),
    )
    .await;

    cmd_tx
        .try_send(UiCommand::AddLocalProfile {
            name: "Sub A".into(),
            path: sub_a_path.to_string_lossy().into_owned(),
        })
        .expect("import sub A");
    let sub_a_initial = vec![
        (
            "DomainSuffix".into(),
            "alpha.test".into(),
            "DIRECT".into(),
            false,
        ),
        (
            "Domain".into(),
            "beta.test".into(),
            "节点选择".into(),
            false,
        ),
        ("Match".into(), "".into(), "节点选择".into(), false),
    ];
    let _ = wait_for_rules_match(&ev_rx, &sub_a_initial, Duration::from_secs(10)).await;

    let persisted_after_a: AppSettings = serde_json::from_str(
        &std::fs::read_to_string(&dirs.settings_json).expect("read settings after A"),
    )
    .expect("parse settings after A");
    let id_a = persisted_after_a
        .active_subscription_id
        .clone()
        .expect("active sub A id");

    // Ensure unique timestamp suffix before importing profile B.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    cmd_tx
        .try_send(UiCommand::AddLocalProfile {
            name: "Sub B".into(),
            path: sub_b_path.to_string_lossy().into_owned(),
        })
        .expect("import sub B");
    let sub_b_clean = vec![
        (
            "DomainSuffix".into(),
            "gamma.test".into(),
            "DIRECT".into(),
            false,
        ),
        ("Match".into(), "".into(), "节点选择".into(), false),
    ];
    let _ = wait_for_rules_match(&ev_rx, &sub_b_clean, Duration::from_secs(10)).await;
    let persisted_after_b: AppSettings = serde_json::from_str(
        &std::fs::read_to_string(&dirs.settings_json).expect("read settings after B"),
    )
    .expect("parse settings after B");
    let id_b = persisted_after_b
        .active_subscription_id
        .clone()
        .expect("active sub B id");
    assert_ne!(id_a, id_b);

    cmd_tx
        .try_send(UiCommand::SwitchSubscription(id_a.clone()))
        .expect("switch to A");
    let _ = wait_for_rules_match(&ev_rx, &sub_a_initial, Duration::from_secs(10)).await;

    cmd_tx
        .try_send(UiCommand::AppendRule {
            request_id: 78,
            subscription_id: Some(id_a.clone()),
            rule: "DOMAIN-SUFFIX,only-a.test,DIRECT".into(),
        })
        .expect("append only-a");
    let revision = wait_edited_revision(&ev_rx, Some(&id_a), |rules| {
        rules.get(2).is_some_and(|r| r.payload == "only-a.test")
    })
    .await;
    cmd_tx
        .try_send(UiCommand::ReorderRule {
            revision,
            from: 2,
            to: 0,
        })
        .expect("move only-a to top");
    let revision = wait_edited_revision(&ev_rx, Some(&id_a), |rules| {
        rules.first().is_some_and(|r| r.payload == "only-a.test")
    })
    .await;
    cmd_tx
        .try_send(UiCommand::ToggleRule {
            revision,
            index: 2,
            disabled: true,
        })
        .expect("disable beta.test");

    let sub_a_modified = vec![
        (
            "DomainSuffix".into(),
            "only-a.test".into(),
            "DIRECT".into(),
            false,
        ),
        (
            "DomainSuffix".into(),
            "alpha.test".into(),
            "DIRECT".into(),
            false,
        ),
        ("Domain".into(), "beta.test".into(), "节点选择".into(), true),
        ("Match".into(), "".into(), "节点选择".into(), false),
    ];
    let _ = wait_for_rules_match(&ev_rx, &sub_a_modified, Duration::from_secs(8)).await;

    // Original profile A YAML must remain byte-for-byte intact.
    let stored_a = std::fs::read_to_string(dirs.profile_path(&id_a)).expect("read profile A");
    assert_eq!(stored_a, sub_a_yaml);

    // The native menu needs the new policy even with no window running.
    cmd_tx
        .try_send(UiCommand::SetUiVisibility {
            main_visible: false,
            popover_visible: false,
        })
        .unwrap();
    cmd_tx
        .try_send(UiCommand::SwitchSubscription(id_b.clone()))
        .expect("switch to B");
    let _ = wait_for_rules_match(&ev_rx, &sub_b_clean, Duration::from_secs(10)).await;

    cmd_tx
        .try_send(UiCommand::SetUiVisibility {
            main_visible: true,
            popover_visible: false,
        })
        .unwrap();
    cmd_tx
        .try_send(UiCommand::SwitchSubscription(id_a.clone()))
        .expect("switch back to A");
    let _ = wait_for_rules_match(&ev_rx, &sub_a_modified, Duration::from_secs(10)).await;

    let sub_a_v2 = "# updated profile A v2\nproxies: []\nrule-providers:\n  incomplete: {type: http}\nproxy-groups:\n  - name: 节点选择\n    type: select\n    proxies: [DIRECT]\nrules:\n  - RULE-SET,incomplete,DIRECT\n  - DOMAIN,upstream-v2.test,DIRECT\n  - DOMAIN,beta.test,节点选择\n  - FINAL,节点选择\n  - MATCH,节点选择\n";
    std::fs::write(&sub_a_path, sub_a_v2).expect("write updated external sub A v2");
    cmd_tx
        .try_send(UiCommand::ReloadConfig)
        .expect("reload updated sub A");
    let sub_a_v2_merged = vec![
        (
            "DomainSuffix".into(),
            "only-a.test".into(),
            "DIRECT".into(),
            false,
        ),
        (
            "Domain".into(),
            "upstream-v2.test".into(),
            "DIRECT".into(),
            false,
        ),
        ("Domain".into(), "beta.test".into(), "节点选择".into(), true),
        ("Match".into(), "".into(), "节点选择".into(), false),
    ];
    let _ = wait_for_rules_match(&ev_rx, &sub_a_v2_merged, Duration::from_secs(10)).await;

    cmd_tx
        .try_send(UiCommand::DeleteSubscription(id_a.clone()))
        .expect("delete sub A");
    let b = wait_for_rules_match(&ev_rx, &sub_b_clean, Duration::from_secs(10)).await;
    cmd_tx
        .try_send(UiCommand::ToggleRule {
            revision: b.edit_revision(Some(&id_b)),
            index: 1,
            disabled: true,
        })
        .unwrap();
    let mut expected = sub_b_clean.clone();
    expected[1].3 = true;
    wait_for_rules_match(&ev_rx, &expected, Duration::from_secs(6)).await;
    cmd_tx
        .try_send(UiCommand::AppendRule {
            request_id: 79,
            subscription_id: Some(id_b.clone()),
            rule: "FINAL,DIRECT".into(),
        })
        .unwrap();
    expected.push(("Match".into(), String::new(), "DIRECT".into(), false));
    wait_for_rules_match(&ev_rx, &expected, Duration::from_secs(6)).await;
    cmd_tx.try_send(UiCommand::ReloadConfig).unwrap();
    wait_for_rules_match(&ev_rx, &expected, Duration::from_secs(6)).await;
    let final_settings: AppSettings = serde_json::from_str(
        &std::fs::read_to_string(&dirs.settings_json).expect("read final settings"),
    )
    .expect("parse final settings");
    assert!(
        !final_settings.subscription_states.contains_key(&id_a),
        "deleted subscription overlay must be pruned"
    );

    cmd_tx.try_send(UiCommand::Quit).expect("quit");
    tokio::time::timeout(Duration::from_secs(6), actor)
        .await
        .expect("shutdown timeout")
        .expect("panic");
}
