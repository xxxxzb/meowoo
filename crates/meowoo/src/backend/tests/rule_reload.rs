use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RuleReloadCase {
    RefreshIgnoredDisable,
    SwitchWrongOrder,
    ReloadRejectedDisable,
    DroppedReply,
    HostsIgnoredDisable,
    HostsRejectedDisable,
    StartupIgnoredDisable,
    RollbackIgnoredDisable,
    NoOverlay,
}

async fn exercise_rule_reload(case: RuleReloadCase) {
    use RuleReloadCase::*;
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use serde_json::json;
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};

    let temp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(temp.path().into());
    dirs.ensure_layout().unwrap();
    if CoreStore::new(dirs.clone(), None).resolve_binary().is_err() {
        eprintln!("skipping rule reload: no meow validator installed");
        return;
    }
    let profile =
        "proxies: []\nrules: ['MATCH,REJECT', 'DOMAIN,old.test,DIRECT', 'MATCH,DIRECT']\n";
    let updated = profile.replace("old.test", "new.test");
    std::fs::write(dirs.profile_path("old"), profile).unwrap();
    std::fs::write(dirs.profile_path("next"), &updated).unwrap();
    let mut initial = AppSettings {
        active_subscription_id: Some("old".into()),
        subscriptions: ["old", "next"]
            .map(|id| SubscriptionMeta {
                id: id.into(),
                kind: SubscriptionKind::LocalFile,
                ..Default::default()
            })
            .into(),
        ..Default::default()
    };
    if case != NoOverlay {
        initial
            .active_rule_overlay_mut()
            .set_disabled(meowoo_model::RuleRef::new("MATCH,REJECT", 0), true);
    }
    let command = match case {
        RefreshIgnoredDisable | DroppedReply => {
            let source = dirs.root.join("source.yaml");
            std::fs::write(&source, &updated).unwrap();
            write_local_profile_source(&dirs, "old", &source).unwrap();
            UiCommand::RefreshSubscription("old".into())
        }
        SwitchWrongOrder => {
            initial
                .subscription_states
                .entry("next".into())
                .or_default()
                .rule_overlay
                .get_or_insert_default()
                .record_move(
                    meowoo_model::RuleRef::new("DOMAIN,new.test,DIRECT", 0),
                    RulePlacement::Top,
                    &extract_base_rules(Some(&updated)).unwrap(),
                );
            UiCommand::SwitchSubscription("next".into())
        }
        _ => UiCommand::ReloadConfig,
    };
    save_settings(&dirs, &initial).unwrap();
    let original_yaml = meowoo_core_manager::build_runtime_config(
        &initial,
        OutboundMode::Rule,
        false,
        Some(profile),
    )
    .unwrap();
    atomic_write_private(&dirs.config_yaml, original_yaml.as_bytes()).unwrap();

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let client = CoreClient::new(ControlEndpoint::Tcp(listener.local_addr().unwrap()), None);
    let reloads = Arc::new(Mutex::new(Vec::new()));
    let applied = Arc::clone(&reloads);
    let reads = Arc::new(AtomicUsize::new(0));
    let gets = Arc::clone(&reads);
    let server = tokio::spawn(async move {
        let mut rows = vec![
            json!({"type":"Match","proxy":"REJECT"}),
            json!({"type":"Domain","payload":"old.test","proxy":"DIRECT"}),
            json!({"type":"Match","proxy":"DIRECT"}),
        ];
        // The live domain is disabled too, independently of the saved overlay.
        if !matches!(case, NoOverlay | StartupIgnoredDisable) {
            rows[0]["extra"]["disabled"] = true.into();
            rows[1]["extra"]["disabled"] = true.into();
        }
        let mut loads = 0;
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let mut request = String::new();
            stream.read_line(&mut request).await.unwrap();
            let mut length = 0;
            loop {
                let mut header = String::new();
                if stream.read_line(&mut header).await.unwrap() == 0 || header.trim().is_empty() {
                    break;
                }
                if let Some((key, value)) = header.split_once(':')
                    && key.eq_ignore_ascii_case("content-length")
                {
                    length = value.trim().parse().unwrap();
                }
            }
            let mut bytes = vec![0; length];
            stream.read_exact(&mut bytes).await.unwrap();
            let mut status = 200;
            let mut body = json!({});
            if request.starts_with("GET /rules ") {
                gets.fetch_add(1, Ordering::SeqCst);
                body = json!({"rules": rows});
            } else if request.starts_with("PUT /configs") {
                let config: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                let yaml = String::from_utf8(
                    STANDARD
                        .decode(config["payload"].as_str().unwrap())
                        .unwrap(),
                )
                .unwrap();
                if rows.len() == 4 {
                    rows.remove(0);
                }
                rows[1]["payload"] = if yaml.contains("new.test") {
                    "new.test"
                } else {
                    "old.test"
                }
                .into();
                for row in &mut rows {
                    row["extra"]["disabled"] = false.into();
                }
                if yaml.contains("hosts.dev.test") {
                    rows.insert(
                        0,
                        json!({"type":"Domain","payload":"hosts.dev.test","proxy":"DIRECT"}),
                    );
                }
                applied.lock().unwrap().push(yaml);
                loads += 1;
                if loads == 1 && case == DroppedReply {
                    continue;
                }
            } else if request.starts_with("PATCH /rules/disable") {
                if loads == 1 && matches!(case, ReloadRejectedDisable | HostsRejectedDisable) {
                    status = 503;
                } else if loads == 2 && case != RollbackIgnoredDisable {
                    let patch: std::collections::BTreeMap<usize, bool> =
                        serde_json::from_slice(&bytes).unwrap();
                    for (i, disabled) in patch {
                        rows[i]["extra"]["disabled"] = disabled.into();
                    }
                }
            }
            let reply = format!(
                "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.to_string().len()
            );
            stream.write_all(reply.as_bytes()).await.unwrap();
        }
    });

    let (emit, rx) = test_emitter();
    let mut rt = isolated_runtime(&dirs, &initial, &Arc::default(), &emit);
    rt.client = Some(client.clone());
    rt.streams.visibility = UiVisibility {
        main_visible: false,
        popover_visible: false,
    };
    if case == StartupIgnoredDisable {
        assert!(!rt.replay_rules(&client).await);
        assert!(rx.try_iter().any(
            |e| matches!(e, BackendEvent::Toast(t) if t.title.contains("未能恢复停用的规则"))
        ));
        assert!(reads.load(Ordering::SeqCst) >= 4);
        server.abort();
        return;
    }
    let hosts = matches!(case, HostsIgnoredDisable | HostsRejectedDisable);
    if hosts {
        std::fs::write(&rt.system_hosts_path, "10.0.0.1 hosts.dev.test\n").unwrap();
        rt.reload_config(network::Reload::HostsChanged).await;
        assert!(rt.system_hosts.routing_domains.is_empty());
        assert!(rt.system_hosts_fingerprint.is_none());
    } else {
        rt.handle_command(command).await;
    }
    let events = drain_events(&rx);
    let configs = reloads.lock().unwrap().clone();
    if case == NoOverlay {
        assert_eq!(configs.len(), 1, "{events:?}");
        assert_eq!(reads.load(Ordering::SeqCst), 1);
        assert!(
            events
                .iter()
                .any(|ev| matches!(ev, BackendEvent::Toast(t) if t.level == ToastLevel::Success))
        );
    } else {
        assert_eq!(configs.len(), 2, "{case:?}: {events:?}");
        assert_eq!(configs[1], original_yaml);
        if matches!(
            case,
            RefreshIgnoredDisable | SwitchWrongOrder | DroppedReply
        ) {
            assert!(configs[0].contains("new.test"));
        } else if hosts {
            assert!(configs[0].contains("hosts.dev.test"));
            assert!(
                reads.load(Ordering::SeqCst) >= if case == HostsIgnoredDisable { 5 } else { 4 }
            );
        }
        assert_eq!(rt.settings, initial);
        assert_eq!(crate::load_settings_with_env(&dirs, false, None), initial);
        assert_eq!(
            std::fs::read_to_string(&dirs.config_yaml).unwrap(),
            original_yaml
        );
        assert_eq!(
            std::fs::read_to_string(dirs.profile_path("old")).unwrap(),
            profile
        );
        let failed = case == RollbackIgnoredDisable;
        let title = if failed {
            "恢复配置均失败"
        } else {
            "已撤销变更"
        };
        if !hosts {
            let stage = if case == DroppedReply {
                "应用配置"
            } else {
                "应用规则"
            };
            assert!(events.iter().any(|ev| matches!(ev, BackendEvent::Toast(t)
                if t.level == ToastLevel::Error && t.title.contains(stage) && t.title.contains(title))), "{case:?}: {events:?}");
        }
        for event in events {
            match event {
                BackendEvent::Toast(t) => {
                    assert_ne!(t.level, ToastLevel::Success);
                    assert!(!failed || !t.title.contains("已撤销"));
                }
                BackendEvent::Settings(s) => assert_eq!(*s, initial),
                BackendEvent::Subscriptions(_, id) => assert_eq!(id.as_deref(), Some("old")),
                _ => {}
            }
        }
        let live = client.rules().await.unwrap().rules;
        assert_eq!(live[1].payload, "old.test");
        assert_eq!(
            live.iter().map(|r| r.extra.disabled).collect::<Vec<_>>(),
            [!failed, !failed, false]
        );
    }
    server.abort();
}

