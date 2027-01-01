use super::*;

#[test]
fn settings_page_switches_theme_dns_mode_channel_and_log_level() {
    let (mut rt, cmd_rx) = make_runtime(Page::Settings);

    assert!(rt.find("page-Settings").is_some());

    click_key(&mut rt, "theme-浅色", 0.05);
    assert_eq!(rt.state.app.settings.theme, ThemePreference::Light);
    assert!(matches!(
        cmd_rx.try_recv().expect("SetTheme dispatched"),
        UiCommand::SetTheme(ThemePreference::Light)
    ));

    rt.wheel(640.0, 400.0, -500.0);
    rt.frame(0.08);

    assert!(rt.find("dns-mode-redir").is_none());
    click_key(&mut rt, "set-dns-override", 0.09);
    assert_eq!(
        cmd_rx.try_recv().expect("SetDnsStrategy dispatched"),
        UiCommand::SetDnsStrategy(meowoo_model::DnsConfigStrategy::Override)
    );

    rt.wheel(640.0, 400.0, -160.0);
    rt.frame(0.095);

    click_key(&mut rt, "dns-mode-redir", 0.10);
    assert_eq!(
        cmd_rx.try_recv().expect("SetDnsMode dispatched"),
        UiCommand::SetDnsMode(DnsMode::RedirHost)
    );

    rt.wheel(640.0, 400.0, -560.0);
    rt.frame(0.15);

    click_key(&mut rt, "ch-alpha", 0.20);
    assert_eq!(
        cmd_rx.try_recv().expect("SetUpdateChannel dispatched"),
        UiCommand::SetUpdateChannel(UpdateChannel::Alpha)
    );

    click_key(&mut rt, "set-lv-err", 0.25);
    assert_eq!(
        cmd_rx.try_recv().expect("SetLogLevel dispatched"),
        UiCommand::SetLogLevel(LogLevel::Error)
    );
}

