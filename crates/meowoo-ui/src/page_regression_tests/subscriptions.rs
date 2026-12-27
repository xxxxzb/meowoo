use super::*;

#[test]
fn settings_add_subscription_empty_shows_inline_error_and_clears_on_edit() {
    let (mut rt, cmd_rx) = make_runtime(Page::Settings);

    click_key(&mut rt, "sub-add-btn", 0.05);
    assert!(rt.find("sub-add-form").is_some());
    assert!(rt.find("sub-add-error").is_none());

    click_key(&mut rt, "sub-save", 0.10);
    assert!(rt.find("sub-add-error").is_some());
    assert!(
        rt.find("toast-card").is_none(),
        "empty subscription validation must stay inline"
    );
    assert!(cmd_rx.try_recv().is_err());

    let (input_rect, _) = rt.presented("sub-url-in").expect("sub-url-in presented");
    let (err_rect, _) = rt
        .presented("sub-add-error")
        .expect("sub-add-error presented");
    assert_eq!(
        rect_intersection_area(input_rect, err_rect),
        0.0,
        "sub-add-error ({err_rect:?}) must not overlap sub-url-in ({input_rect:?})"
    );

    click_key(&mut rt, "sub-url-in", 0.15);
    rt.key(KeyEvent {
        key: Key::Text("https://example.com/sub.yaml".into()),
        mods: Mods::default(),
    });
    rt.frame(0.17);
    assert!(rt.find("sub-add-error").is_none());

    click_key(&mut rt, "sub-cancel", 0.20);
    assert!(rt.find("sub-add-form").is_none());
}

#[test]
fn settings_local_file_subscription_shows_refresh_only_when_source_linked_and_dispatches_reload() {
    let (mut rt, cmd_rx) = make_runtime(Page::Settings);

    // 1. Active local file WITH linked external source -> renders `sub-ref-<id>` and dispatches RefreshSubscription.
    rt.update(|s, _| {
        s.app.settings.active_subscription_id = Some("local-linked".into());
        s.app.settings.subscriptions = vec![
            SubscriptionMeta {
                id: "local-linked".into(),
                name: "公司本地配置".into(),
                kind: SubscriptionKind::LocalFile,
                source_label: "office-proxy.yaml".into(),
                has_local_source: true,
                node_count: 3,
                used_bytes: None,
                total_bytes: None,
                expire_date: None,
                updated_label: Some("刚刚同步".into()),
                updated_at_unix: None,
                userinfo_synced_at_unix: None,
                usage_sync_error: None,
                display_number: None,
            },
            SubscriptionMeta {
                id: "local-snapshot".into(),
                name: "剪贴板节点".into(),
                kind: SubscriptionKind::LocalFile,
                source_label: "2 个导入节点".into(),
                has_local_source: false,
                node_count: 2,
                used_bytes: None,
                total_bytes: None,
                expire_date: None,
                updated_label: Some("本地导入".into()),
                updated_at_unix: None,
                userinfo_synced_at_unix: None,
                usage_sync_error: None,
                display_number: None,
            },
        ];
    });
    rt.frame(0.05);

    assert!(
        rt.find("sub-ref-local-linked").is_some(),
        "active linked local profile must render refresh button"
    );
    assert!(
        rt.find("sub-use-local-snapshot").is_some(),
        "inactive snapshot profile must render use button"
    );
    click_key(&mut rt, "sub-ref-local-linked", 0.10);
    assert_eq!(
        cmd_rx
            .try_recv()
            .expect("RefreshSubscription dispatched for linked local profile"),
        UiCommand::RefreshSubscription("local-linked".into())
    );

    // 2. Active local profile WITHOUT linked external source -> must NOT render `sub-ref-<id>`.
    rt.update(|s, _| {
        s.app.settings.active_subscription_id = Some("local-snapshot".into());
    });
    rt.frame(0.15);
    assert!(
        rt.find("sub-ref-local-snapshot").is_none(),
        "active local snapshot without external source must not render refresh button"
    );
    assert!(
        rt.find("sub-use-local-linked").is_some(),
        "inactive linked local profile must render use button"
    );

    rt.wheel(640.0, 400.0, -900.0);
    rt.frame(0.20);
    click_key(&mut rt, "set-reload-cfg", 0.25);
    assert_eq!(
        cmd_rx.try_recv().expect("ReloadConfig dispatched"),
        UiCommand::ReloadConfig
    );

    let mut app_small = AppState::demo_fixture(ThemePreference::Dark, false);
    app_small.page = Page::Settings;
    app_small.settings.active_subscription_id = Some("local-linked".into());
    app_small.settings.subscriptions = vec![SubscriptionMeta {
        id: "local-linked".into(),
        name: "公司本地配置".into(),
        kind: SubscriptionKind::LocalFile,
        source_label: "office-proxy.yaml".into(),
        has_local_source: true,
        node_count: 3,
        used_bytes: None,
        total_bytes: None,
        expire_date: None,
        updated_label: Some("刚刚同步".into()),
        updated_at_unix: None,
        userinfo_synced_at_unix: None,
        usage_sync_error: None,
        display_number: None,
    }];
    let mut rt_small = Runtime::new(
        UiState::new(app_small, None),
        shell::view,
        (960.0, 640.0),
        Env::new(true, 2.0),
    );
    rt_small.frame(0.0);
    let ([rx, _, rw, _], _) = rt_small
        .presented("sub-row-local-linked")
        .expect("sub-row-local-linked rendered at 960x640");
    assert!(
        rx + rw <= 960.5,
        "local subscription row overflows 960pt viewport: x={rx}, w={rw}"
    );
    assert!(
        rt_small.find("sub-ref-local-linked").is_some(),
        "sub-ref-local-linked must stay visible at 960x640"
    );
}