#[tokio::test]
async fn rule_overlay_failure_aborts_refresh_switch_and_reload_and_verifies_rollback() {
    for case in [
        RuleReloadCase::RefreshIgnoredDisable,
        RuleReloadCase::SwitchWrongOrder,
        RuleReloadCase::ReloadRejectedDisable,
        RuleReloadCase::RollbackIgnoredDisable,
    ] {
        exercise_rule_reload(case).await;
    }
}

#[tokio::test]
async fn rule_reload_recovers_after_lost_reply_and_failed_hosts_sync() {
    for case in [
        RuleReloadCase::DroppedReply,
        RuleReloadCase::HostsIgnoredDisable,
        RuleReloadCase::HostsRejectedDisable,
        RuleReloadCase::StartupIgnoredDisable,
    ] {
        exercise_rule_reload(case).await;
    }
}

#[tokio::test]
async fn rule_reload_without_overlay_only_reads_the_existing_rollback_snapshot() {
    exercise_rule_reload(RuleReloadCase::NoOverlay).await;
}

#[tokio::test]
async fn live_rule_write_failures_restore_order_disabled_bits_and_both_files() {
    let temp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(temp.path().into());
    dirs.ensure_layout().unwrap();
    let Ok(binary) = CoreStore::new(dirs.clone(), None).resolve_binary() else {
        eprintln!("skipping live rule rollback: no meow binary installed");
        return;
    };
    let mut initial = AppSettings {
        mixed_port: pick_free_port(),
        ..Default::default()
    };
    let old = "DOMAIN,old.test,DIRECT";
    let overlay = initial.active_rule_overlay_mut();
    overlay.insert_user_rule(old, &extract_base_rules(None).unwrap());
    overlay.set_disabled(meowoo_model::RuleRef::new(old, 0), true);
    save_settings(&dirs, &initial).unwrap();
    let settings_bytes = std::fs::read(&dirs.settings_json).unwrap();
    let yaml = meowoo_core_manager::build_runtime_config(&initial, OutboundMode::Rule, false, None)
        .unwrap();
    atomic_write_private(&dirs.config_yaml, yaml.as_bytes()).unwrap();
    let client = make_core_client(&dirs, ensure_secret_file(&dirs).unwrap());
    let mut core = ManagedCore::spawn(&binary, &dirs).unwrap();
    health_check(&client, initial.mixed_port.get(), Duration::from_secs(5))
        .await
        .unwrap();
    client.set_rule_disabled(0, true).await.unwrap();
    let snapshot = client.rules().await.unwrap();
    let revision = snapshot.edit_revision(None);
    let before = rule_summary(&snapshot);
    assert!(before[0].3);
    let (emit, rx) = test_emitter();
    let mut rt = isolated_runtime(&dirs, &initial, &Arc::default(), &emit);
    rt.client = Some(client.clone());
    for path in [&dirs.config_yaml, &dirs.settings_json] {
        let backup = path.with_extension("bak");
        std::fs::rename(path, &backup).unwrap();
        std::os::unix::fs::symlink(&backup, path).unwrap();
        let mut commands = vec![
            UiCommand::AppendRule {
                request_id: 78,
                subscription_id: None,
                rule: "DOMAIN,new.test,DIRECT".into(),
            },
            UiCommand::ReorderRule {
                revision,
                from: 0,
                to: 1,
            },
        ];
        if path == &dirs.settings_json {
            commands.push(UiCommand::ToggleRule {
                revision,
                index: 0,
                disabled: false,
            });
        }
        for cmd in commands {
            let adding = matches!(cmd, UiCommand::AppendRule { .. });
            rt.handle_command(cmd).await;
            let events = drain_events(&rx);
            assert!(events.iter().any(|e| matches!(e, BackendEvent::Toast(t) if t.level == ToastLevel::Error && t.title.contains("已恢复原规则") && t.detail.as_deref().is_some_and(|d| d.contains("symlink")))), "{events:?}");
            assert!(
                !events
                    .iter()
                    .any(|e| matches!(e, BackendEvent::Toast(t) if t.level == ToastLevel::Success))
            );
            if adding {
                assert!(
                    events
                        .iter()
                        .any(|e| matches!(e, BackendEvent::RuleSaved { index: None, .. }))
                );
            }
            assert_eq!(rule_summary(&client.rules().await.unwrap()), before);
            assert_eq!(rt.settings, initial);
            assert_eq!(std::fs::read(&dirs.settings_json).unwrap(), settings_bytes);
            assert_eq!(std::fs::read_to_string(&dirs.config_yaml).unwrap(), yaml);
        }
        std::fs::remove_file(path).unwrap();
        std::fs::rename(backup, path).unwrap();
    }
    core.stop_gracefully().await;
}