#[test]
fn settings_port_validation_960x640_non_overlapping_and_direct_recovery() {
    for (theme, dark) in [
        (ThemePreference::Dark, true),
        (ThemePreference::Light, false),
    ] {
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
        let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(32);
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
            (960.0, 640.0),
            Env::new(dark, 2.0),
        );
        rt.on_key = Some(on_key);
        rt.frame(0.0);

        // Scroll Network section so `set-port-in` sits in the lower-right area of the 960x640 viewport.
        rt.wheel(640.0, 400.0, -340.0);
        rt.frame(0.02);

        let (initial_port_rect, _) = rt
            .presented("set-port-in")
            .expect("set-port-in rendered at 960x640");
        assert!(
            initial_port_rect[0] >= SIDEBAR_WIDTH
                && initial_port_rect[0] + initial_port_rect[2] <= 960.0
                && initial_port_rect[1] >= 52.0
                && initial_port_rect[1] + initial_port_rect[3] <= 640.0,
            "set-port-in must be visible inside 960x640 content viewport: {initial_port_rect:?}"
        );

        // 1. Out-of-range (<1024 and >65535) and non-numeric submissions must show inline error
        //    with zero overlap against `set-port-in` and zero floating `toast-card`.
        let invalid_cases = [
            ("80", "超出范围", 0.05),
            ("70000", "超出范围", 0.15),
            ("abc", "格式不正确", 0.25),
        ];
        for (raw, expected_substr, t) in invalid_cases {
            click_key(&mut rt, "set-port-in", t);
            replace_focused_input_via_keyboard(&mut rt, raw, t + 0.02);
            rt.key(KeyEvent {
                key: Key::Enter,
                mods: Mods::default(),
            });
            rt.frame(t + 0.04);

            assert_eq!(
                rt.state.port_edit.text,
                Port::DEFAULT_MIXED.to_string(),
                "invalid port '{raw}' must revert to active mixed port"
            );
            assert!(
                cmd_rx.try_recv().is_err(),
                "invalid port '{raw}' must not dispatch SetMixedPort"
            );
            assert!(
                rt.find("toast-card").is_none(),
                "invalid port '{raw}' must not spawn a floating toast-card"
            );
            let err_texts = texts_under_key(&rt, "set-port-error");
            assert!(
                err_texts.iter().any(|s| s.contains(expected_substr)),
                "expected '{expected_substr}' in set-port-error for '{raw}', got {err_texts:?}"
            );

            let (port_rect, _) = rt
                .presented("set-port-in")
                .expect("set-port-in presented after invalid submit");
            let (err_rect, _) = rt
                .presented("set-port-error")
                .expect("set-port-error presented after invalid submit");
            assert_eq!(
                rect_intersection_area(port_rect, err_rect),
                0.0,
                "set-port-error ({err_rect:?}) must have zero intersection with set-port-in ({port_rect:?})"
            );
            assert!(
                err_rect[0] >= SIDEBAR_WIDTH
                    && err_rect[0] + err_rect[2] <= 960.0
                    && err_rect[1] >= 52.0
                    && err_rect[1] + err_rect[3] <= 640.0,
                "set-port-error must remain visible inside 960x640 content viewport: {err_rect:?}"
            );
        }

        // 2. Without closing any overlay, user directly clicks `set-port-in`, types a valid port,
        //    clears the inline error on edit, and submits cleanly.
        click_key(&mut rt, "set-port-in", 0.35);
        replace_focused_input_via_keyboard(&mut rt, "18080", 0.37);
        assert!(
            rt.find("set-port-error").is_none(),
            "typing a new port must clear inline set-port-error immediately"
        );
        rt.key(KeyEvent {
            key: Key::Enter,
            mods: Mods::default(),
        });
        rt.frame(0.40);
        assert_eq!(
            cmd_rx.try_recv().expect("SetMixedPort dispatched"),
            UiCommand::SetMixedPort(Port::try_new(18080).expect("valid port"))
        );
        assert!(rt.find("set-port-error").is_none());
        assert_eq!(rt.state.port_edit.text, "18080");

        // 3. Even when a persistent backend Error Toast is visible at 960x640 (e.g. port bind
        //    failure), bottom-center placement keeps `toast-card` strictly clear of `set-port-in`,
        //    toolbar, and macOS traffic lights, and `set-port-in` stays directly clickable.
        ev_tx
            .send(BackendEvent::Toast(ToastNotice::new(
                ToastLevel::Error,
                "修改代理端口失败（已回滚）",
                Some("端口 18080 已被其他进程占用".into()),
                None,
            )))
            .expect("send backend error toast");
        rt.update(|s, _| {
            assert!(s.drain_backend_events());
        });
        rt.frame(0.45);

        let (toast_rect, _) = rt
            .presented("toast-card")
            .expect("backend error toast-card rendered");
        let (port_rect, _) = rt
            .presented("set-port-in")
            .expect("set-port-in still presented with toast visible");
        assert_eq!(
            rect_intersection_area(toast_rect, port_rect),
            0.0,
            "bottom-center toast-card ({toast_rect:?}) must not overlap set-port-in ({port_rect:?})"
        );
        assert!(
            toast_rect[0] >= SIDEBAR_WIDTH
                && toast_rect[0] + toast_rect[2] <= 960.0
                && toast_rect[1] >= 52.0
                && toast_rect[1] + toast_rect[3] <= 640.0,
            "toast-card must stay inside main content bounds clear of traffic lights and toolbar: {toast_rect:?}"
        );

        // User can edit and re-submit `set-port-in` directly without closing `toast-card`.
        click_key(&mut rt, "set-port-in", 0.50);
        replace_focused_input_via_keyboard(&mut rt, "18090", 0.52);
        rt.key(KeyEvent {
            key: Key::Enter,
            mods: Mods::default(),
        });
        rt.frame(0.55);
        assert_eq!(
            cmd_rx
                .try_recv()
                .expect("SetMixedPort dispatched with toast still open"),
            UiCommand::SetMixedPort(Port::try_new(18090).expect("valid port"))
        );

        // 4. Takeover confirmation card still takes precedence over toast at bottom-right and
        //    stays clear of macOS traffic lights.
        ev_tx
            .send(BackendEvent::SystemProxyTakeoverRequired(
                SystemProxyTakeoverPrompt {
                    endpoint: "127.0.0.1:7890".into(),
                    our_port: 7890,
                    kind: SystemProxyConflictKind::ActiveLocalProxy,
                },
            ))
            .expect("send takeover prompt");
        rt.update(|s, _| {
            assert!(s.drain_backend_events());
        });
        rt.frame(0.60);
        assert!(rt.find("toast-card").is_none());
        let (takeover_rect, _) = rt
            .presented("sysproxy-takeover-card")
            .expect("sysproxy-takeover-card takes precedence over toast");
        assert!(
            takeover_rect[0] >= SIDEBAR_WIDTH
                && takeover_rect[0] + takeover_rect[2] <= 960.0
                && takeover_rect[1] >= 52.0
                && takeover_rect[1] + takeover_rect[3] <= 640.0,
            "sysproxy-takeover-card must fit within 960x640 main canvas: {takeover_rect:?}"
        );
    }
}

