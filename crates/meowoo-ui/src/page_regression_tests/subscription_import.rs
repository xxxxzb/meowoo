use super::*;
use meowoo_model::{SubscriptionPreview, SubscriptionSourceInputKind as Kind};

fn next_preview(rx: &mpsc::Receiver<UiCommand>, expected: &str) -> u64 {
    let UiCommand::PreviewSubscription { request_id, source } =
        rx.try_recv().expect("preview command")
    else {
        panic!("a preview must come before any import");
    };
    assert_eq!(source, expected);
    assert!(rx.try_recv().is_err());
    request_id
}

fn deliver(
    rt: &mut Runtime<UiState>,
    tx: &mpsc::SyncSender<BackendEvent>,
    event: BackendEvent,
    t: f64,
) {
    tx.send(event).unwrap();
    rt.update(|st, _| {
        st.drain_backend_events();
    });
    rt.frame(t);
}

fn key(rt: &mut Runtime<UiState>, key: Key, t: f64) {
    rt.key(KeyEvent {
        key,
        mods: Mods::default(),
    });
    rt.frame(t);
}

const NODE: &str = "trojan://example-password@node.invalid:443#Tokyo";
const YAML: &str = "proxies:\n  - {name: Tokyo, type: socks5, server: node.invalid, port: 1080}\nrules:\n  - MATCH,DIRECT";

fn node_preview(request_id: u64) -> BackendEvent {
    BackendEvent::SubscriptionPreview {
        request_id,
        result: Ok(SubscriptionPreview {
            kind: Kind::ProxyLinks,
            source_label: "节点分享链接".into(),
            suggested_name: "Tokyo".into(),
            node_count: 1,
        }),
    }
}

#[test]
fn fields_clipboard_and_name_paste_share_masked_preview_and_cancel_at_960() {
    for (page, target) in [
        (Page::Proxies, "pe-url-in"),
        (Page::Proxies, "pe-paste"),
        (Page::Settings, "sub-url-in"),
        (Page::Settings, "sub-paste"),
        (Page::Settings, "sub-name-in"),
    ] {
        let (mut rt, rx, tx) = make_sized_event_runtime(page, (960.0, 640.0));
        rt.on_key = Some(on_key);
        let clip = rune::clipboard::memory();
        rt.use_clipboard(&clip);
        clip.set_text(NODE);
        let empty = page == Page::Proxies;
        if empty {
            rt.update(|st, _| crate::apply_scene(st, "proxies-empty-light"));
        }
        rt.frame(0.05);
        if !empty {
            click_key(&mut rt, "sub-add-btn", 0.1);
        }
        click_key(&mut rt, target, 0.15);
        if target.ends_with("-in") {
            rt.paste(NODE);
        }
        rt.frame(0.2);
        assert_eq!(rt.state.subscriptions.source_edit.text, NODE, "{target}");
        assert!(rt.state.subscriptions.name_edit.text.is_empty());
        assert!(rt.state.subscriptions.source_edit.is_secure());
        assert!(!rt.state.subscriptions.source_edit.is_revealed());
        click_key(&mut rt, "sub-reveal", 0.25);
        assert!(rt.state.subscriptions.source_edit.is_revealed());
        click_key(&mut rt, if empty { "pe-add-btn" } else { "sub-save" }, 0.30);
        let request_id = next_preview(&rx, NODE);
        deliver(&mut rt, &tx, node_preview(request_id), 0.4);
        assert!(!rt.state.subscriptions.source_edit.is_revealed());
        let preview = texts_under_key(&rt, "sub-preview").join(" ");
        assert!(
            preview.contains("Tokyo")
                && preview.contains("1 个节点")
                && preview.contains("节点分享链接")
        );
        assert!(!rt.elements().iter().any(|el| {
            el.text
                .as_deref()
                .is_some_and(|t| t.contains("example-password"))
        }));
        let (a, _) = rt.presented("sub-import-only").unwrap();
        let (b, _) = rt.presented("sub-import-activate").unwrap();
        assert!(
            a[0] >= SIDEBAR_WIDTH && b[0] + b[2] <= 960.0 && b[1] + b[3] <= 640.0,
            "{target}: {a:?}, {b:?}"
        );
        assert_eq!(rect_intersection_area(a, b), 0.0);
        key(&mut rt, Key::Escape, 0.45);
        assert_eq!(
            rx.try_recv().unwrap(),
            UiCommand::DiscardSubscriptionPreview(request_id)
        );
        assert!(rt.state.subscriptions.source_edit.text.is_empty());
        assert!(rt.find("sub-preview").is_none());
    }
}