#[tokio::test]
async fn rule_append_rollback_never_claims_recovery_when_disable_patch_is_ignored() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let temp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(temp.path().into());
    dirs.ensure_layout().unwrap();
    let (emit, rx) = test_emitter();
    let mut initial = AppSettings::default();
    let base = extract_base_rules(None).unwrap();
    initial
        .active_rule_overlay_mut()
        .set_disabled(meowoo_model::RuleRef::new(&base[0], 0), true);
    let mut rt = isolated_runtime(&dirs, &initial, &Arc::default(), &emit);
    std::fs::create_dir(&dirs.settings_json).unwrap();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    rt.client = Some(CoreClient::new(
        ControlEndpoint::Tcp(listener.local_addr().unwrap()),
        None,
    ));
    let server = tokio::spawn(async move {
        let mut rows =
            vec![serde_json::json!({"type":"Match","proxy":"节点选择","extra":{"disabled":true}})];
        loop {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0; 16384];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            let body = if req.starts_with("GET /rules ") {
                serde_json::json!({"rules":rows}).to_string()
            } else {
                if req.starts_with("POST /rules/append") {
                    rows.push(
                        serde_json::json!({"type":"Domain","payload":"new.test","proxy":"DIRECT"}),
                    );
                } else if req.starts_with("PUT /configs") {
                    rows.truncate(1);
                    rows[0]["extra"]["disabled"] = false.into();
                }
                String::new()
            };
            let reply = format!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(reply.as_bytes()).await.unwrap();
        }
    });
    rt.handle_command(UiCommand::AppendRule {
        request_id: 78,
        subscription_id: None,
        rule: "DOMAIN,new.test,DIRECT".into(),
    })
    .await;
    let events = drain_events(&rx);
    assert!(events.iter().any(|e| matches!(e, BackendEvent::Toast(t) if t.level == ToastLevel::Error && t.title.contains("无法恢复原规则") && t.detail.as_deref().is_some_and(|d| d.contains("禁用状态")))), "{events:?}");
    assert!(!events.iter().any(|e| matches!(e, BackendEvent::Toast(t) if t.title.contains("已恢复") || t.level == ToastLevel::Success)));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, BackendEvent::RuleSaved { index: None, .. }))
    );
    assert_eq!(rt.settings, initial);
    assert!(!dirs.config_yaml.exists());
    server.abort();
}