#[test]
fn settings_edit_subscription_rename_url_validation_and_960x640_layout() {
    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(32);
    let bridge = UiBridge {
        command_tx: cmd_tx,
        event_rx: ev_rx,
        on_waker_ready: None,
        on_ready: None,
        on_quit: None,
    };
    let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
    app.page = Page::Settings;
    let mut rt = Runtime::new(
        UiState::new(app, Some(bridge)),
        shell::view,
        (960.0, 640.0),
        Env::new(true, 2.0),
    );
    rt.frame(0.0);

    click_key(&mut rt, "sub-add-btn", 0.04);
    assert!(rt.find("sub-add-form").is_some());
    click_key(&mut rt, "sub-edit-nebula", 0.08);
    assert!(rt.find("sub-add-form").is_none());
    assert!(rt.find("sub-edit-form").is_some());
    assert_eq!(rt.state.subscriptions.edit_name.text, "Nebula Cloud");
    assert_eq!(
        cmd_rx
            .try_recv()
            .expect("LoadSubscriptionSource dispatched"),
        UiCommand::LoadSubscriptionSource("nebula".into())
    );
    let ([fx, _, fw, _], _) = rt
        .presented("sub-edit-form")
        .expect("sub-edit-form presented");
    assert!(
        fx + fw <= 960.5,
        "sub-edit-form overflows 960pt viewport: x={fx}, w={fw}"
    );

    rt.update(|s, _| {
        s.subscriptions.edit_name.clear();
    });
    rt.frame(0.10);
    click_key(&mut rt, "sub-edit-save", 0.12);
    assert!(rt.find("sub-edit-error").is_some());
    assert!(rt.find("toast-card").is_none());
    assert!(cmd_rx.try_recv().is_err());
    let (name_rect, _) = rt
        .presented("sub-edit-name-in")
        .expect("sub-edit-name-in presented");
    let (err_rect, _) = rt
        .presented("sub-edit-error")
        .expect("sub-edit-error presented");
    assert_eq!(
        rect_intersection_area(name_rect, err_rect),
        0.0,
        "sub-edit-error ({err_rect:?}) must not overlap sub-edit-name-in ({name_rect:?})"
    );

    click_key(&mut rt, "sub-edit-name-in", 0.15);
    rt.key(KeyEvent {
        key: Key::Text("主力节点".into()),
        mods: Mods::default(),
    });
    rt.frame(0.17);
    assert!(rt.find("sub-edit-error").is_none());
    click_key(&mut rt, "sub-edit-save", 0.20);
    assert_eq!(
        cmd_rx
            .try_recv()
            .expect("EditSubscription rename dispatched"),
        UiCommand::EditSubscription {
            id: "nebula".into(),
            name: "主力节点".into(),
            source: None,
        }
    );
    assert!(rt.find("sub-edit-form").is_none());
    assert_eq!(rt.state.app.settings.subscriptions[0].name, "主力节点");

    click_key(&mut rt, "sub-edit-nebula", 0.24);
    assert_eq!(
        cmd_rx.try_recv().expect("second LoadSubscriptionSource"),
        UiCommand::LoadSubscriptionSource("nebula".into())
    );
    ev_tx
        .send(BackendEvent::SubscriptionSourceLoaded {
            id: "nebula".into(),
            source: Some("https://old.example/sub?token=abc".into()),
        })
        .expect("send loaded source");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    rt.frame(0.26);
    assert_eq!(
        rt.state.subscriptions.edit_source.text,
        "https://old.example/sub?token=abc"
    );

    rt.update(|s, _| {
        s.subscriptions.edit_name.replace_text("主力节点二");
    });
    rt.frame(0.27);
    click_key(&mut rt, "sub-edit-save", 0.275);
    assert_eq!(
        cmd_rx
            .try_recv()
            .expect("rename with unchanged prefilled URL must send source: None"),
        UiCommand::EditSubscription {
            id: "nebula".into(),
            name: "主力节点二".into(),
            source: None,
        }
    );
    assert!(rt.find("sub-edit-form").is_none());

    click_key(&mut rt, "sub-edit-nebula", 0.28);
    assert_eq!(
        cmd_rx.try_recv().expect("third LoadSubscriptionSource"),
        UiCommand::LoadSubscriptionSource("nebula".into())
    );
    ev_tx
        .send(BackendEvent::SubscriptionSourceLoaded {
            id: "nebula".into(),
            source: Some("https://old.example/sub?token=abc".into()),
        })
        .expect("send loaded source again");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
        s.subscriptions
            .edit_source
            .replace_text("https://new.example/sub?token=xyz");
        s.subscriptions.edit_source_dirty = true;
    });
    rt.frame(0.29);
    click_key(&mut rt, "sub-edit-save", 0.30);
    assert_eq!(
        cmd_rx
            .try_recv()
            .expect("EditSubscription URL update dispatched"),
        UiCommand::EditSubscription {
            id: "nebula".into(),
            name: "主力节点二".into(),
            source: Some("https://new.example/sub?token=xyz".into()),
        }
    );
    assert!(rt.state.subscriptions.edit_saving);
    assert!(rt.find("sub-edit-form").is_some());

    ev_tx
        .send(BackendEvent::SubscriptionEditFinished {
            id: "nebula".into(),
            ok: false,
            error: Some("订阅链接返回 HTTP 502".into()),
        })
        .expect("send failed edit");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    rt.frame(0.32);
    assert!(!rt.state.subscriptions.edit_saving);
    assert!(rt.find("sub-edit-form").is_some());
    assert!(rt.find("sub-edit-error").is_some());
    assert_eq!(
        rt.state.subscriptions.edit_source.text,
        "https://new.example/sub?token=xyz"
    );

    ev_tx
        .send(BackendEvent::SubscriptionEditFinished {
            id: "nebula".into(),
            ok: true,
            error: None,
        })
        .expect("send succeeded edit");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    rt.frame(0.35);
    assert!(rt.find("sub-edit-form").is_none());

    click_key(&mut rt, "sub-edit-nebula", 0.37);
    assert_eq!(
        cmd_rx.try_recv().expect("fourth LoadSubscriptionSource"),
        UiCommand::LoadSubscriptionSource("nebula".into())
    );
    ev_tx
        .send(BackendEvent::SubscriptionSourceLoaded {
            id: "nebula".into(),
            source: Some("https://new.example/sub?token=xyz".into()),
        })
        .expect("send loaded source for clear-to-keep");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
        s.subscriptions.edit_name.replace_text("清空链接改名");
        s.subscriptions.edit_source.clear();
        s.subscriptions.edit_source_dirty = true;
    });
    rt.frame(0.39);
    click_key(&mut rt, "sub-edit-save", 0.41);
    assert_eq!(
        cmd_rx
            .try_recv()
            .expect("clearing loaded URL must save rename-only with source: None"),
        UiCommand::EditSubscription {
            id: "nebula".into(),
            name: "清空链接改名".into(),
            source: None,
        }
    );
    assert!(rt.find("sub-edit-form").is_none());

    click_key(&mut rt, "sub-edit-nebula", 0.43);
    assert_eq!(
        cmd_rx.try_recv().expect("fifth LoadSubscriptionSource"),
        UiCommand::LoadSubscriptionSource("nebula".into())
    );
    rt.update(|s, _| {
        s.subscriptions
            .edit_source
            .replace_text("https://slow.example/sub");
        s.subscriptions.edit_source_dirty = true;
    });
    rt.frame(0.45);
    click_key(&mut rt, "sub-edit-save", 0.47);
    assert!(rt.state.subscriptions.edit_saving);
    assert_eq!(
        cmd_rx.try_recv().expect("slow URL edit dispatched"),
        UiCommand::EditSubscription {
            id: "nebula".into(),
            name: "清空链接改名".into(),
            source: Some("https://slow.example/sub".into()),
        }
    );
    click_key(&mut rt, "sub-edit-cancel", 0.49);
    assert!(rt.find("sub-edit-form").is_none());
    click_key(&mut rt, "sub-edit-nebula", 0.51);
    assert_eq!(
        cmd_rx.try_recv().expect("sixth LoadSubscriptionSource"),
        UiCommand::LoadSubscriptionSource("nebula".into())
    );
    rt.update(|s, _| {
        s.subscriptions.edit_name.replace_text("InProgressEdit");
    });
    rt.frame(0.53);
    ev_tx
        .send(BackendEvent::SubscriptionEditFinished {
            id: "nebula".into(),
            ok: true,
            error: None,
        })
        .expect("send stale edit finished");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    rt.frame(0.55);
    assert!(
        rt.find("sub-edit-form").is_some(),
        "stale SubscriptionEditFinished from cancelled save must not close reopened form"
    );
    assert_eq!(rt.state.subscriptions.edit_name.text, "InProgressEdit");
}