#[test]
fn settings_and_rules_inputs_use_text_edit_clear_preventing_cmd_z_resurrection() {
    let cmd_z = KeyEvent {
        key: Key::Command('z'),
        mods: Mods {
            cmd: true,
            ..Mods::default()
        },
    };
    let cmd_shift_z = KeyEvent {
        key: Key::Command('z'),
        mods: Mods {
            cmd: true,
            shift: true,
            ..Mods::default()
        },
    };

    let (mut rt, cmd_rx, events) = make_event_runtime(Page::Settings);
    click_key(&mut rt, "sub-add-btn", 0.05);
    click_key(&mut rt, "sub-name-in", 0.08);
    rt.key(KeyEvent {
        key: Key::Text("Corp".into()),
        mods: Mods::default(),
    });
    rt.key(KeyEvent {
        key: Key::Text(" ".into()),
        mods: Mods::default(),
    });
    rt.key(KeyEvent {
        key: Key::Text("VPN".into()),
        mods: Mods::default(),
    });
    click_key(&mut rt, "sub-url-in", 0.10);
    rt.key(KeyEvent {
        key: Key::Text("https://secret.example".into()),
        mods: Mods::default(),
    });
    rt.key(KeyEvent {
        key: Key::Backspace,
        mods: Mods::default(),
    });
    rt.key(KeyEvent {
        key: Key::Text("e/sub?token=topsecret".into()),
        mods: Mods::default(),
    });
    rt.frame(0.15);
    assert_eq!(
        rt.state.subscriptions.source_edit.text,
        "https://secret.example/sub?token=topsecret"
    );

    rt.key(cmd_z.clone());
    rt.frame(0.17);
    assert!(rt.state.subscriptions.source_edit.is_secure());
    assert_eq!(
        rt.state.subscriptions.source_edit.text, "https://secret.example/sub?token=topsecret",
        "secure editors have no undo history"
    );
    rt.key(cmd_shift_z.clone());
    rt.frame(0.18);
    assert_eq!(
        rt.state.subscriptions.source_edit.text,
        "https://secret.example/sub?token=topsecret"
    );

    click_key(&mut rt, "sub-save", 0.20);
    let UiCommand::PreviewSubscription { request_id, source } = cmd_rx.try_recv().unwrap() else {
        panic!("expected URL preview");
    };
    assert_eq!(source, rt.state.subscriptions.source_edit.text);
    events
        .send(BackendEvent::SubscriptionPreview {
            request_id,
            result: Ok(meowoo_model::SubscriptionPreview {
                kind: meowoo_model::SubscriptionSourceInputKind::RemoteUrl,
                source_label: "https://secret.example".into(),
                suggested_name: "secret.example".into(),
                node_count: 10,
            }),
        })
        .unwrap();
    rt.update(|s, _| {
        s.drain_backend_events();
    });
    rt.frame(0.21);
    click_key(&mut rt, "sub-import-activate", 0.22);
    assert_eq!(
        cmd_rx.try_recv().unwrap(),
        UiCommand::ConfirmSubscription {
            request_id,
            name: "Corp VPN".into(),
            activate: true,
        }
    );
    events
        .send(BackendEvent::SubscriptionImportResult {
            request_id,
            result: Ok("corp".into()),
        })
        .unwrap();
    rt.update(|s, _| {
        s.drain_backend_events();
    });
    rt.frame(0.23);
    assert!(rt.state.subscriptions.name_edit.text.is_empty());
    assert!(rt.state.subscriptions.source_edit.text.is_empty());

    click_key(&mut rt, "sub-add-btn", 0.25);
    click_key(&mut rt, "sub-name-in", 0.28);
    rt.key(cmd_z.clone());
    rt.key(cmd_shift_z.clone());
    rt.frame(0.29);
    assert!(
        rt.state.subscriptions.name_edit.text.is_empty(),
        "Cmd+Z must not resurrect submitted subscription name: got {:?}",
        rt.state.subscriptions.name_edit.text
    );
    click_key(&mut rt, "sub-url-in", 0.30);
    rt.key(cmd_z.clone());
    rt.key(cmd_shift_z.clone());
    rt.frame(0.35);
    assert!(
        rt.state.subscriptions.source_edit.text.is_empty(),
        "Cmd+Z must not resurrect submitted secret subscription URL: got {:?}",
        rt.state.subscriptions.source_edit.text
    );

    click_key(&mut rt, "sub-edit-nebula", 0.38);
    click_key(&mut rt, "sub-edit-url-in", 0.40);
    rt.key(KeyEvent {
        key: Key::Text("https://edit-secret.example/sub?token=abc".into()),
        mods: Mods::default(),
    });
    rt.key(KeyEvent {
        key: Key::Backspace,
        mods: Mods::default(),
    });
    rt.key(KeyEvent {
        key: Key::Text("d".into()),
        mods: Mods::default(),
    });
    rt.frame(0.42);
    assert_eq!(
        rt.state.subscriptions.edit_source.text,
        "https://edit-secret.example/sub?token=abd"
    );
    click_key(&mut rt, "sub-edit-cancel", 0.45);
    assert!(rt.state.subscriptions.edit_name.text.is_empty());
    assert!(rt.state.subscriptions.edit_source.text.is_empty());

    click_key(&mut rt, "sub-edit-nebula", 0.48);
    click_key(&mut rt, "sub-edit-url-in", 0.50);
    rt.key(cmd_z.clone());
    rt.key(cmd_shift_z.clone());
    rt.frame(0.52);
    assert!(
        rt.state.subscriptions.edit_source.text.is_empty(),
        "Cmd+Z must not resurrect cancelled edit subscription URL: got {:?}",
        rt.state.subscriptions.edit_source.text
    );

    let (mut rule_rt, rule_cmd_rx) = make_runtime(Page::Rules);
    click_key(&mut rule_rt, "rule-add-open", 0.05);
    click_key(&mut rule_rt, "add-rule-input", 0.10);
    rule_rt.key(KeyEvent {
        key: Key::Text("DOMAIN,private.example,".into()),
        mods: Mods::default(),
    });
    rule_rt.key(KeyEvent {
        key: Key::Backspace,
        mods: Mods::default(),
    });
    rule_rt.key(KeyEvent {
        key: Key::Text(",DIRECT".into()),
        mods: Mods::default(),
    });
    rule_rt.frame(0.15);
    assert_eq!(
        rule_rt.state.rules.draft.text,
        "DOMAIN,private.example,DIRECT"
    );

    click_key(&mut rule_rt, "add-rule-submit", 0.20);
    assert!(matches!(
        rule_cmd_rx.try_recv().expect("AppendRule"),
        UiCommand::AppendRule { .. }
    ));
    assert!(rule_rt.state.rules.draft.text.is_empty());

    click_key(&mut rule_rt, "rule-add-open", 0.25);
    click_key(&mut rule_rt, "add-rule-input", 0.30);
    rule_rt.key(cmd_z);
    rule_rt.key(cmd_shift_z);
    rule_rt.frame(0.35);
    assert!(
        rule_rt.state.rules.draft.text.is_empty(),
        "Cmd+Z must not resurrect submitted rule draft: got {:?}",
        rule_rt.state.rules.draft.text
    );
}

