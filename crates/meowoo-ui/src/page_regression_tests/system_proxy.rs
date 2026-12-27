use super::*;

#[test]
fn settings_page_displays_other_app_conflict_and_drives_takeover_confirmation() {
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
    app.active_port = Some(Port::try_new(17890).expect("valid port"));
    app.system_proxy = SystemProxyState::OtherApp {
        endpoint: "127.0.0.1:7890".into(),
    };

    let mut rt = Runtime::new(
        UiState::new(app, Some(bridge)),
        shell::view,
        (1280.0, 820.0),
        Env::new(true, 2.0),
    );
    rt.on_key = Some(on_key);
    rt.frame(0.0);

    rt.wheel(640.0, 400.0, -240.0);
    rt.frame(0.005);

    // Invalid port input under a fallback active_port (17890 != saved 7890) must revert to 17890.
    click_key(&mut rt, "set-port-in", 0.01);
    rt.update(|s, _| {
        s.port_edit.replace_text("80");
    });
    rt.frame(0.02);
    rt.key(KeyEvent {
        key: Key::Enter,
        mods: Mods::default(),
    });
    rt.frame(0.03);
    assert_eq!(rt.state.port_edit.text, "17890");
    assert_eq!(
        rt.state.app.settings.mixed_port,
        Port::DEFAULT_MIXED,
        "invalid port submission must not mutate saved settings.mixed_port"
    );
    assert!(cmd_rx.try_recv().is_err());
    assert!(
        rt.state.app.toast.is_none(),
        "port validation must use inline error instead of a blocking Error toast"
    );
    assert!(
        rt.find("set-port-error").is_some(),
        "inline port validation error should render beside set-port-in"
    );

    assert!(rt.find("set-sysproxy-other-badge").is_some());
    assert!(rt.find("set-sysproxy-other-status").is_some());
    assert!(rt.find("tb-sysproxy-conflict-dot").is_some());
    assert!(rt.find("sysproxy-takeover-card").is_none());

    click_key(&mut rt, "set-sysproxy", 0.05);
    assert_eq!(
        cmd_rx.try_recv().expect("ToggleSystemProxy dispatched"),
        UiCommand::ToggleSystemProxy
    );

    ev_tx
        .send(BackendEvent::SystemProxyTakeoverRequired(
            SystemProxyTakeoverPrompt {
                endpoint: "127.0.0.1:7890".into(),
                our_port: 17890,
                kind: SystemProxyConflictKind::ActiveLocalProxy,
            },
        ))
        .expect("send takeover required");
    rt.update(|s, _| {
        s.drain_backend_events();
    });
    rt.frame(0.10);

    assert!(rt.find("sysproxy-takeover-card").is_some());
    assert!(rt.find("sysproxy-takeover-confirm").is_some());
    assert!(rt.find("sysproxy-takeover-cancel").is_some());

    click_key(&mut rt, "sysproxy-takeover-cancel", 0.15);
    assert!(rt.find("sysproxy-takeover-card").is_none());
    assert!(cmd_rx.try_recv().is_err());

    ev_tx
        .send(BackendEvent::SystemProxyTakeoverRequired(
            SystemProxyTakeoverPrompt {
                endpoint: PAC_AUTO_CONFIG_ENDPOINT.into(),
                our_port: 17890,
                kind: SystemProxyConflictKind::PacAutoConfig,
            },
        ))
        .expect("send pac takeover");
    rt.update(|s, _| {
        s.drain_backend_events();
    });
    rt.frame(0.20);
    assert!(rt.find("sysproxy-takeover-card").is_some());
    rt.key(KeyEvent {
        key: Key::Escape,
        mods: Mods::default(),
    });
    rt.frame(0.25);
    assert!(rt.find("sysproxy-takeover-card").is_none());

    ev_tx
        .send(BackendEvent::SystemProxyTakeoverRequired(
            SystemProxyTakeoverPrompt {
                endpoint: PAC_AUTO_CONFIG_ENDPOINT.into(),
                our_port: 17890,
                kind: SystemProxyConflictKind::PacAutoConfig,
            },
        ))
        .expect("send pac takeover again");
    rt.update(|s, _| {
        s.drain_backend_events();
    });
    rt.frame(0.30);
    click_key(&mut rt, "sysproxy-takeover-confirm", 0.35);
    assert_eq!(
        cmd_rx
            .try_recv()
            .expect("ForceTakeoverSystemProxy dispatched"),
        UiCommand::ForceTakeoverSystemProxy
    );
    assert!(rt.find("sysproxy-takeover-card").is_none());

    ev_tx
        .send(BackendEvent::SystemProxy(SystemProxyState::Ours {
            port: 17890,
        }))
        .expect("send ours");
    rt.update(|s, _| {
        s.drain_backend_events();
    });
    rt.frame(0.40);
    assert!(rt.find("set-sysproxy-other-badge").is_none());
    assert!(rt.find("set-sysproxy-other-status").is_none());
    assert!(rt.find("tb-sysproxy-conflict-dot").is_none());
}