#[test]
fn one_line_yaml_never_goes_into_a_public_name_field() {
    let (mut rt, rx) = make_runtime(Page::Settings);
    let yaml = "proxies: [{name: JP, type: trojan, server: node.invalid, port: 443, password: example-password}]";
    click_key(&mut rt, "sub-add-btn", 0.1);
    click_key(&mut rt, "sub-name-in", 0.2);
    rt.paste(yaml);
    rt.frame(0.3);
    assert_eq!(rt.state.subscriptions.source_edit.text, yaml);
    assert!(
        rt.state.subscriptions.name_edit.text.is_empty()
            && !rt.state.subscriptions.source_edit.is_revealed()
    );
    click_key(&mut rt, "sub-save", 0.4);
    let request = next_preview(&rx, yaml);
    click_key(&mut rt, "sub-cancel", 0.5);
    assert_eq!(
        rx.try_recv().unwrap(),
        UiCommand::DiscardSubscriptionPreview(request)
    );
    click_key(&mut rt, "sub-edit-nebula", 0.6);
    assert_eq!(
        rx.try_recv().unwrap(),
        UiCommand::LoadSubscriptionSource("nebula".into())
    );
    click_key(&mut rt, "sub-edit-name-in", 0.7);
    rt.paste(yaml);
    rt.frame(0.8);
    assert_eq!(rt.state.subscriptions.edit_name.text, "Nebula Cloud");
    assert!(rt.find("sub-edit-error").is_some());
    assert!(rx.try_recv().is_err());
}

#[test]
fn multiline_replacement_masks_the_source_and_resets_stale_edit_validation() {
    let (mut rt, rx) = make_runtime(Page::Settings);
    click_key(&mut rt, "sub-edit-nebula", 0.1);
    assert_eq!(
        rx.try_recv().unwrap(),
        UiCommand::LoadSubscriptionSource("nebula".into())
    );
    click_key(&mut rt, "sub-edit-name-in", 0.2);
    rt.paste(NODE);
    rt.frame(0.3);
    assert!(matches!(
        rt.state.subscriptions.edit_error,
        Some((crate::state::SubscriptionFormErrorField::Name, _))
    ));
    rt.update(|s, _| s.subscriptions.edit_source.replace_text(YAML));
    rt.frame(0.35);
    click_key(&mut rt, "sub-edit-reveal", 0.4);
    assert!(rt.state.subscriptions.edit_source.is_revealed());
    click_key(&mut rt, "sub-edit-url-in", 0.5);
    assert!(matches!(
        rt.state.subscriptions.edit_error,
        Some((crate::state::SubscriptionFormErrorField::Name, _))
    ));
    rt.paste(format!("  {YAML}\n"));
    rt.frame(0.6);
    let form = &rt.state.subscriptions;
    assert!(form.edit_source_dirty);
    assert!(!form.edit_source.is_revealed());
    assert_eq!(form.edit_source.text, YAML);
    assert!(form.edit_error.is_none());
    assert!(rt.find("sub-edit-error").is_none());
    click_key(&mut rt, "sub-edit-save", 0.7);
    assert_eq!(
        rx.try_recv().unwrap(),
        UiCommand::EditSubscription {
            id: "nebula".into(),
            name: "Nebula Cloud".into(),
            source: Some(YAML.into())
        }
    );
}

#[test]
fn editing_only_the_source_keeps_a_legacy_name_and_masks_the_new_source() {
    let (mut rt, rx, _) = make_sized_event_runtime(Page::Settings, (960.0, 640.0));
    rt.update(|st, _| st.app.settings.subscriptions[0].name = "rules: 办公".into());
    rt.frame(0.05);
    click_key(&mut rt, "sub-edit-nebula", 0.1);
    assert_eq!(
        rx.try_recv().unwrap(),
        UiCommand::LoadSubscriptionSource("nebula".into())
    );
    click_key(&mut rt, "sub-edit-url-in", 0.2);
    rt.paste(NODE);
    rt.frame(0.25);
    click_key(&mut rt, "sub-edit-save", 0.3);
    assert!(rt.find("sub-edit-error").is_none());
    assert!(!rt.state.subscriptions.edit_source.is_revealed());
    assert_eq!(
        rx.try_recv().unwrap(),
        UiCommand::EditSubscription {
            id: "nebula".into(),
            name: "rules: 办公".into(),
            source: Some(NODE.into()),
        }
    );
}

#[test]
fn edit_name_distinguishes_config_like_labels_from_links_and_credentials() {
    let (mut rt, rx) = make_runtime(Page::Settings);
    click_key(&mut rt, "sub-edit-nebula", 0.1);
    assert_eq!(
        rx.try_recv().unwrap(),
        UiCommand::LoadSubscriptionSource("nebula".into())
    );
    click_key(&mut rt, "sub-edit-name-in", 0.2);
    rt.paste("password: example-password");
    rt.frame(0.25);
    assert_eq!(rt.state.subscriptions.edit_name.text, "Nebula Cloud");
    let message = texts_under_key(&rt, "sub-edit-error").join("");
    assert!(message.contains("凭据") && !message.contains("example-password"));
    rt.paste(NODE);
    rt.frame(0.30);
    assert_eq!(rt.state.subscriptions.edit_name.text, "Nebula Cloud");
    assert!(
        texts_under_key(&rt, "sub-edit-error")
            .join("")
            .contains("链接")
    );
    rt.update(|st, _| st.subscriptions.edit_name.replace_text("rules: 办公"));
    rt.frame(0.35);
    click_key(&mut rt, "sub-edit-save", 0.4);
    let message = texts_under_key(&rt, "sub-edit-error").join("");
    assert!(message.contains("配置") && !message.contains("链接"));
    assert!(rx.try_recv().is_err());
}