#[test]
fn settings_port_edit_focused_guard_and_update_edge_states_and_compat_colors() {
    use meowoo_model::CompatibilityStatus;

    let (cmd_tx, _cmd_rx) = mpsc::sync_channel::<UiCommand>(16);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(16);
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
        (1280.0, 820.0),
        Env::new(true, 2.0),
    );
    rt.frame(0.0);
    rt.wheel(640.0, 400.0, -280.0);
    rt.frame(0.05);

    click_key(&mut rt, "set-port-in", 0.10);
    assert!(rt.state.port_edit.focused);
    rt.update(|s, _| {
        s.port_edit.replace_text("199");
    });
    rt.frame(0.12);
    ev_tx
        .send(BackendEvent::ActivePort(Port::try_new(7890).expect("port")))
        .expect("send active port");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    assert_eq!(
        rt.state.port_edit.text, "199",
        "in-progress focused port edit must not be overwritten by background ActivePort"
    );

    rt.update(|s, _| {
        s.port_edit.focused = false;
    });
    ev_tx
        .send(BackendEvent::ActivePort(
            Port::try_new(18080).expect("port"),
        ))
        .expect("send active port 2");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    assert_eq!(rt.state.port_edit.text, "18080");

    rt.wheel(640.0, 400.0, -600.0);
    rt.update(|s, _| {
        s.app.core_status = CoreStatus::Stopped;
        s.app.app_update = AppUpdateStatus::Downloading {
            version: "0.9.0".into(),
            received_bytes: 4_194_304,
            total_bytes: 0,
        };
    });
    rt.frame(0.20);
    let core_texts = texts_under_key(&rt, "core-update-row");
    assert!(
        core_texts.iter().any(|t| t == "—"),
        "stopped core must show placeholder '—', got {core_texts:?}"
    );
    assert!(
        core_texts.iter().all(|t| !t.contains("v—")),
        "stopped core must never render 'v—': {core_texts:?}"
    );
    assert!(
        rt.find("app-update-shimmer").is_some(),
        "total_bytes == 0 app download must render indeterminate shimmer bar"
    );
    let app_texts = texts_under_key(&rt, "app-update-row");
    assert!(
        app_texts.iter().any(|t| t.contains("未知大小")),
        "total_bytes == 0 app download must display '未知大小', got {app_texts:?}"
    );
    assert!(
        app_texts.iter().all(|t| !t.contains("0 B")),
        "total_bytes == 0 app download must not display '0 B': {app_texts:?}"
    );

    for (theme, dark) in [
        (ThemePreference::Dark, true),
        (ThemePreference::Light, false),
    ] {
        let pal = Palette::for_mode(dark);
        for (compat, expected_color, expected_substr, expect_unverified_pill) in [
            (
                CompatibilityStatus::Supported,
                pal.good_ink,
                "当前已是最新正式版",
                false,
            ),
            (
                CompatibilityStatus::UnverifiedHigher,
                pal.good_ink,
                "当前已是最新正式版",
                true,
            ),
            (
                CompatibilityStatus::BelowMinimum,
                pal.bad_ink,
                "低于最低支持版本",
                false,
            ),
        ] {
            let mut app = AppState::demo_fixture(theme, false);
            app.page = Page::Settings;
            app.core_compatibility = compat;
            app.core_update = Some(CoreUpdateInfo {
                latest_version: "0.30.0".into(),
                channel: UpdateChannel::Stable,
                compatibility: compat,
                is_newer: false,
            });
            let mut crt = Runtime::new(
                UiState::new(app, None),
                shell::view,
                (960.0, 640.0),
                Env::new(dark, 2.0),
            );
            crt.frame(0.0);
            crt.wheel(500.0, 320.0, -720.0);
            crt.frame(0.05);
            let subtitle_el = crt
                .elements()
                .into_iter()
                .find(|el| {
                    el.text
                        .as_deref()
                        .is_some_and(|t| t.contains(expected_substr))
                })
                .unwrap_or_else(|| {
                    panic!(
                        "{theme:?} {compat:?}: missing core subtitle containing '{expected_substr}'"
                    )
                });
            assert_eq!(
                subtitle_el.text_color,
                Some(expected_color),
                "{theme:?} {compat:?}: core subtitle must use semantic color"
            );
            let unverified_pill = crt
                .elements()
                .into_iter()
                .find(|el| el.text.as_deref() == Some("未验证版本"));
            if expect_unverified_pill {
                let pill_el = unverified_pill.unwrap_or_else(|| {
                    panic!("{theme:?} {compat:?}: expected amber 未验证版本 title pill")
                });
                assert_eq!(pill_el.text_color, Some(pal.warn_ink));
            } else {
                assert!(
                    unverified_pill.is_none(),
                    "{theme:?} {compat:?}: unexpected 未验证版本 pill"
                );
            }
        }
    }
}