#[test]
fn sysproxy_optimistic_toggle_syncs_ui_surfaces_within_one_frame_and_handles_rapid_clicks() {
    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
    let (_ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(32);
    let bridge = UiBridge {
        command_tx: cmd_tx,
        event_rx: ev_rx,
        on_waker_ready: None,
        on_ready: None,
        on_quit: None,
    };

    let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
    app.page = Page::Settings;
    app.active_port = Some(Port::try_new(17890).expect("valid port"));
    app.system_proxy = SystemProxyState::Off;

    let mut main_rt = Runtime::new(
        UiState::new(app.clone(), Some(bridge)),
        shell::view,
        (1280.0, 820.0),
        Env::new(true, 2.0),
    );
    main_rt.frame(0.0);

    let (mut mb_rt, mb_cmd_rx) = make_menubar_preview_runtime(app, (340.0, 820.0), true);

    assert!(!switch_checked(&main_rt, "tb-sysproxy"));
    assert!(!switch_checked(&main_rt, "set-sysproxy"));
    assert!(!switch_checked(&mb_rt, "mb-sysproxy-sw"));

    // 1. Entry #1 (Toolbar switch): flips within 1 frame without waiting for backend event.
    let t0 = std::time::Instant::now();
    click_key(&mut main_rt, "tb-sysproxy", 0.016);
    assert!(
        t0.elapsed() < std::time::Duration::from_millis(50),
        "optimistic toolbar toggle must settle within 50ms"
    );
    assert_eq!(
        main_rt.state.app.system_proxy,
        SystemProxyState::Ours { port: 17890 }
    );
    assert!(switch_checked(&main_rt, "tb-sysproxy"));
    assert!(switch_checked(&main_rt, "set-sysproxy"));
    assert_eq!(
        cmd_rx.try_recv().expect("toolbar ToggleSystemProxy"),
        UiCommand::ToggleSystemProxy
    );
    let snap = main_rt.state.app.clone();
    mb_rt.update(|p, _| p.app = snap);
    mb_rt.frame(0.016);
    assert!(switch_checked(&mb_rt, "mb-sysproxy-sw"));

    // 2. Entry #2 (Settings switch): turns Off within 1 frame across toolbar and settings.
    click_key(&mut main_rt, "set-sysproxy", 0.032);
    assert_eq!(main_rt.state.app.system_proxy, SystemProxyState::Off);
    assert!(!switch_checked(&main_rt, "tb-sysproxy"));
    assert!(!switch_checked(&main_rt, "set-sysproxy"));
    assert_eq!(
        cmd_rx.try_recv().expect("settings ToggleSystemProxy"),
        UiCommand::ToggleSystemProxy
    );
    let snap = main_rt.state.app.clone();
    mb_rt.update(|p, _| p.app = snap);
    mb_rt.frame(0.032);
    assert!(!switch_checked(&mb_rt, "mb-sysproxy-sw"));

    // 3. Menubar preview tile + inner switch: flips immediately and emits once (no double-toggle bubble).
    click_key(&mut mb_rt, "mb-sysproxy", 0.048);
    assert_eq!(
        mb_rt.state.app.system_proxy,
        SystemProxyState::Ours { port: 17890 }
    );
    assert!(switch_checked(&mb_rt, "mb-sysproxy-sw"));
    assert_eq!(
        mb_cmd_rx
            .try_recv()
            .expect("menubar tile ToggleSystemProxy"),
        UiCommand::ToggleSystemProxy
    );
    assert!(mb_cmd_rx.try_recv().is_err());

    click_key(&mut mb_rt, "mb-sysproxy-sw", 0.064);
    assert_eq!(mb_rt.state.app.system_proxy, SystemProxyState::Off);
    assert!(!switch_checked(&mb_rt, "mb-sysproxy-sw"));
    assert_eq!(
        mb_cmd_rx
            .try_recv()
            .expect("menubar switch ToggleSystemProxy"),
        UiCommand::ToggleSystemProxy
    );
    assert!(
        mb_cmd_rx.try_recv().is_err(),
        "clicking mb-sysproxy-sw must emit ToggleSystemProxy exactly once"
    );

    click_key(&mut main_rt, "tb-sysproxy", 0.096);
    click_key(&mut main_rt, "tb-sysproxy", 0.112);
    click_key(&mut main_rt, "tb-sysproxy", 0.128);
    assert_eq!(
        main_rt.state.app.system_proxy,
        SystemProxyState::Ours { port: 17890 }
    );
    assert!(switch_checked(&main_rt, "tb-sysproxy"));
    assert!(switch_checked(&main_rt, "set-sysproxy"));
}

#[test]
fn sysproxy_optimistic_toggle_rolls_back_cleanly_on_conflict_and_failure() {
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
    app.active_port = Some(Port::try_new(17890).expect("valid port"));
    app.system_proxy = SystemProxyState::OtherApp {
        endpoint: "127.0.0.1:7890".into(),
    };

    let mut rt = Runtime::new(
        UiState::new(app, Some(bridge)),
        shell::view,
        (1280.0, 820.0),
        Env::new(true, 2.0),
    );
    rt.frame(0.0);
    assert!(!switch_checked(&rt, "tb-sysproxy"));
    assert!(!switch_checked(&rt, "set-sysproxy"));

    // 1. Optimistic enable from OtherApp -> backend reports active conflict -> rolls back to OtherApp + takeover card.
    click_key(&mut rt, "tb-sysproxy", 0.016);
    assert_eq!(
        cmd_rx.try_recv().expect("ToggleSystemProxy dispatched"),
        UiCommand::ToggleSystemProxy
    );
    assert!(
        switch_checked(&rt, "tb-sysproxy") && switch_checked(&rt, "set-sysproxy"),
        "both switches must turn on optimistically within 1 frame"
    );

    ev_tx
        .send(BackendEvent::SystemProxy(SystemProxyState::OtherApp {
            endpoint: "127.0.0.1:7890".into(),
        }))
        .expect("send conflict state");
    ev_tx
        .send(BackendEvent::SystemProxyTakeoverRequired(
            SystemProxyTakeoverPrompt {
                endpoint: "127.0.0.1:7890".into(),
                our_port: 17890,
                kind: SystemProxyConflictKind::ActiveLocalProxy,
            },
        ))
        .expect("send takeover prompt");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    rt.frame(0.032);
    assert!(
        !switch_checked(&rt, "tb-sysproxy") && !switch_checked(&rt, "set-sysproxy"),
        "conflict must roll both switches cleanly back to off"
    );
    assert!(!rt.state.app.system_proxy.is_ours());
    assert!(rt.find("sysproxy-takeover-card").is_some());
    assert!(rt.find("tb-sysproxy-conflict-dot").is_some());
    assert!(rt.find("set-sysproxy-other-badge").is_some());

    // 2. Confirm takeover -> optimistic on -> backend force takeover fails -> rolls back to OtherApp + error toast.
    click_key(&mut rt, "sysproxy-takeover-confirm", 0.048);
    assert_eq!(
        cmd_rx
            .try_recv()
            .expect("ForceTakeoverSystemProxy dispatched"),
        UiCommand::ForceTakeoverSystemProxy
    );
    assert!(rt.find("sysproxy-takeover-card").is_none());
    assert!(switch_checked(&rt, "tb-sysproxy") && switch_checked(&rt, "set-sysproxy"));

    ev_tx
        .send(BackendEvent::SystemProxy(SystemProxyState::OtherApp {
            endpoint: "127.0.0.1:7890".into(),
        }))
        .expect("send rollback state");
    ev_tx
        .send(BackendEvent::Toast(ToastNotice::new(
            ToastLevel::Error,
            "接管系统代理失败",
            Some("无法读写 macOS 系统代理设置，请检查当前网络服务或系统权限后重试。".into()),
            None,
        )))
        .expect("send failure toast");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    rt.frame(0.064);
    assert!(!switch_checked(&rt, "tb-sysproxy") && !switch_checked(&rt, "set-sysproxy"));
    assert!(!rt.state.app.system_proxy.is_ours());
    assert!(rt.find("toast-card").is_some());

    // 3. Toggle Off -> On failure rolls back to Off + toast; Toggle Ours -> Off failure rolls back to Ours + toast.
    rt.update(|s, _| {
        s.app.system_proxy = SystemProxyState::Off;
        s.app.toast = None;
    });
    rt.frame(0.080);
    click_key(&mut rt, "set-sysproxy", 0.096);
    assert!(switch_checked(&rt, "tb-sysproxy") && switch_checked(&rt, "set-sysproxy"));
    assert_eq!(
        cmd_rx.try_recv().expect("ToggleSystemProxy dispatched"),
        UiCommand::ToggleSystemProxy
    );
    ev_tx
        .send(BackendEvent::SystemProxy(SystemProxyState::Off))
        .expect("send off rollback");
    ev_tx
        .send(BackendEvent::Toast(ToastNotice::new(
            ToastLevel::Error,
            "切换系统代理失败",
            Some("无法读写 macOS 系统代理设置，请检查当前网络服务或系统权限后重试。".into()),
            None,
        )))
        .expect("send toggle failure toast");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    rt.frame(0.112);
    assert!(!switch_checked(&rt, "tb-sysproxy") && !switch_checked(&rt, "set-sysproxy"));
    assert!(rt.find("toast-card").is_some());

    rt.update(|s, _| {
        s.app.system_proxy = SystemProxyState::Ours { port: 17890 };
        s.app.toast = None;
    });
    rt.frame(0.128);
    click_key(&mut rt, "tb-sysproxy", 0.144);
    assert!(!switch_checked(&rt, "tb-sysproxy") && !switch_checked(&rt, "set-sysproxy"));
    assert_eq!(
        cmd_rx.try_recv().expect("ToggleSystemProxy dispatched"),
        UiCommand::ToggleSystemProxy
    );
    ev_tx
        .send(BackendEvent::SystemProxy(SystemProxyState::Ours {
            port: 17890,
        }))
        .expect("send ours rollback");
    ev_tx
        .send(BackendEvent::Toast(ToastNotice::new(
            ToastLevel::Error,
            "切换系统代理失败",
            Some("无法读写 macOS 系统代理设置，请检查当前网络服务或系统权限后重试。".into()),
            None,
        )))
        .expect("send disable failure toast");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    rt.frame(0.160);
    assert!(switch_checked(&rt, "tb-sysproxy") && switch_checked(&rt, "set-sysproxy"));
    assert!(rt.state.app.system_proxy.is_ours());
    assert!(rt.find("toast-card").is_some());
}

#[test]
fn settings_sysproxy_bypass_keeps_draft_and_retries_when_queue_is_full() {
    for (action, expected) in [
        (
            "set-sysproxy-bypass-save",
            vec!["127.0.0.1".into(), "corp.local".into()],
        ),
        (
            "set-sysproxy-bypass-reset",
            meowoo_model::default_system_proxy_bypass(),
        ),
    ] {
        let (mut rt, _rx) = make_runtime(Page::Settings);
        let (full, commands) = mpsc::sync_channel(1);
        full.try_send(UiCommand::ReloadConfig).unwrap();
        rt.update(|s, tx| {
            s.bridge.as_mut().unwrap().command_tx = full;
            s.app.settings.system_proxy_bypass = vec!["office.local".into()];
            tx.scroll_center_in_instant("content-scroll", "set-sysproxy-bypass-row");
        });
        rt.frame(0.05);
        click_key(&mut rt, "set-sysproxy-bypass-edit", 0.1);
        rt.frame(0.5);
        click_key(&mut rt, "set-sysproxy-bypass-in", 0.6);
        let draft = "127.0.0.1, corp.local\n127.0.0.1";
        replace_focused_input_via_keyboard(&mut rt, draft, 0.7);
        click_key(&mut rt, action, 0.8);
        assert_eq!(rt.state.sysproxy_bypass_edit.text, draft);
        assert_eq!(rt.state.app.settings.system_proxy_bypass, ["office.local"]);
        assert!(
            texts_under_key(&rt, "set-sysproxy-bypass-error")
                .join("")
                .contains("重试")
        );
        assert_eq!(commands.try_recv().unwrap(), UiCommand::ReloadConfig);
        rt.frame(1.2);
        click_key(&mut rt, action, 1.3);
        assert!(!rt.state.sysproxy_bypass_open);
        assert!(rt.state.sysproxy_bypass_error.is_none());
        assert_eq!(rt.state.app.settings.system_proxy_bypass, expected);
        assert_eq!(
            commands.try_recv().unwrap(),
            UiCommand::SetSystemProxyBypass(expected)
        );
    }
}

#[test]
fn settings_sysproxy_bypass_editor_validates_saves_resets_and_fits_both_viewports() {
    use meowoo_model::default_system_proxy_bypass;

    for (theme, dark) in [
        (ThemePreference::Dark, true),
        (ThemePreference::Light, false),
    ] {
        for (w, h) in [(960.0_f32, 640.0_f32), (1280.0_f32, 820.0_f32)] {
            let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
            let (_ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(32);
            let bridge = UiBridge {
                command_tx: cmd_tx,
                event_rx: ev_rx,
                on_waker_ready: None,
                on_ready: None,
                on_quit: None,
            };

            let mut app = AppState::demo_fixture(theme, false);
            app.page = Page::Settings;
            let mut rt = Runtime::new(
                UiState::new(app, Some(bridge)),
                shell::view,
                (w, h),
                Env::new(dark, 2.0),
            );
            rt.on_key = Some(on_key);
            rt.frame(0.0);

            rt.wheel(w * 0.6, h * 0.5, -240.0);
            rt.frame(0.02);

            let summary_texts = texts_under_key(&rt, "set-sysproxy-bypass-summary");
            assert!(
                summary_texts
                    .iter()
                    .any(|s| s.contains("默认优先遵循系统 /etc/hosts")),
                "{theme:?} {w}x{h}: summary must mention /etc/hosts precedence, got {summary_texts:?}"
            );
            let count_texts = texts_under_key(&rt, "set-sysproxy-bypass-count");
            assert!(
                count_texts.iter().any(|s| s.contains("9 项")),
                "{theme:?} {w}x{h}: expected default 9 项 badge, got {count_texts:?}"
            );
            assert!(rt.find("set-sysproxy-bypass-form").is_none());

            click_key(&mut rt, "set-sysproxy-bypass-edit", 0.05);
            rt.frame(0.35);
            assert!(rt.find("set-sysproxy-bypass-form").is_some());
            assert!(rt.find("set-sysproxy-bypass-in").is_some());
            assert!(rt.find("set-sysproxy-bypass-reset").is_some());
            assert!(rt.find("set-sysproxy-bypass-cancel").is_some());
            assert!(rt.find("set-sysproxy-bypass-save").is_some());

            let (form_rect, _) = rt
                .presented("set-sysproxy-bypass-form")
                .expect("bypass form presented");
            assert!(
                form_rect[0] >= SIDEBAR_WIDTH && form_rect[0] + form_rect[2] <= w,
                "{theme:?} {w}x{h}: form horizontal bounds overflow: {form_rect:?}"
            );

            for (bad_raw, expected_substr, t) in [
                ("127.0.0.1, -setwebproxy", "不能以「-」开头", 0.40),
                ("127.0.0.1\nbad host.local", "包含空白字符", 0.50),
            ] {
                click_key(&mut rt, "set-sysproxy-bypass-in", t);
                replace_focused_input_via_keyboard(&mut rt, bad_raw, t + 0.02);
                click_key(&mut rt, "set-sysproxy-bypass-save", t + 0.04);
                rt.frame(t + 0.08);

                assert!(
                    cmd_rx.try_recv().is_err(),
                    "invalid bypass '{bad_raw}' must not dispatch SetSystemProxyBypass"
                );
                assert!(rt.find("toast-card").is_none());
                assert!(rt.find("set-sysproxy-bypass-form").is_some());
                let err_texts = texts_under_key(&rt, "set-sysproxy-bypass-error");
                assert!(
                    err_texts.iter().any(|s| s.contains(expected_substr)),
                    "{theme:?} {w}x{h}: expected '{expected_substr}', got {err_texts:?}"
                );
                let (in_rect, _) = rt
                    .presented("set-sysproxy-bypass-in")
                    .expect("input presented");
                let (err_rect, _) = rt
                    .presented("set-sysproxy-bypass-error")
                    .expect("error presented");
                assert_eq!(
                    rect_intersection_area(in_rect, err_rect),
                    0.0,
                    "set-sysproxy-bypass-error must not overlap set-sysproxy-bypass-in"
                );
            }

            click_key(&mut rt, "set-sysproxy-bypass-in", 0.60);
            replace_focused_input_via_keyboard(&mut rt, "127.0.0.1, corp.local; 127.0.0.1", 0.62);
            assert!(rt.find("set-sysproxy-bypass-error").is_none());
            click_key(&mut rt, "set-sysproxy-bypass-save", 0.65);
            rt.frame(0.70);
            assert_eq!(
                cmd_rx.try_recv().expect("SetSystemProxyBypass dispatched"),
                UiCommand::SetSystemProxyBypass(vec!["127.0.0.1".into(), "corp.local".into(),])
            );
            assert!(rt.find("set-sysproxy-bypass-form").is_none());
            assert!(
                texts_under_key(&rt, "set-sysproxy-bypass-count")
                    .iter()
                    .any(|s| s.contains("2 项"))
            );

            click_key(&mut rt, "set-sysproxy-bypass-edit", 0.75);
            rt.frame(0.80);
            click_key(&mut rt, "set-sysproxy-bypass-in", 0.82);
            replace_focused_input_via_keyboard(&mut rt, "   ", 0.84);
            click_key(&mut rt, "set-sysproxy-bypass-save", 0.86);
            rt.frame(0.90);
            assert_eq!(
                cmd_rx
                    .try_recv()
                    .expect("empty SetSystemProxyBypass dispatched"),
                UiCommand::SetSystemProxyBypass(Vec::new())
            );
            assert!(
                texts_under_key(&rt, "set-sysproxy-bypass-count")
                    .iter()
                    .any(|s| s.contains("0 项"))
            );

            click_key(&mut rt, "set-sysproxy-bypass-edit", 0.95);
            rt.frame(1.00);
            click_key(&mut rt, "set-sysproxy-bypass-reset", 1.02);
            rt.frame(1.06);
            assert_eq!(
                cmd_rx
                    .try_recv()
                    .expect("reset SetSystemProxyBypass dispatched"),
                UiCommand::SetSystemProxyBypass(default_system_proxy_bypass())
            );
            assert!(rt.find("set-sysproxy-bypass-form").is_none());
            assert!(
                texts_under_key(&rt, "set-sysproxy-bypass-count")
                    .iter()
                    .any(|s| s.contains("9 项"))
            );
        }
    }

    for (scene_name, dark) in [
        ("settings-sysproxy-bypass", true),
        ("settings-sysproxy-bypass-light", false),
    ] {
        let (_, init) = crate::SCENES
            .iter()
            .find(|(name, _)| *name == scene_name)
            .unwrap_or_else(|| panic!("missing scene {scene_name}"));
        let mut rt = Runtime::new(
            UiState::new(AppState::demo_fixture(ThemePreference::Dark, false), None),
            shell::view,
            (960.0, 640.0),
            Env::new(dark, 2.0),
        );
        rt.update(|s, _| init(s));
        rt.frame(0.0);
        rt.wheel(640.0, 400.0, -240.0);
        rt.frame(0.05);
        assert!(rt.find("set-sysproxy-bypass-form").is_some());
        assert!(rt.find("set-sysproxy-bypass-in").is_some());
        let (in_rect, _) = rt
            .presented("set-sysproxy-bypass-in")
            .unwrap_or_else(|| panic!("{scene_name}: set-sysproxy-bypass-in not presented"));
        assert!(
            in_rect[0] >= SIDEBAR_WIDTH && in_rect[0] + in_rect[2] <= 960.0 && in_rect[3] >= 40.0,
            "{scene_name}: unexpected bypass input bounds {in_rect:?}"
        );
    }
}
