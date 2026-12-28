use super::*;
use meowoo_model::{RuleRef, RulesSnapshot};
use serde_json::json;

const SUB: &str = "work";
const BASE: &str = "DOMAIN,example.test,DIRECT";
const USER: &str = "DOMAIN,one.test,DIRECT";
const NEW: &str = "DOMAIN,unrelated.test,REJECT";
const PLAIN: &str = "IP-CIDR,10.0.0.0/8,DIRECT";
const LIMITED: &str = "IP-CIDR,10.0.0.0/8,DIRECT,no-resolve";

fn subscription_settings() -> AppSettings {
    AppSettings {
        mixed_port: pick_free_port(),
        subscriptions: vec![SubscriptionMeta {
            id: SUB.into(),
            ..Default::default()
        }],
        active_subscription_id: Some(SUB.into()),
        ..Default::default()
    }
}

fn old_settings() -> AppSettings {
    let mut settings = subscription_settings();
    let overlay = settings.active_rule_overlay_mut();
    overlay.record_append(USER);
    overlay.record_move(
        RuleRef::new(USER, 0),
        RulePlacement::Before {
            anchor: RuleRef::new("MATCH,REJECT", 0),
        },
        &[BASE.into(), "MATCH,REJECT".into()],
    );
    settings
}

fn payloads(snapshot: &RulesSnapshot) -> Vec<&str> {
    snapshot.rules.iter().map(|r| r.payload.as_str()).collect()
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn repairs_lost_fallback_before_first_edit() {
    use meowoo_platform::{InMemoryCredentialStore, InMemorySystemProxy};

    let tmp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(tmp.path().join("app"));
    dirs.ensure_layout().unwrap();
    let Ok(binary) = CoreStore::new(dirs.clone(), None).resolve_binary() else {
        eprintln!("skipping rule handoff: no meow binary installed");
        return;
    };
    let settings = old_settings();
    save_settings(&dirs, &settings).unwrap();
    let profile = format!("proxies: []\nrules: ['{BASE}', 'MATCH,DIRECT']\n");
    atomic_write_private(&dirs.profile_path(SUB), profile.as_bytes()).unwrap();
    let legacy = format!("proxies: []\nrules: ['{BASE}', 'MATCH,DIRECT', '{USER}']\n");
    let yaml = meowoo_core_manager::build_runtime_config_with_overlay(
        &settings,
        OutboundMode::Rule,
        false,
        Some(&legacy),
        None,
    )
    .unwrap();
    atomic_write_private(&dirs.config_yaml, yaml.as_bytes()).unwrap();
    let client = make_core_client(&dirs, ensure_secret_file(&dirs).unwrap());
    let core = ManagedCore::spawn(&binary, &dirs).unwrap();
    let pid = core.pid().unwrap();
    health_check(&client, settings.mixed_port.get(), Duration::from_secs(5))
        .await
        .unwrap();
    let initial = client.rules().await.unwrap();
    assert_eq!(payloads(&initial), ["example.test", "", "one.test"]);
    assert!(initial.rules.iter().enumerate().all(|(i, r)| i == r.index));

    let (cmd, rx) = async_mpsc::channel::<UiCommand>(32);
    let (tx, events) = mpsc::sync_channel(256);
    core.detach_for_update();
    let actor = tokio::spawn(run_backend_with_deps_and_hosts(
        BackendDeps {
            dirs: dirs.clone(),
            settings,
            allow_auto_app_update: false,
            sysproxy: Arc::new(SystemProxyService::new(InMemorySystemProxy::new())),
            helper: isolated_helper(),
            keychain: Arc::new(InMemoryCredentialStore::default()),
            intervals: BackendIntervals::PRODUCTION,
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        dirs.root.join("system-hosts.isolated"),
        true,
        None,
        rx,
        tx,
        Arc::new(Mutex::new(None)),
    ));
    let mut state = meowoo_model::AppState::default();
    state.update_restore = UpdateRestore::Restoring;
    let first_edit = tokio::time::timeout(Duration::from_secs(10), async {
        while state.update_restore.is_active() || state.rules.rules.is_empty() {
            for event in events.try_iter() {
                state.apply_event(event);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        cmd.try_send(UiCommand::AppendRule {
            request_id: 1,
            subscription_id: Some(SUB.into()),
            rule: NEW.into(),
        })
        .unwrap();
        loop {
            for event in events.try_iter() {
                if let BackendEvent::RuleSaved {
                    request_id: 1,
                    index,
                } = event
                {
                    return index;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    let live = client.rules().await;
    let peer = tokio::net::UnixStream::connect(&dirs.control_sock)
        .await
        .unwrap()
        .peer_cred()
        .unwrap();
    cmd.try_send(UiCommand::Quit).unwrap();
    tokio::time::timeout(Duration::from_secs(8), actor)
        .await
        .unwrap()
        .unwrap();
    assert!(!dirs.pid_file.exists() && !dirs.control_sock.exists());
    assert_eq!(state.update_restore, UpdateRestore::Idle);
    assert_eq!(state.core_status.running_pid(), Some(pid));
    assert_eq!(peer.pid(), Some(i32::try_from(pid).unwrap()));
    assert_eq!(first_edit.unwrap(), Some(2));
    assert_eq!(payloads(&state.rules), ["example.test", "one.test", ""]);
    let live = live.unwrap();
    assert_eq!(
        payloads(&live),
        ["example.test", "one.test", "unrelated.test", ""]
    );
    assert_eq!(live.rules[2].proxy, "REJECT");
    assert_eq!(live.rules[3].rule_type, "Match");
    assert_eq!(
        std::fs::read_to_string(dirs.profile_path(SUB)).unwrap(),
        profile
    );
    let saved = crate::load_settings_with_env(&dirs, false, None);
    assert_eq!(
        saved.active_rule_overlay().unwrap().added_rules,
        [USER, NEW]
    );
}

#[tokio::test]
async fn moves_disabled_rules_and_rolls_back_failed_config_write() {
    let tmp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(tmp.path().join("app"));
    dirs.ensure_layout().unwrap();
    let Ok(binary) = CoreStore::new(dirs.clone(), None).resolve_binary() else {
        eprintln!("skipping rule handoff rollback: no meow binary installed");
        return;
    };
    let mut settings = old_settings();
    let second = "DOMAIN,two.test,REJECT";
    let overlay = settings.active_rule_overlay_mut();
    overlay.record_append(second);
    overlay.record_move(
        RuleRef::new(second, 0),
        RulePlacement::Before {
            anchor: RuleRef::new("MATCH,REJECT", 0),
        },
        &[BASE.into(), "MATCH,REJECT".into()],
    );
    overlay.set_disabled(RuleRef::new(USER, 0), true);
    let (emit, _events) = test_emitter();
    let mut rt = isolated_runtime(&dirs, &settings, &Arc::default(), &emit);
    rt.system_hosts.routing_domains.push("host.test".into());
    let profile = format!("rules: ['{BASE}', 'FINAL,REJECT', 'MATCH,DIRECT']\n");
    atomic_write_private(&dirs.profile_path(SUB), profile.as_bytes()).unwrap();
    let legacy =
        format!("rules: ['{BASE}', 'FINAL,REJECT', 'MATCH,DIRECT', '{USER}', '{second}']\n");
    let yaml = meowoo_core_manager::build_runtime_config_with_overlay_and_system_hosts(
        &settings,
        OutboundMode::Rule,
        false,
        Some(&legacy),
        None,
        &rt.system_hosts,
    )
    .unwrap();
    atomic_write_private(&dirs.config_yaml, yaml.as_bytes()).unwrap();
    let client = make_core_client(&dirs, ensure_secret_file(&dirs).unwrap());
    let mut core = ManagedCore::spawn(&binary, &dirs).unwrap();
    health_check(&client, settings.mixed_port.get(), Duration::from_secs(5))
        .await
        .unwrap();
    client.set_rule_disabled(3, true).await.unwrap();
    let before = client.rules().await.unwrap();
    assert_eq!(
        payloads(&before),
        ["host.test", "example.test", "", "one.test", "two.test"]
    );
    let backup = dirs.root.join("backup.yaml");
    std::fs::rename(&dirs.config_yaml, &backup).unwrap();
    std::os::unix::fs::symlink(&backup, &dirs.config_yaml).unwrap();
    let error = rt.sync_adopted_rules(&client, &settings).await.unwrap_err();
    assert!(error.to_string().contains("symlink"), "{error}");
    assert_eq!(
        rule_summary(&client.rules().await.unwrap()),
        rule_summary(&before)
    );
    assert_eq!(std::fs::read_to_string(&backup).unwrap(), yaml);
    std::fs::remove_file(&dirs.config_yaml).unwrap();
    std::fs::rename(&backup, &dirs.config_yaml).unwrap();

    rt.sync_adopted_rules(&client, &settings).await.unwrap();
    let after = client.rules().await.unwrap();
    assert_eq!(
        payloads(&after),
        ["host.test", "example.test", "one.test", "two.test", ""]
    );
    assert!(after.rules[2].extra.disabled);
    assert!(!after.rules[3].extra.disabled);
    let updated =
        format!("rules: ['{BASE}', 'FINAL,REJECT', '{USER}', '{second}', 'MATCH,DIRECT']\n");
    atomic_write_private(&dirs.profile_path(SUB), updated.as_bytes()).unwrap();
    let normal = settings.active_rule_overlay_mut();
    normal.moves.clear();
    normal.added_rules.clear();
    client
        .set_rules_disabled(&[(2, false), (3, true)])
        .await
        .unwrap();
    let unexpected = client.rules().await.unwrap();
    rt.sync_adopted_rules(&client, &settings).await.unwrap();
    assert_eq!(
        rule_summary(&client.rules().await.unwrap()),
        rule_summary(&unexpected)
    );
    client.set_rule_disabled(3, false).await.unwrap();
    rt.sync_adopted_rules(&client, &settings).await.unwrap();
    assert_eq!(
        rule_summary(&client.rules().await.unwrap()),
        rule_summary(&after)
    );
    core.stop_gracefully().await;
    let saved = std::fs::read_to_string(&dirs.config_yaml).unwrap();
    assert_eq!(
        extract_base_rules(Some(&saved)).unwrap(),
        [
            "DOMAIN,host.test,DIRECT",
            BASE,
            "FINAL,REJECT",
            USER,
            second,
            "MATCH,DIRECT"
        ]
    );
    assert!(!dirs.settings_json.exists());
}

pub(in crate::backend) async fn read_request(socket: &mut tokio::net::TcpStream) -> String {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

    let mut reader = BufReader::new(socket).take(64 * 1024);
    let mut request = String::new();
    while !request.ends_with("\r\n\r\n") {
        assert_ne!(reader.read_line(&mut request).await.unwrap(), 0);
    }
    let len = request
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(key, _)| key.eq_ignore_ascii_case("content-length"))
        .map_or(0, |(_, n)| n.trim().parse::<usize>().unwrap());
    assert!(len <= 32 * 1024 * 1024);
    let mut body = vec![0; len];
    reader.into_inner().read_exact(&mut body).await.unwrap();
    request.push_str(&String::from_utf8_lossy(&body));
    request
}

pub(in crate::backend) async fn rule_server(
    mut respond: impl FnMut(&str) -> Option<RulesSnapshot> + Send + 'static,
) -> (CoreClient, tokio::task::JoinHandle<()>) {
    use tokio::io::AsyncWriteExt;

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let client = CoreClient::new(ControlEndpoint::Tcp(listener.local_addr().unwrap()), None);
    let server = tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let (status, body) = match respond(&read_request(&mut socket).await) {
                Some(snapshot) => ("200 OK", serde_json::to_string(&snapshot).unwrap()),
                None => ("503 Service Unavailable", String::new()),
            };
            let reply = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(reply.as_bytes()).await.unwrap();
        }
    });
    (client, server)
}

fn cidr_snapshot() -> RulesSnapshot {
    serde_json::from_value(json!({"rules":[
        {"index":0,"type":"IPCIDR","payload":"10.0.0.0/8","proxy":"DIRECT"},
        {"index":1,"type":"IPCIDR","payload":"10.0.0.0/8","proxy":"DIRECT"}
    ]}))
    .unwrap()
}

fn rule_edits(revision: u64) -> [UiCommand; 3] {
    [
        UiCommand::ToggleRule {
            revision,
            index: 0,
            disabled: true,
        },
        UiCommand::ReorderRule {
            revision,
            from: 0,
            to: 1,
        },
        UiCommand::AppendRule {
            request_id: 2,
            subscription_id: Some(SUB.into()),
            rule: NEW.into(),
        },
    ]
}

#[tokio::test]
async fn handoff_without_overlay_blocks_edits_when_raw_rules_differ() {
    let tmp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(tmp.path().join("app"));
    dirs.ensure_layout().unwrap();
    let settings = subscription_settings();
    save_settings(&dirs, &settings).unwrap();
    let original = std::fs::read(&dirs.settings_json).unwrap();
    let profile = format!("rules: ['{LIMITED}', '{PLAIN}']\n");
    let swapped = format!("rules: ['{PLAIN}', '{LIMITED}']\n");
    let duplicate = format!("{swapped}{profile}");
    atomic_write_private(&dirs.profile_path(SUB), profile.as_bytes()).unwrap();
    let (emit, events) = test_emitter();
    let mut rt = isolated_runtime(&dirs, &settings, &Arc::default(), &emit);
    let writes = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&writes);
    let live = cidr_snapshot();
    let revision = live.edit_revision(Some(SUB));
    let (client, server) = rule_server(move |request| {
        if !request.starts_with("GET /rules ") {
            observed.fetch_add(1, Ordering::SeqCst);
        }
        Some(live.clone())
    })
    .await;
    rt.client = Some(client.clone());
    for yaml in [Some(swapped), Some(duplicate), None] {
        if let Some(raw) = &yaml {
            atomic_write_private(&dirs.config_yaml, raw.as_bytes()).unwrap();
        } else {
            std::fs::remove_file(&dirs.config_yaml).unwrap();
        }
        rt.sync_adopted_rules(&client, &settings).await.unwrap();
        for command in rule_edits(revision) {
            rt.handle_command(command).await;
            assert_eq!(writes.load(Ordering::SeqCst), 0);
            assert!(drain_events(&events).iter().any(|e| matches!(e,
                BackendEvent::Toast(t) if t.title.contains("重新加载配置"))));
            assert_eq!(rt.settings, settings);
            assert_eq!(std::fs::read(&dirs.settings_json).unwrap(), original);
            assert_eq!(std::fs::read_to_string(&dirs.config_yaml).ok(), yaml);
        }
    }
    assert_eq!(
        std::fs::read_to_string(dirs.profile_path(SUB)).unwrap(),
        profile
    );
    server.abort();
}

#[tokio::test]
async fn rejected_providers_do_not_block_edits_or_erase_saved_rules_on_handoff() {
    let tmp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(tmp.path().join("app"));
    dirs.ensure_layout().unwrap();
    let Ok(binary) = CoreStore::new(dirs.clone(), None).resolve_binary() else {
        eprintln!("skipping rejected provider edits: no meow binary installed");
        return;
    };
    let profile = format!(
        "rule-providers: {{news: {{type: http, Type: file, url: 'https://example.org/news'}}}}\nrules: ['{BASE}', 'MATCH,DIRECT']\n"
    );
    let hidden = "AND,((NETWORK,tcp),(RULE-SET,news)),REJECT";
    let mut settings = subscription_settings();
    let overlay = settings.active_rule_overlay_mut();
    overlay.insert_user_rule(hidden, &[BASE.into(), "MATCH,DIRECT".into()]);
    overlay.set_disabled(RuleRef::new(BASE, 0), true);
    save_settings(&dirs, &settings).unwrap();
    atomic_write_private(&dirs.profile_path(SUB), profile.as_bytes()).unwrap();
    let yaml = meowoo_core_manager::build_runtime_config(
        &settings,
        OutboundMode::Rule,
        false,
        Some(&profile),
    )
    .unwrap();
    atomic_write_private(&dirs.config_yaml, yaml.as_bytes()).unwrap();
    let (emit, _events) = test_emitter();
    let mut rt = isolated_runtime(&dirs, &settings, &Arc::default(), &emit);
    let client = make_core_client(&dirs, ensure_secret_file(&dirs).unwrap());
    rt.client = Some(client.clone());
    let mut core = ManagedCore::spawn(&binary, &dirs).unwrap();
    health_check(&client, settings.mixed_port.get(), Duration::from_secs(5))
        .await
        .unwrap();
    rt.sync_adopted_rules(&client, &settings).await.unwrap();
    let initial = client.rules().await.unwrap();
    assert_eq!(payloads(&initial), ["example.test", ""]);
    assert!(initial.rules[0].extra.disabled);
    let append = |rule: &str, request_id| UiCommand::AppendRule {
        request_id,
        subscription_id: Some(SUB.into()),
        rule: rule.into(),
    };
    rt.handle_command(append("RULE-SET,news,DIRECT", 1)).await;
    assert_eq!(
        settings.active_rule_overlay(),
        rt.settings.active_rule_overlay()
    );
    assert_eq!(
        rule_summary(&client.rules().await.unwrap()),
        rule_summary(&initial)
    );
    rt.handle_command(append(NEW, 2)).await;
    let after = client.rules().await.unwrap();
    assert_eq!(payloads(&after), ["example.test", "unrelated.test", ""]);
    assert!(after.rules[0].extra.disabled);
    rt.handle_command(UiCommand::ToggleRule {
        revision: after.edit_revision(Some(SUB)),
        index: 1,
        disabled: true,
    })
    .await;
    assert!(client.rules().await.unwrap().rules[1].extra.disabled);
    core.stop_gracefully().await;
    let saved = crate::load_settings_with_env(&dirs, false, None);
    assert_eq!(
        saved.active_rule_overlay().unwrap().added_rules,
        [hidden, NEW]
    );
    let disk = std::fs::read_to_string(&dirs.config_yaml).unwrap();
    assert_eq!(
        extract_base_rules(Some(&disk)).unwrap(),
        [BASE, NEW, "MATCH,DIRECT"]
    );
}

#[tokio::test]
async fn edits_resume_after_reloading_cidr_rules_and_restarting_the_core() {
    let tmp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(tmp.path().join("app"));
    dirs.ensure_layout().unwrap();
    let Ok(binary) = CoreStore::new(dirs.clone(), None).resolve_binary() else {
        eprintln!("skipping rule handoff edits: no meow binary installed");
        return;
    };
    let settings = subscription_settings();
    let profile = format!("rules: ['{LIMITED}', '{PLAIN}']\n");
    let swapped = format!("rules: ['{PLAIN}', '{LIMITED}']\n");
    atomic_write_private(&dirs.profile_path(SUB), profile.as_bytes()).unwrap();
    let yaml = meowoo_core_manager::build_runtime_config(
        &settings,
        OutboundMode::Rule,
        false,
        Some(&swapped),
    )
    .unwrap();
    atomic_write_private(&dirs.config_yaml, yaml.as_bytes()).unwrap();
    let (emit, _events) = test_emitter();
    let mut rt = isolated_runtime(&dirs, &settings, &Arc::default(), &emit);
    let client = make_core_client(&dirs, ensure_secret_file(&dirs).unwrap());
    rt.client = Some(client.clone());
    let mut core = ManagedCore::spawn(&binary, &dirs).unwrap();
    health_check(&client, settings.mixed_port.get(), Duration::from_secs(5))
        .await
        .unwrap();
    rt.sync_adopted_rules(&client, &settings).await.unwrap();
    let initial = client.rules().await.unwrap();
    assert_eq!(rule_summary(&initial), rule_summary(&cidr_snapshot()));
    let toggle = |snapshot: &RulesSnapshot, index, disabled| UiCommand::ToggleRule {
        revision: snapshot.edit_revision(Some(SUB)),
        index,
        disabled,
    };
    rt.handle_command(toggle(&initial, 0, true)).await;
    assert_eq!(
        rule_summary(&client.rules().await.unwrap()),
        rule_summary(&initial)
    );
    assert!(!dirs.settings_json.exists());

    rt.handle_command(UiCommand::ReloadConfig).await;
    rt.handle_command(toggle(&initial, 0, true)).await;
    assert_eq!(
        rt.settings.active_rule_overlay().unwrap().disabled_rules,
        [RuleRef::new(LIMITED, 0)]
    );
    rt.handle_command(UiCommand::AppendRule {
        request_id: 1,
        subscription_id: Some(SUB.into()),
        rule: NEW.into(),
    })
    .await;
    let added = client.rules().await.unwrap();
    assert_eq!(added.rules[2].payload, "unrelated.test");
    assert!(added.rules[0].extra.disabled && !added.rules[1].extra.disabled);
    rt.handle_command(UiCommand::ReorderRule {
        revision: added.edit_revision(Some(SUB)),
        from: 2,
        to: 0,
    })
    .await;
    let moved = client.rules().await.unwrap();
    assert_eq!(moved.rules[0].payload, "unrelated.test");
    assert!(moved.rules[1].extra.disabled && !moved.rules[2].extra.disabled);
    core.stop_gracefully().await;

    let saved = crate::load_settings_with_env(&dirs, false, None);
    let mut restarted = isolated_runtime(&dirs, &saved, &Arc::default(), &emit);
    restarted.client = Some(client.clone());
    let mut core = ManagedCore::spawn(&binary, &dirs).unwrap();
    health_check(&client, saved.mixed_port.get(), Duration::from_secs(5))
        .await
        .unwrap();
    restarted.sync_adopted_rules(&client, &saved).await.unwrap();
    let restored = client.rules().await.unwrap();
    assert_eq!(rule_summary(&restored), rule_summary(&moved));
    restarted.handle_command(toggle(&restored, 1, false)).await;
    assert!(
        client
            .rules()
            .await
            .unwrap()
            .rules
            .iter()
            .all(|r| !r.extra.disabled)
    );
    core.stop_gracefully().await;
    let yaml = std::fs::read_to_string(&dirs.config_yaml).unwrap();
    assert_eq!(
        extract_base_rules(Some(&yaml)).unwrap(),
        [NEW, LIMITED, PLAIN]
    );
    let saved = crate::load_settings_with_env(&dirs, false, None);
    assert!(
        saved
            .active_rule_overlay()
            .unwrap()
            .disabled_rules
            .is_empty()
    );
}

#[tokio::test]
async fn handoff_checks_raw_rules_before_restoring_missing_disables() {
    let tmp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(tmp.path().join("app"));
    dirs.ensure_layout().unwrap();
    let mut settings = subscription_settings();
    settings
        .active_rule_overlay_mut()
        .set_disabled(RuleRef::new(LIMITED, 0), true);
    let profile = format!("rules: ['{LIMITED}', '{PLAIN}']\n");
    let swapped = format!("rules: ['{PLAIN}', '{LIMITED}']\n");
    atomic_write_private(&dirs.profile_path(SUB), profile.as_bytes()).unwrap();
    let (emit, _events) = test_emitter();
    let rt = isolated_runtime(&dirs, &settings, &Arc::default(), &emit);
    for (yaml, changed) in [(&swapped, false), (&profile, true), (&profile, false)] {
        atomic_write_private(&dirs.config_yaml, yaml.as_bytes()).unwrap();
        let mut live = cidr_snapshot();
        let writes = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&writes);
        let (client, server) = rule_server(move |request| {
            if request.starts_with("GET /rules ") {
                let snapshot = live.clone();
                if changed {
                    live.rules[1].extra.disabled = true;
                }
                return Some(snapshot);
            }
            observed.fetch_add(1, Ordering::SeqCst);
            assert!(request.starts_with("PATCH /rules/disable "));
            live.rules[0].extra.disabled = true;
            Some(live.clone())
        })
        .await;
        let result = rt.sync_adopted_rules(&client, &settings).await;
        let should_restore = yaml == &profile && !changed;
        assert_eq!(writes.load(Ordering::SeqCst), usize::from(should_restore));
        assert_eq!(result.is_ok(), should_restore, "{result:?}");
        assert_eq!(std::fs::read_to_string(&dirs.config_yaml).unwrap(), *yaml);
        server.abort();
    }
}

#[tokio::test]
async fn handoff_retries_only_the_read_after_a_move_and_stops_on_unknown_state() {
    let tmp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(tmp.path().join("app"));
    dirs.ensure_layout().unwrap();
    let settings = old_settings();
    let profile = format!("rules: ['{BASE}', 'MATCH,DIRECT']\n");
    let yaml = format!("rules: ['{BASE}', 'MATCH,DIRECT', '{USER}']\n");
    atomic_write_private(&dirs.profile_path(SUB), profile.as_bytes()).unwrap();
    let (emit, _events) = test_emitter();
    let rt = isolated_runtime(&dirs, &settings, &Arc::default(), &emit);
    for unknown in [false, true] {
        atomic_write_private(&dirs.config_yaml, yaml.as_bytes()).unwrap();
        let mut live: RulesSnapshot = serde_json::from_value(json!({"rules":[
            {"index":0,"type":"Domain","payload":"example.test","proxy":"DIRECT"},
            {"index":1,"type":"Match","proxy":"DIRECT"},
            {"index":2,"type":"Domain","payload":"one.test","proxy":"DIRECT"}
        ]}))
        .unwrap();
        let writes = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&writes);
        let mut fail_read = false;
        let (client, server) = rule_server(move |request| {
            if !request.starts_with("GET /rules ") {
                observed.fetch_add(1, Ordering::SeqCst);
                assert!(request.starts_with("POST /rules/reorder "));
                live.rules.swap(1, 2);
                live.rules[1].index = 1;
                live.rules[2].index = 2;
                live.rules[1].extra.disabled = unknown;
                fail_read = true;
            } else if std::mem::take(&mut fail_read) {
                return None;
            }
            Some(live.clone())
        })
        .await;
        let result = rt.sync_adopted_rules(&client, &settings).await;
        assert_eq!(writes.load(Ordering::SeqCst), 1);
        let saved = std::fs::read_to_string(&dirs.config_yaml).unwrap();
        if unknown {
            assert!(result.is_err());
            assert_eq!(saved, yaml);
        } else {
            result.unwrap();
            assert_eq!(
                extract_base_rules(Some(&saved)).unwrap(),
                [BASE, USER, "MATCH,DIRECT"]
            );
        }
        server.abort();
    }
}

#[tokio::test]
async fn handoff_and_edits_never_write_unknown_lists() {
    let tmp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(tmp.path().join("app"));
    dirs.ensure_layout().unwrap();
    let settings = old_settings();
    save_settings(&dirs, &settings).unwrap();
    let profile = format!("rules: ['{BASE}', 'MATCH,DIRECT']\n");
    let yaml = format!("rules: ['{BASE}', 'MATCH,DIRECT', '{USER}']\n");
    atomic_write_private(&dirs.profile_path(SUB), profile.as_bytes()).unwrap();
    atomic_write_private(&dirs.config_yaml, yaml.as_bytes()).unwrap();
    let (emit, events) = test_emitter();
    let mut rt = isolated_runtime(&dirs, &settings, &Arc::default(), &emit);
    let current: RulesSnapshot = serde_json::from_value(json!({"rules":[
        {"index":0,"type":"Domain","payload":"example.test","proxy":"DIRECT"},
        {"index":1,"type":"Domain","payload":"one.test","proxy":"DIRECT"},
        {"index":2,"type":"Match","proxy":"DIRECT"}
    ]}))
    .unwrap();
    let mut legacy = current.clone();
    legacy.rules.swap(1, 2);
    let responses = Arc::new(Mutex::new(vec![current.clone()]));
    let snapshots = Arc::clone(&responses);
    let writes = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&writes);
    let (client, server) = rule_server(move |request| {
        if !request.starts_with("GET /rules ") {
            observed.fetch_add(1, Ordering::SeqCst);
        }
        let mut states = snapshots.lock().unwrap();
        Some(if states.len() > 1 {
            states.remove(0)
        } else {
            states[0].clone()
        })
    })
    .await;
    rt.client = Some(client.clone());
    rt.sync_adopted_rules(&client, &settings).await.unwrap();
    let mut wrong_target = legacy.clone();
    wrong_target.rules[1].proxy = "REJECT".into();
    let mut wrong_order = legacy.clone();
    wrong_order.rules.swap(0, 1);
    let mut missing = current.clone();
    missing.rules.pop();
    let mut extra = legacy.clone();
    extra.rules.push(current.rules[0].clone());
    let mut disabled = legacy.clone();
    disabled.rules[2].extra.disabled = true;
    let mut disabled_current = current;
    disabled_current.rules[1].extra.disabled = true;
    for mut snapshot in [
        wrong_target,
        wrong_order,
        missing,
        extra,
        disabled,
        disabled_current,
    ] {
        for (i, rule) in snapshot.rules.iter_mut().enumerate() {
            rule.index = i;
        }
        *responses.lock().unwrap() = vec![snapshot.clone()];
        rt.sync_adopted_rules(&client, &settings).await.unwrap();
        let revision = snapshot.edit_revision(Some(SUB));
        for command in rule_edits(revision) {
            rt.handle_command(command).await;
            assert!(
                drain_events(&events).iter().any(|e| matches!(e,
                BackendEvent::Toast(t) if t.title.contains("规则列表已变化"))),
                "{snapshot:?}"
            );
        }
    }
    legacy.rules[1].index = 1;
    legacy.rules[2].index = 2;
    *responses.lock().unwrap() = vec![legacy, RulesSnapshot::default()];
    assert!(rt.sync_adopted_rules(&client, &settings).await.is_err());
    assert_eq!(writes.load(Ordering::SeqCst), 0);
    assert_eq!(rt.settings, settings);
    assert_eq!(crate::load_settings_with_env(&dirs, false, None), settings);
    assert_eq!(std::fs::read_to_string(&dirs.config_yaml).unwrap(), yaml);
    server.abort();
}