#[test]
fn dropped_and_selected_files_preserve_failed_draft_and_ignore_stale_responses() {
    let (mut rt, rx, tx) = make_event_runtime(Page::Overview);
    let missing = "./Missing Profile.yaml";
    let original = rt.state.app.settings.clone();
    rt.drop_files(vec![missing.into()], None);
    rt.frame(0.1);
    assert_eq!(rt.state.app.page, Page::Settings);
    let old = next_preview(&rx, missing);
    deliver(
        &mut rt,
        &tx,
        BackendEvent::SubscriptionPreview {
            request_id: old,
            result: Err("文件不存在".into()),
        },
        0.2,
    );
    assert_eq!(texts_under_key(&rt, "sub-add-error"), ["文件不存在"]);
    assert_eq!(rt.state.subscriptions.source_edit.text, missing);
    assert!(rt.state.subscriptions.add_open);
    click_key(&mut rt, "sub-import-file", 0.3);
    assert_eq!(rt.file_dialog().unwrap().0, rune::FileDialogKind::Open);
    rt.resolve_file_dialog(None).unwrap();
    rt.frame(0.35);
    assert_eq!(rt.state.subscriptions.source_edit.text, missing);
    click_key(&mut rt, "sub-import-file", 0.4);
    rt.resolve_file_dialog(Some("./Fixed Profile.yml".into()))
        .unwrap();
    rt.frame(0.45);
    let file_id = next_preview(&rx, "./Fixed Profile.yml");
    click_key(&mut rt, "sub-url-in", 0.5);
    rt.paste(YAML);
    rt.frame(0.6);
    assert_eq!(rt.state.subscriptions.source_edit.text, YAML);
    assert_eq!(
        rx.try_recv().unwrap(),
        UiCommand::DiscardSubscriptionPreview(file_id)
    );
    click_key(&mut rt, "sub-save", 0.65);
    let yaml_id = next_preview(&rx, YAML);
    deliver(&mut rt, &tx, node_preview(file_id), 0.7);
    assert!(rt.state.subscriptions.importing && rt.find("sub-preview").is_none());
    deliver(
        &mut rt,
        &tx,
        BackendEvent::SubscriptionPreview {
            request_id: yaml_id,
            result: Err("请检查 YAML".into()),
        },
        0.8,
    );
    assert_eq!(rt.state.subscriptions.source_edit.text, YAML);
    assert_eq!(texts_under_key(&rt, "sub-add-error"), ["请检查 YAML"]);
    assert_eq!(rt.state.app.settings, original);
    assert!(rx.try_recv().is_err());
}