#[tokio::test]
async fn adoption_never_reenables_foreign_disables_or_patches_an_unstable_list() {
    use meowoo_model::{RuleRef, RulesSnapshot};
    let (_temp, mut rt, _events) = validated_runtime();
    rt.system_hosts.routing_domains.push("local.test".into());
    rt.settings
        .active_rule_overlay_mut()
        .set_disabled(RuleRef::new("MATCH,节点选择", 0), true);
    let yaml = rt.render_active(None, false).unwrap();
    std::fs::write(&rt.dirs.config_yaml, &yaml).unwrap();
    for foreign in [true, false] {
        let mut live: RulesSnapshot = serde_json::from_value(serde_json::json!({"rules":[
            {"index":0,"type":"Domain","payload":"local.test","proxy":"DIRECT","extra":{"disabled":foreign}},
            {"index":1,"type":"Match","proxy":"节点选择"}
        ]})).unwrap();
        let reads = Arc::new(AtomicUsize::new(0));
        let count = reads.clone();
        let (client, server) = live_backend_update_rules::rule_server(move |request| {
            assert!(request.starts_with("GET /rules "));
            if count.fetch_add(1, Ordering::SeqCst) > 0 {
                live.rules[1].index = 0;
            }
            Some(live.clone())
        })
        .await;
        let result = rt.sync_adopted_rules(&client, &rt.settings).await;
        server.abort();
        if foreign {
            result.unwrap();
            assert_eq!(reads.load(Ordering::SeqCst), 1);
        } else {
            assert!(result.unwrap_err().to_string().contains("禁用状态"));
            assert_eq!(reads.load(Ordering::SeqCst), 2);
        }
        assert_eq!(std::fs::read_to_string(&rt.dirs.config_yaml).unwrap(), yaml);
    }
}

