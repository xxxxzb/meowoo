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
            rt.update(|st, _| crate::load_empty_proxies_scene(st, ThemePreference::Light));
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