#[test]
fn import_only_retries_and_waits_for_explicit_activation_and_proxy_confirmation() {
    let (mut rt, rx, tx) = make_event_runtime(Page::Settings);
    rt.update(|st, _| {
        st.app.system_proxy = SystemProxyState::Off;
        st.app.tun_status = TunStatus::Off;
    });
    rt.frame(0.01);
    click_key(&mut rt, "sub-add-btn", 0.05);
    click_key(&mut rt, "sub-url-in", 0.10);
    rt.paste(NODE);
    rt.frame(0.15);
    key(&mut rt, Key::Enter, 0.2);
    let id = next_preview(&rx, NODE);
    deliver(&mut rt, &tx, node_preview(id), 0.25);
    click_key(&mut rt, "sub-name-in", 0.3);
    rt.paste("Nebula Cloud");
    rt.frame(0.35);
    assert_eq!(
        texts_under_key(&rt, "sub-preview-name"),
        ["Nebula Cloud (2)"]
    );
    let expected = UiCommand::ConfirmSubscription {
        request_id: id,
        name: "Nebula Cloud".into(),
        activate: false,
    };
    click_key(&mut rt, "sub-import-only", 0.4);
    assert_eq!(rx.try_recv().unwrap(), expected);
    deliver(
        &mut rt,
        &tx,
        BackendEvent::SubscriptionImportResult {
            request_id: id,
            result: Err("写入失败".into()),
        },
        0.45,
    );
    assert_eq!(rt.state.subscriptions.source_edit.text, NODE);
    assert_eq!(rt.state.subscriptions.name_edit.text, "Nebula Cloud");
    assert_eq!(texts_under_key(&rt, "sub-add-error"), ["写入失败"]);
    click_key(&mut rt, "sub-import-only", 0.5);
    assert_eq!(rx.try_recv().unwrap(), expected);
    let mut subs = rt.state.app.settings.subscriptions.clone();
    subs.push(SubscriptionMeta {
        id: "new".into(),
        name: "Nebula Cloud (2)".into(),
        ..Default::default()
    });
    tx.send(BackendEvent::Subscriptions(
        subs.clone(),
        Some("nebula".into()),
    ))
    .unwrap();
    deliver(
        &mut rt,
        &tx,
        BackendEvent::SubscriptionImportResult {
            request_id: id,
            result: Ok("new".into()),
        },
        0.55,
    );
    assert!(
        !rt.state.subscriptions.add_open
            && rt.state.subscriptions.source_edit.text.is_empty()
            && rt.state.subscriptions.name_edit.text.is_empty()
    );
    assert_eq!(
        rt.state.app.settings.active_subscription_id.as_deref(),
        Some("nebula")
    );
    assert!(texts_under_key(&rt, "sub-success-title")[0].contains("正在使用「Nebula Cloud」"));
    assert!(rt.find("sub-enable-proxy").is_none() && rx.try_recv().is_err());
    click_key(&mut rt, "sub-enable", 0.6);
    assert_eq!(
        rx.try_recv().unwrap(),
        UiCommand::SwitchSubscription("new".into())
    );
    assert!(rt.find("sub-enable-proxy").is_none());
    assert_eq!(
        rt.state.app.settings.active_subscription_id.as_deref(),
        Some("nebula")
    );
    let fresh = rt.state.app.proxies.clone();
    deliver(
        &mut rt,
        &tx,
        BackendEvent::Subscriptions(subs, Some("new".into())),
        0.65,
    );
    assert!(rt.state.app.proxies.proxies.is_empty());
    assert!(rx.try_recv().is_err());
    deliver(&mut rt, &tx, BackendEvent::Proxies(fresh), 0.67);
    assert_eq!(rx.try_recv().unwrap(), UiCommand::RefreshExit);
    assert!(texts_under_key(&rt, "sub-takeover-status")[0].contains("尚未接管"));
    assert!(texts_under_key(&rt, "sub-takeover-hint")[0].contains("遵循系统代理的应用"));
    click_key(&mut rt, "sub-pick-node", 0.7);
    assert_eq!(rt.state.app.page, Page::Proxies);
    assert_eq!(
        texts_under_key(&rt, "px-active-subscription"),
        ["Nebula Cloud (2)"]
    );
    assert!(texts_under_key(&rt, "px-subscription").contains(&"使用中".to_owned()));
    click_key(&mut rt, "sub-enable-proxy", 0.75);
    assert_eq!(rx.try_recv().unwrap(), UiCommand::ToggleSystemProxy);
    assert!(texts_under_key(&rt, "sub-takeover-status")[0].contains("正在确认"));
    deliver(
        &mut rt,
        &tx,
        BackendEvent::SystemProxy(SystemProxyState::Ours { port: 7890 }),
        0.8,
    );
    assert!(texts_under_key(&rt, "sub-takeover-status")[0].contains("已接管系统代理"));
    assert!(rt.find("sub-enable-proxy").is_none());
    click_key(&mut rt, "sub-done", 0.85);
    assert!(rt.find("sub-success").is_none());
}

#[test]
fn success_explains_conflicts_and_existing_tun_without_forcing_takeover() {
    let (mut rt, rx, tx) = make_event_runtime(Page::Proxies);
    rt.on_key = Some(on_key);
    rt.update(|st, _| {
        st.subscriptions.imported_id = Some("nebula".into());
        st.app.system_proxy = SystemProxyState::OtherApp {
            endpoint: "127.0.0.1:6152".into(),
        };
        st.app.tun_status = TunStatus::Off;
    });
    rt.frame(0.05);
    assert!(texts_under_key(&rt, "sub-takeover-status")[0].contains("由其他应用管理"));
    click_key(&mut rt, "sub-enable-proxy", 0.1);
    assert_eq!(rx.try_recv().unwrap(), UiCommand::ToggleSystemProxy);
    deliver(
        &mut rt,
        &tx,
        BackendEvent::SystemProxyTakeoverRequired(SystemProxyTakeoverPrompt {
            endpoint: "127.0.0.1:6152".into(),
            our_port: 7890,
            kind: SystemProxyConflictKind::ActiveLocalProxy,
        }),
        0.2,
    );
    assert!(rt.find("sysproxy-takeover-card").is_some());
    assert!(rt.find("sub-enable-proxy").is_none());
    key(&mut rt, Key::Escape, 0.3);
    assert!(rt.find("sub-enable-proxy").is_some());
    assert!(rt.find("sysproxy-takeover-card").is_none());
    deliver(&mut rt, &tx, BackendEvent::Tun(TunStatus::Running), 0.4);
    assert!(texts_under_key(&rt, "sub-takeover-status")[0].contains("TUN 已开启"));
    assert!(rt.find("sub-enable-proxy").is_none());
    deliver(
        &mut rt,
        &tx,
        BackendEvent::CoreStatus(CoreStatus::Stopped),
        0.5,
    );
    assert!(texts_under_key(&rt, "sub-takeover-status")[0].contains("内核尚未就绪"));
    assert!(rt.find("sub-enable-proxy").is_none());
    assert!(rx.try_recv().is_err());
}