#[test]
fn menu_bar_rates_toggle_both_ways_at_960x640() {
    let (mut rt, rx, _) = make_sized_event_runtime(Page::Settings, (960.0, 640.0));
    rt.wheel(640.0, 400.0, -2400.0);
    rt.frame(0.1);
    let ([x, y, w, h], _) = rt.presented("set-menu-bar-rates").unwrap();
    assert!(x >= SIDEBAR_WIDTH && x + w <= 960.0);
    assert!(y >= TOOLBAR_HEIGHT && y + h <= 640.0);

    for (time, expected) in [(0.2, false), (0.3, true)] {
        click_key(&mut rt, "set-menu-bar-rates", time);
        assert_eq!(
            rx.try_recv().unwrap(),
            UiCommand::SetShowMenuBarRates(expected)
        );
        assert_eq!(rt.state.app.settings.show_menu_bar_rates, expected);
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn general_settings_keep_inverse_exit_check_and_explicit_privacy_actions() {
    let (mut rt, rx) = make_runtime(Page::Settings);
    rt.wheel(640.0, 400.0, -2400.0);
    rt.frame(0.1);
    let manual = rt.state.app.settings.manual_exit_check;
    let login = rt.state.app.settings.launch_at_login;
    for (time, expected) in [(0.2, !manual), (0.3, manual)] {
        click_key(&mut rt, "set-auto-exit", time);
        assert_eq!(
            rx.try_recv().unwrap(),
            UiCommand::SetManualExitCheck(expected)
        );
        assert_eq!(rt.state.app.settings.manual_exit_check, expected);
    }
    click_key(&mut rt, "set-login-item", 0.4);
    assert_eq!(rx.try_recv().unwrap(), UiCommand::SetLaunchAtLogin(!login));
    assert_eq!(rt.state.app.settings.launch_at_login, !login);
    click_key(&mut rt, "set-privacy", 0.5);
    assert_eq!(rx.try_recv().unwrap(), UiCommand::SetPrivacyMode(true));
    rt.frame(1.0);
    assert!(rt.find("window-stage").is_none());
    assert!(rt.find("privacy-end").is_some());
    assert!(rx.try_recv().is_err());
}

#[test]
fn restoring_proxy_blocks_core_actions_without_masking_the_current_upgrade_stage() {
    let (mut rt, rx) = make_runtime(Page::Settings);
    rt.wheel(640.0, 400.0, -910.0);
    rt.update(|s, _| {
        s.app.update_restore = meowoo_model::UpdateRestore::Restoring;
        s.app.core_update_checking = true;
        s.app.core_compatibility = meowoo_model::CompatibilityStatus::UnverifiedHigher;
        s.app.core_upgrade_progress = Some((1234, 5678));
        s.app.core_status = CoreStatus::RollingBack {
            to_version: "v0.30.1".into(),
            reason: "校验失败".into(),
        };
    });
    rt.frame(0.1);
    let texts = texts_under_key(&rt, "core-update-row");
    assert!(
        texts
            .iter()
            .any(|text| text.contains("正在回滚至 v0.30.1：校验失败"))
    );
    assert!(!texts.iter().any(|text| text.contains("未验证版本")));
    assert_eq!(texts_under_key(&rt, "core-upgrade-busy"), ["等待应用就绪"]);
    assert!(rt.find("core-upgrade-shimmer").is_some());
    assert!(rt.find("core-check-update").is_none());
    assert!(rt.find("core-check-busy").is_none());
    rt.update(|s, _| s.app.core_status = CoreStatus::Stopped);
    rt.frame(0.2);
    let texts = texts_under_key(&rt, "core-update-row");
    assert!(texts.iter().any(|text| text == "未验证版本"));
    assert!(texts.iter().any(|text| text.contains("正在检查 meow-rs")));
    assert_eq!(texts_under_key(&rt, "core-upgrade-busy"), ["等待应用就绪"]);
    rt.update(|s, _| s.app.core_update_checking = false);
    rt.frame(0.3);
    assert!(rt.find("core-upgrade-progress").is_none());
    assert!(rt.find("core-check-update").is_none());
    assert!(rx.try_recv().is_err());
}