#[tokio::test]
async fn rule_undo_history_survives_reload_but_stops_at_a_new_profile_revision() {
    use meowoo_core_manager::config_gen::RuleSource;
    use meowoo_model::{RulePlacement, RuleRef};
    let temp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(temp.path().into());
    dirs.ensure_layout().unwrap();
    let (emit, _rx) = test_emitter();
    let mut settings = AppSettings {
        active_subscription_id: Some("daily".into()),
        subscriptions: vec![SubscriptionMeta {
            id: "daily".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    let first = "proxies: [{name: edge, type: http, server: edge.example.org, port: 8080}]
rule-providers:
  feed: {type: file, path: ../disallowed}
rules: ['DOMAIN,a.test,DIRECT','RULE-SET,feed,REJECT','DOMAIN,b.test,DIRECT','MATCH,DIRECT']
";
    let source = RuleSource::parse(Some(first)).unwrap();
    let b = RuleRef::new("DOMAIN,b.test,DIRECT", 0);
    source.record_move(settings.active_rule_overlay_mut(), b, RulePlacement::Top);
    let before = settings.active_rule_overlay().unwrap().moves.clone();
    settings.active_subscription_id = None;
    let wire =
        |s: &AppSettings| serde_json::to_value(s.rule_overlay_for(Some("daily")).unwrap()).unwrap();
    assert_eq!(wire(&settings)["filtered_moves"], 1);
    let mut rt = isolated_runtime(&dirs, &settings, &Default::default(), &emit);
    std::fs::write(dirs.profile_path("daily"), first).unwrap();
    assert!(
        rt.commit_profile_refresh("daily", first, settings.clone())
            .await
    );
    assert_eq!(wire(&rt.settings)["filtered_moves"], 1);
    let changed = first.replace("../disallowed", "providers/approved");
    assert!(rt.commit_profile_refresh("daily", &changed, settings).await);
    assert!(wire(&rt.settings).get("filtered_moves").is_none());
    assert_eq!(
        rt.settings.rule_overlay_for(Some("daily")).unwrap().moves,
        before
    );
}