#[test]
fn delete_needs_confirmation_with_default_cancel_and_real_fallback() {
    let (mut rt, rx, tx) = make_sized_event_runtime(Page::Settings, (960.0, 640.0));
    rt.on_key = Some(on_key);
    rt.update(|st, _| {
        for sub in &mut st.app.settings.subscriptions {
            sub.name = "工作".into();
        }
    });
    rt.frame(0.02);
    let original = rt.state.app.settings.clone();
    for id in ["nebula", "backup-local"] {
        let ([x, _, w, _], _) = rt.presented(&format!("sub-more-{id}")).unwrap();
        let ([rx, _, rw, _], _) = rt.presented(&format!("sub-row-{id}")).unwrap();
        assert!(
            x + w <= rx + rw && rx + rw <= 960.0,
            "more button at {} exceeds row {}",
            x + w,
            rx + rw
        );
    }
    for (i, cancel) in [Some(Key::Escape), Some(Key::Enter), None]
        .into_iter()
        .enumerate()
    {
        let t = i as f64;
        assert!(rt.find("sub-del-nebula").is_none());
        click_key(&mut rt, "sub-more-nebula", t + 0.1);
        click_key(&mut rt, "sub-del-nebula", t + 0.2);
        rt.frame(t + 0.3);
        assert_eq!(
            texts_under_key(&rt, "sub-delete-name"),
            ["删除「工作 · 1」？"]
        );
        assert_eq!(
            texts_under_key(&rt, "sub-delete-target"),
            ["删除后切换到「工作 · 2」"]
        );
        let impact = texts_under_key(&rt, "sub-delete-impact").join(" ");
        for phrase in [
            "本地副本",
            "规则调整",
            "用量校准",
            "策略组排序",
            "链式代理覆盖",
            "钥匙串",
        ] {
            assert!(impact.contains(phrase), "{impact}");
        }
        assert!(
            rt.elements()
                .iter()
                .any(|e| e.focused && e.path.ends_with("/sub-delete-cancel"))
        );
        if let Some(cancel) = cancel {
            key(&mut rt, cancel, t + 0.4);
        } else {
            click_key(&mut rt, "sub-delete-cancel", t + 0.4);
        }
        assert!(rt.find("sub-delete-dialog").is_none());
        assert_eq!(rt.state.app.settings, original);
        assert!(rx.try_recv().is_err());
    }
    click_key(&mut rt, "sub-more-nebula", 3.1);
    click_key(&mut rt, "sub-del-nebula", 3.2);
    click_key(&mut rt, "sub-delete-confirm", 3.3);
    assert_eq!(
        rx.try_recv().unwrap(),
        UiCommand::DeleteSubscription("nebula".into())
    );
    assert_eq!(rt.state.app.settings, original);
    let mut updated = original;
    updated.delete_subscription("nebula");
    deliver(
        &mut rt,
        &tx,
        BackendEvent::Settings(Box::new(updated)),
        3.35,
    );
    assert!(rt.state.app.proxies.proxies.is_empty());
    assert_eq!(
        rt.state.app.settings.active_subscription_id.as_deref(),
        Some("backup-local")
    );
    click_key(&mut rt, "sub-more-backup-local", 3.4);
    click_key(&mut rt, "sub-del-backup-local", 3.5);
    assert_eq!(
        texts_under_key(&rt, "sub-delete-target"),
        ["删除后回到默认配置"]
    );
    assert!(texts_under_key(&rt, "sub-delete-impact")[0].contains("原始 YAML 文件会保留"));
    assert!(rx.try_recv().is_err());
}

#[test]
fn stats_viewing_duplicate_backup_never_switches_the_active_subscription() {
    let (mut rt, rx, _) = make_sized_event_runtime(Page::Stats, (960.0, 640.0));
    rt.update(|st, _| {
        st.app.stats.tab = StatsTab::Usage;
        for sub in &mut st.app.settings.subscriptions {
            sub.name = "工作".into();
        }
    });
    rt.frame(0.1);
    click_key(&mut rt, "stats-sub-backup-local", 0.2);
    let backup = texts_under_key(&rt, "stats-sub-backup-local");
    assert!(
        backup.contains(&"正在查看".to_owned())
            && backup.contains(&"工作 · 2".to_owned())
            && !backup.contains(&"使用中".to_owned())
    );
    let active = texts_under_key(&rt, "stats-sub-nebula");
    assert!(
        active.contains(&"使用中".to_owned())
            && active.contains(&"工作 · 1".to_owned())
            && !active.contains(&"正在查看".to_owned())
    );
    assert_eq!(
        texts_under_key(&rt, "stats-usage-subscription-name"),
        ["工作 · 2"]
    );
    rt.update(|st, _| {
        for sub in &mut st.app.settings.subscriptions {
            sub.name = "同一名称很长的国际企业网络订阅 · Office Premium 2026".into();
        }
    });
    rt.frame(0.25);
    for (id, suffix) in [("nebula", " · 1"), ("backup-local", " · 2")] {
        let key = format!("stats-sub-name-{id}");
        let ([x, _, w, _], _) = rt.presented(&key).unwrap();
        assert!(w > 80.0 && x + w <= 936.5);
        assert!(texts_under_key(&rt, &key)[0].ends_with(suffix));
    }
    assert_eq!(
        rt.state.app.stats_target_subscription().unwrap().id,
        "backup-local"
    );
    assert_eq!(rt.state.app.active_subscription().unwrap().id, "nebula");
    assert!(rx.try_recv().is_err());
}

#[test]
fn reopened_subscription_ignores_late_source_and_previous_save_failure() {
    let (mut rt, rx, tx) = make_event_runtime(Page::Settings);
    for (t, source) in [(0.1, NODE), (0.7, YAML)] {
        click_key(&mut rt, "sub-edit-nebula", t);
        assert_eq!(
            rx.try_recv().unwrap(),
            UiCommand::LoadSubscriptionSource("nebula".into())
        );
        click_key(&mut rt, "sub-edit-url-in", t + 0.1);
        rt.paste(source);
        rt.frame(t + 0.15);
        deliver(
            &mut rt,
            &tx,
            BackendEvent::SubscriptionSourceLoaded {
                id: "nebula".into(),
                source: Some("https://old.invalid/sub".into()),
            },
            t + 0.2,
        );
        assert_eq!(rt.state.subscriptions.edit_source.text, source);
        click_key(&mut rt, "sub-edit-reveal", t + 0.25);
        assert!(rt.state.subscriptions.edit_source.is_revealed());
        click_key(&mut rt, "sub-edit-save", t + 0.3);
        assert!(!rt.state.subscriptions.edit_source.is_revealed());
        assert_eq!(
            rx.try_recv().unwrap(),
            UiCommand::EditSubscription {
                id: "nebula".into(),
                name: "Nebula Cloud".into(),
                source: Some(source.into()),
            }
        );
        if source == NODE {
            click_key(&mut rt, "sub-edit-cancel", t + 0.4);
        }
    }
    let failed = |reason: &str| BackendEvent::SubscriptionEditFinished {
        id: "nebula".into(),
        ok: false,
        error: Some(reason.into()),
    };
    deliver(&mut rt, &tx, failed("旧请求失败"), 1.1);
    assert!(rt.state.subscriptions.edit_saving);
    assert!(rt.find("sub-edit-error").is_none());
    click_key(&mut rt, "sub-edit-save", 1.2);
    assert!(rx.try_recv().is_err());
    deliver(&mut rt, &tx, failed("当前请求失败"), 1.3);
    assert!(!rt.state.subscriptions.edit_saving);
    assert_eq!(rt.state.subscriptions.edit_source.text, YAML);
    assert!(!rt.state.subscriptions.edit_source.is_revealed());
    assert_eq!(
        texts_under_key(&rt, "sub-edit-error").join(""),
        "当前请求失败"
    );
}

#[test]
fn pasting_a_source_over_a_preview_name_discards_only_that_preview_and_remasks() {
    let (mut rt, rx, tx) = make_event_runtime(Page::Settings);
    click_key(&mut rt, "sub-add-btn", 0.1);
    click_key(&mut rt, "sub-name-in", 0.2);
    rt.paste("办公");
    rt.frame(0.25);
    click_key(&mut rt, "sub-url-in", 0.3);
    rt.paste(YAML);
    rt.frame(0.35);
    click_key(&mut rt, "sub-save", 0.4);
    let old = next_preview(&rx, YAML);
    deliver(&mut rt, &tx, node_preview(old), 0.45);
    assert_eq!(texts_under_key(&rt, "sub-preview-name"), ["办公"]);
    click_key(&mut rt, "sub-reveal", 0.5);
    assert!(rt.state.subscriptions.source_edit.is_revealed());
    click_key(&mut rt, "sub-name-in", 0.55);
    rt.paste(NODE);
    rt.frame(0.6);
    let form = &rt.state.subscriptions;
    assert_eq!(form.name_edit.text, "办公");
    assert_eq!(form.source_edit.text, NODE);
    assert!(form.source_edit.is_secure() && !form.source_edit.is_revealed());
    assert_eq!(
        rx.try_recv().unwrap(),
        UiCommand::DiscardSubscriptionPreview(old)
    );
    assert!(rt.find("sub-import-activate").is_none());
    key(&mut rt, Key::Enter, 0.65);
    let new = next_preview(&rx, NODE);
    assert_ne!(new, old);
    deliver(&mut rt, &tx, node_preview(old), 0.7);
    assert!(rt.find("sub-preview").is_none());
    deliver(&mut rt, &tx, node_preview(new), 0.75);
    click_key(&mut rt, "sub-import-activate", 0.8);
    assert_eq!(
        rx.try_recv().unwrap(),
        UiCommand::ConfirmSubscription {
            request_id: new,
            name: "办公".into(),
            activate: true,
        }
    );
    assert!(rx.try_recv().is_err());
}

#[cfg(unix)]
fn invalid_profile_path() -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::OsStr::from_bytes(b"./private-\xff.yaml").into()
}

#[cfg(unix)]
#[test]
fn empty_paste_and_file_picker_errors_preserve_the_masked_draft() {
    let (mut rt, rx) = make_runtime(Page::Settings);
    let clip = rune::clipboard::memory();
    rt.use_clipboard(&clip);
    clip.set_text("  \n ");
    click_key(&mut rt, "sub-add-btn", 0.1);
    click_key(&mut rt, "sub-url-in", 0.2);
    rt.paste(NODE);
    rt.frame(0.3);
    click_key(&mut rt, "sub-paste", 0.4);
    rt.frame(0.45);
    assert_eq!(texts_under_key(&rt, "sub-add-error"), ["剪贴板里没有内容"]);
    assert_eq!(rt.state.subscriptions.source_edit.text, NODE);

    click_key(&mut rt, "sub-import-file", 0.5);
    click_key(&mut rt, "sub-import-file", 0.6);
    rt.frame(0.7);
    assert_eq!(
        texts_under_key(&rt, "sub-add-error"),
        ["无法打开文件选择器，请检查文件访问权限。"]
    );
    rt.resolve_file_dialog(Some(invalid_profile_path()))
        .unwrap();
    rt.frame(0.8);
    assert_eq!(
        texts_under_key(&rt, "sub-add-error"),
        ["文件路径编码无效，请重新选择文件。"]
    );
    let source = &rt.state.subscriptions.source_edit;
    assert_eq!(source.text, NODE);
    assert!(source.is_secure() && !source.is_revealed());
    assert!(!rt.state.subscriptions.importing && rx.try_recv().is_err());
}

#[test]
fn retry_discards_the_old_preview_and_only_confirms_the_corrected_name() {
    let (mut rt, rx, tx) = make_event_runtime(Page::Settings);
    click_key(&mut rt, "sub-add-btn", 0.1);
    click_key(&mut rt, "sub-url-in", 0.2);
    rt.paste(NODE);
    rt.frame(0.3);
    click_key(&mut rt, "sub-save", 0.4);
    let old = next_preview(&rx, NODE);
    deliver(&mut rt, &tx, node_preview(old), 0.5);
    click_key(&mut rt, "sub-name-in", 0.6);
    key(&mut rt, Key::Text("password: example-password".into()), 0.7);
    assert_eq!(texts_under_key(&rt, "sub-preview-name"), ["请修改名称"]);
    click_key(&mut rt, "sub-import-only", 0.8);
    assert_eq!(
        texts_under_key(&rt, "sub-add-error"),
        ["请将链接或配置粘贴到来源输入框。"]
    );
    assert!(rx.try_recv().is_err());
    click_key(&mut rt, "sub-name-in", 0.9);
    replace_focused_input_via_keyboard(&mut rt, "办公", 1.0);
    click_key(&mut rt, "sub-retry-preview", 1.1);
    assert_eq!(
        rx.try_recv().unwrap(),
        UiCommand::DiscardSubscriptionPreview(old)
    );
    let new = next_preview(&rx, NODE);
    assert_ne!(old, new);
    deliver(&mut rt, &tx, node_preview(old), 1.2);
    assert!(rt.find("sub-import-only").is_none());
    deliver(&mut rt, &tx, node_preview(new), 1.3);
    assert_eq!(texts_under_key(&rt, "sub-preview-name"), ["办公"]);
    click_key(&mut rt, "sub-import-only", 1.4);
    assert_eq!(
        rx.try_recv().unwrap(),
        UiCommand::ConfirmSubscription {
            request_id: new,
            name: "办公".into(),
            activate: false,
        }
    );
    assert!(rx.try_recv().is_err());
}

#[cfg(unix)]
#[test]
fn late_file_picker_result_cannot_inject_an_error_during_import() {
    let (mut rt, rx, tx) = make_event_runtime(Page::Settings);
    click_key(&mut rt, "sub-add-btn", 0.1);
    click_key(&mut rt, "sub-import-file", 0.2);
    rt.drop_files(vec!["./current.yaml".into()], None);
    rt.frame(0.3);
    let request_id = next_preview(&rx, "./current.yaml");
    deliver(&mut rt, &tx, node_preview(request_id), 0.4);
    click_key(&mut rt, "sub-import-only", 0.5);
    assert!(
        matches!(rx.try_recv(), Ok(UiCommand::ConfirmSubscription {request_id: id, ..}) if id == request_id)
    );
    rt.resolve_file_dialog(Some(invalid_profile_path()))
        .unwrap();
    rt.frame(0.6);
    assert!(rt.state.saving_subscription());
    assert!(rt.state.subscriptions.import_error.is_none());
    assert_eq!(rt.state.subscriptions.source_edit.text, "./current.yaml");
    assert!(rx.try_recv().is_err());
}

#[test]
fn local_rename_only_loads_linked_sources_and_never_resubmits_the_path() {
    for (linked, label) in [(false, ""), (true, ""), (true, "office.yaml")] {
        let (mut rt, rx, tx) = make_event_runtime(Page::Settings);
        rt.update(|s, _| {
            let sub = &mut s.app.settings.subscriptions[1];
            sub.has_local_source = linked;
            sub.source_label = label.into();
        });
        rt.frame(0.1);
        click_key(&mut rt, "sub-edit-backup-local", 0.2);
        if linked {
            assert_eq!(
                rx.try_recv().unwrap(),
                UiCommand::LoadSubscriptionSource("backup-local".into())
            );
            let source = "./private/office.yaml";
            deliver(
                &mut rt,
                &tx,
                BackendEvent::SubscriptionSourceLoaded {
                    id: "backup-local".into(),
                    source: Some(source.into()),
                },
                0.25,
            );
            let field = &rt.state.subscriptions.edit_source;
            assert_eq!(field.text, source);
            assert!(field.is_secure() && !field.is_revealed());
        }
        assert!(rx.try_recv().is_err());
        click_key(&mut rt, "sub-edit-name-in", 0.3);
        key(&mut rt, Key::Command('a'), 0.4);
        rt.paste("本地办公");
        rt.frame(0.5);
        click_key(&mut rt, "sub-edit-save", 0.6);
        assert_eq!(
            rx.try_recv().unwrap(),
            UiCommand::EditSubscription {
                id: "backup-local".into(),
                name: "本地办公".into(),
                source: None,
            }
        );
        assert!(rt.state.subscriptions.editing_id.is_none());
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn disconnected_import_actions_remain_retryable_without_optimistic_activation() {
    for (id, action) in [
        ("backup-local", "sub-enable"),
        ("nebula", "sub-enable-proxy"),
    ] {
        let (mut rt, rx) = make_runtime(Page::Proxies);
        drop(rx);
        rt.update(|s, _| {
            s.subscriptions.imported_id = Some(id.into());
            s.app.system_proxy = SystemProxyState::Off;
            s.app.tun_status = TunStatus::Off;
        });
        rt.frame(0.1);
        click_key(&mut rt, action, 0.2);
        assert_eq!(
            rt.state.app.toast,
            Some(ToastNotice::new(
                ToastLevel::Error,
                "无法连接后台，请重试。",
                None,
                None
            ))
        );
        assert_eq!(
            rt.state.app.settings.active_subscription_id.as_deref(),
            Some("nebula")
        );
        assert_eq!(rt.state.app.system_proxy, SystemProxyState::Off);
        let form = &rt.state.subscriptions;
        assert_eq!(form.imported_id.as_deref(), Some(id));
        assert!(!form.switch_pending && !form.proxy_pending);
        assert!(rt.find(action).is_some());
    }
}

#[test]
fn active_tun_hides_proxy_activation_and_direct_mode_explains_bypass() {
    let (mut rt, rx, tx) = make_event_runtime(Page::Proxies);
    rt.update(|s, _| {
        s.subscriptions.imported_id = Some("nebula".into());
        s.app.mode = OutboundMode::Direct;
        s.app.tun_status = TunStatus::Running;
        s.app.system_proxy = SystemProxyState::Off;
    });
    rt.frame(0.1);
    assert_eq!(
        texts_under_key(&rt, "sub-takeover-status"),
        ["TUN 已开启 · 系统代理未开启"]
    );
    assert!(rt.find("sub-enable-proxy").is_none());
    deliver(
        &mut rt,
        &tx,
        BackendEvent::SystemProxy(SystemProxyState::Ours { port: 7890 }),
        0.2,
    );
    assert_eq!(
        texts_under_key(&rt, "sub-takeover-status"),
        ["系统代理和 TUN 已开启"]
    );
    assert!(texts_under_key(&rt, "sub-takeover-hint")[0].contains("流量仍将直连"));
    assert!(rt.find("sub-enable-proxy").is_none());
    assert!(rx.try_recv().is_err());
}
