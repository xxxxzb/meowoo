use super::*;

#[test]
fn sidebar_tracks_the_listening_port_and_links_conflicts_to_settings() {
    use meowoo_model::UpdateRestore;
    let (mut rt, commands, events) = make_sized_event_runtime(Page::Rules, (960.0, 640.0));
    rt.update(|s, _| s.app.apply_event(BackendEvent::ActivePort(Port::DEV_MIXED)));
    rt.frame(0.1);
    assert_eq!(texts_under_key(&rt, "sb-port"), ["监听端口 17890"]);
    events
        .send(BackendEvent::UpdateRestore(UpdateRestore::WaitingForPort))
        .unwrap();
    rt.update(|s, _| assert!(s.drain_backend_events()));
    let toast = rt.state.app.toast.as_ref().unwrap();
    assert_eq!(toast.level, ToastLevel::Warning);
    assert!(toast.title.contains("17890"));
    rt.frame(0.2);
    assert!(rt.find("sb-port").is_none());
    assert!(
        texts_under_key(&rt, "tb-update-restore")
            .iter()
            .any(|t| t.contains("端口 17890 已被占用"))
    );
    click_key(&mut rt, "tb-port-settings", 0.3);
    rt.frame(1.0);
    assert_eq!(rt.state.app.page, Page::Settings);
    let (_, y) = rt.find("set-port-in").unwrap();
    assert!((TOOLBAR_HEIGHT..640.0).contains(&y), "port field at {y}");
    click_key(&mut rt, "set-port-in", 1.01);
    replace_focused_input_via_keyboard(&mut rt, "18080", 1.02);
    rt.key(KeyEvent {
        key: Key::Enter,
        mods: Mods::default(),
    });
    rt.frame(1.06);
    assert!(
        commands
            .try_iter()
            .any(|cmd| matches!(cmd, UiCommand::SetMixedPort(p) if p.get() == 18080))
    );
    events
        .send(BackendEvent::ActivePort(Port::DEV_MIXED))
        .unwrap();
    rt.update(|s, _| assert!(s.drain_backend_events()));
    rt.frame(1.08);
    assert_eq!(rt.state.port_edit.text, "17890");
    events
        .send(BackendEvent::ActivePort(Port::DEFAULT_MIXED))
        .unwrap();
    events
        .send(BackendEvent::UpdateRestore(UpdateRestore::Idle))
        .unwrap();
    rt.update(|s, _| assert!(s.drain_backend_events()));
    assert!(rt.state.app.toast.is_none());
    rt.frame(1.1);
    assert_eq!(texts_under_key(&rt, "sb-port"), ["监听端口 7890"]);
    assert!(rt.find("tb-update-restore").is_none());
    rt.update(|s, _| {
        s.app
            .apply_event(BackendEvent::CoreStatus(CoreStatus::Stopped))
    });
    rt.frame(1.2);
    assert!(rt.find("sb-port").is_none());
}

#[test]
fn main_toolbar_omits_in_window_menubar_preview_toggle() {
    let (rt, _cmd_rx) = make_runtime(Page::Overview);

    assert!(rt.find("page-Overview").is_some());
    assert!(
        rt.find("tb-menubar-toggle").is_none(),
        "toolbar must not render legacy tb-menubar-toggle"
    );
    assert!(
        rt.find("menubar-flyout").is_none(),
        "main window must not render an in-window menubar flyout"
    );
}

#[test]
fn menubar_preview_dispatches_toggles_mode_node_navigation_and_quit() {
    let app = AppState::demo_fixture(ThemePreference::Dark, false);
    let (mut rt, cmd_rx) = make_menubar_preview_runtime(app, (340.0, 800.0), true);
    let (_, active_quit_y) = rt
        .find("mb-quit")
        .expect("mb-quit present in active menubar preview");

    assert!(rt.find("menubar-flyout").is_some());
    assert!(rt.find("mb-sysproxy-sw").is_some());
    assert!(rt.find("mb-tun-sw").is_some());

    click_key(&mut rt, "mb-sysproxy", 0.05);
    click_key(&mut rt, "mb-tun", 0.10);
    click_key(&mut rt, "mb-mode-global", 0.15);
    assert_eq!(rt.state.app.mode, OutboundMode::Global);

    click_key(&mut rt, "mb-node-东京 02", 0.20);
    click_key(&mut rt, "mb-all-nodes", 0.25);
    assert_eq!(rt.state.app.page, Page::Proxies);
    click_key(&mut rt, "mb-open-settings", 0.30);
    assert_eq!(rt.state.app.page, Page::Settings);
    click_key(&mut rt, "mb-sub-item", 0.35);
    assert_eq!(rt.state.app.page, Page::Settings);
    click_key(&mut rt, "mb-open-win", 0.40);
    assert_eq!(rt.state.app.page, Page::Overview);
    click_key(&mut rt, "mb-open-main", 0.45);
    assert_eq!(rt.state.app.page, Page::Overview);
    click_key(&mut rt, "mb-quit", 0.50);

    let recorded: Vec<UiCommand> = std::iter::from_fn(|| cmd_rx.try_recv().ok()).collect();
    assert_eq!(
        recorded,
        vec![
            UiCommand::ToggleSystemProxy,
            UiCommand::ToggleTun,
            UiCommand::SetMode(OutboundMode::Global),
            UiCommand::SelectProxy {
                subscription_id: Some("nebula".into()),
                group: "节点选择".into(),
                node: "东京 02".into(),
            },
            UiCommand::Quit,
        ]
    );

    rt.update(|s, _| {
        s.app.mode = OutboundMode::Rule;
        s.app.system_proxy = SystemProxyState::Off;
    });
    rt.frame(0.75);
    let (_, off_quit_y) = rt
        .find("mb-quit")
        .expect("mb-quit present in off menubar preview");
    assert!(
        active_quit_y > off_quit_y,
        "active preview bottom ({active_quit_y}pt) should be lower than compact off preview ({off_quit_y}pt)"
    );
    assert!(rt.find("menubar-flyout").is_some());
    assert!(rt.find("mb-sysproxy").is_some());
    assert!(rt.find("mb-tun").is_some());
}

#[test]
fn menubar_preview_long_primary_group_keeps_all_nodes_inside_340pt_card() {
    const LONG_GROUP: &str = "🚀 全球高速低延迟专线节点自动负载均衡选择组";

    let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
    let mut primary = app
        .proxies
        .proxies
        .remove("节点选择")
        .expect("demo fixture contains 节点选择");
    primary.name = LONG_GROUP.into();
    app.proxies
        .proxies
        .retain(|k, p| k == "GLOBAL" || !p.is_group());
    app.proxies.proxies.insert(LONG_GROUP.into(), primary);
    app.rules.rules.last_mut().unwrap().proxy = LONG_GROUP.into();
    assert_eq!(app.primary_group_name().as_deref(), Some(LONG_GROUP));

    let (mut rt, _cmd_rx) = make_menubar_preview_runtime(app, (340.0, 720.0), true);

    let ([x, _y, w, _h], _opacity) = rt.presented("mb-all-nodes").expect("mb-all-nodes rendered");
    let right_edge = x + w;
    assert!(
        right_edge <= 326.5,
        "mb-all-nodes overflows 340pt menubar inner margin: x={x}, w={w}, right_edge={right_edge}"
    );

    click_key(&mut rt, "mb-all-nodes", 0.05);
    assert_eq!(rt.state.app.page, Page::Proxies);
}

#[test]
fn menubar_preview_displays_other_app_conflict_and_handles_takeover_confirm_and_cancel() {
    let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
    app.active_port = Some(Port::try_new(17890).expect("valid port"));
    app.system_proxy = SystemProxyState::OtherApp {
        endpoint: "127.0.0.1:7890".into(),
    };
    app.sysproxy_takeover = Some(SystemProxyTakeoverPrompt {
        endpoint: "127.0.0.1:7890".into(),
        our_port: 17890,
        kind: SystemProxyConflictKind::ActiveLocalProxy,
    });

    let (mut rt, cmd_rx) = make_menubar_preview_runtime(app, (340.0, 900.0), true);

    assert!(rt.find("mb-sysproxy-other-notice").is_some());
    assert!(rt.find("mb-sysproxy-takeover").is_some());
    let ([cx, _cy, cw, _ch], _) = rt
        .presented("mb-sysproxy-takeover-confirm")
        .expect("confirm button rendered");
    assert!(
        cx + cw <= 326.5,
        "mb-sysproxy-takeover-confirm overflows 340pt menubar preview: x={cx}, w={cw}"
    );

    click_key(&mut rt, "mb-sysproxy-takeover-cancel", 0.05);
    assert!(rt.find("mb-sysproxy-takeover").is_none());
    assert!(rt.state.app.sysproxy_takeover.is_none());
    assert!(cmd_rx.try_recv().is_err());

    rt.update(|s, _| {
        s.app.sysproxy_takeover = Some(SystemProxyTakeoverPrompt {
            endpoint: "127.0.0.1:7890".into(),
            our_port: 17890,
            kind: SystemProxyConflictKind::ActiveLocalProxy,
        });
    });
    rt.frame(0.10);
    click_key(&mut rt, "mb-sysproxy-takeover-confirm", 0.15);
    assert!(rt.find("mb-sysproxy-takeover").is_none());
    assert_eq!(
        cmd_rx.try_recv().ok(),
        Some(UiCommand::ForceTakeoverSystemProxy)
    );
}

#[test]
fn menubar_preview_app_update_row_fits_340pt_and_dispatches_ready_and_manual() {
    let release_url = "https://github.com/xxxxzb/meowoo/releases/tag/v0.3.0";

    let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
    app.app_update = AppUpdateStatus::Idle;
    let (mut rt, cmd_rx) = make_menubar_preview_runtime(app, (340.0, 820.0), true);
    assert!(
        rt.find("mb-app-update").is_none(),
        "mb-app-update must be hidden when Idle"
    );

    rt.update(|s, _| {
        s.app.app_update = AppUpdateStatus::ReadyToRestart {
            version: "0.3.0".into(),
            release_url: release_url.into(),
            notes: None,
        };
    });
    rt.frame(0.05);
    rt.frame(0.60);
    let ([x, _y, w, _h], _) = rt
        .presented("mb-app-update")
        .expect("mb-app-update presented in ready state");
    assert!(
        x + w <= 326.5,
        "mb-app-update overflows 340pt menubar preview inner margin: x={x}, w={w}"
    );
    click_key(&mut rt, "mb-app-update", 0.65);

    rt.update(|s, _| {
        s.app.app_update = AppUpdateStatus::ManualDownloadRequired {
            version: "0.3.0".into(),
            release_url: release_url.into(),
            reason: ManualUpdateReason::ReadOnlyDirectory,
            notes: None,
        };
    });
    rt.frame(0.70);
    rt.frame(1.25);
    let ([x, _y, w, _h], _) = rt
        .presented("mb-app-update")
        .expect("mb-app-update presented in manual state");
    assert!(
        x + w <= 326.5,
        "mb-app-update overflows 340pt menubar preview in manual state: x={x}, w={w}"
    );
    click_key(&mut rt, "mb-app-update", 1.30);

    let recorded: Vec<UiCommand> = std::iter::from_fn(|| cmd_rx.try_recv().ok()).collect();
    assert_eq!(
        recorded,
        vec![
            UiCommand::RestartToApplyAppUpdate,
            UiCommand::OpenAppReleasePage(release_url.into()),
        ]
    );
}

#[test]
fn menubar_scene_preview_renders_opaque_dual_theme_cards_without_native_glass_shell() {
    for (theme, dark) in [
        (ThemePreference::Dark, true),
        (ThemePreference::Light, false),
    ] {
        let mut state = UiState::new(AppState::demo_fixture(theme, false), None);
        state.menubar_only = true;
        let mut preview_rt = Runtime::new(state, shell::view, (480.0, 820.0), Env::new(dark, 2.0));
        preview_rt.frame(0.0);
        assert!(
            preview_rt.find("menubar-glass-shell").is_none(),
            "ScenePreview must keep opaque fallback without native glass shell"
        );
        assert!(preview_rt.find("menubar-flyout").is_some());
        assert!(!preview_rt.animating);
    }
}

#[test]
fn menubar_preview_renders_all_tun_states_and_syncs_toggle() {
    let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
    app.system_proxy = SystemProxyState::Off;
    app.tun_status = TunStatus::Off;
    app.helper_service = HelperServiceState::NotInstalled;

    let (mut rt, cmd_rx) = make_menubar_preview_runtime(app, (340.0, 900.0), true);

    assert!(rt.find("mb-tun-notice").is_none());
    click_key(&mut rt, "mb-tun", 0.05);

    rt.update(|s, _| {
        s.app.tun_status = TunStatus::InstallingHelper;
        s.app.helper_service = HelperServiceState::Installing;
    });
    rt.frame(0.10);
    let ([nx, _, nw, _], _) = rt
        .presented("mb-tun-notice")
        .expect("mb-tun-notice rendered during install");
    assert!(
        nx + nw <= 326.5,
        "mb-tun-notice overflows 340pt menubar preview: x={nx}, w={nw}"
    );
    click_key(&mut rt, "mb-tun", 0.15);

    rt.update(|s, _| {
        s.app.tun_status = TunStatus::Running;
        s.app.helper_service = HelperServiceState::Installed;
    });
    rt.frame(0.20);
    assert!(
        rt.find("mb-tun-notice").is_none(),
        "active TUN should display speed/sparkline hero instead of notice"
    );
    click_key(&mut rt, "mb-tun", 0.25);

    rt.update(|s, _| {
        s.app.tun_status = TunStatus::BlockedByOther {
            reason: "检测到其他 VPN 冲突".into(),
        };
    });
    rt.frame(0.30);
    let ([nx, _, nw, _], _) = rt
        .presented("mb-tun-notice")
        .expect("mb-tun-notice rendered when blocked");
    assert!(
        nx + nw <= 326.5,
        "blocked notice overflows 340pt menubar preview"
    );

    rt.update(|s, _| {
        s.app.tun_status = TunStatus::HelperVersionMismatch {
            installed: 1,
            expected: 2,
        };
        s.app.helper_service = HelperServiceState::VersionMismatch {
            installed: 1,
            expected: 2,
        };
    });
    rt.frame(0.35);
    let ([nx, _, nw, _], _) = rt
        .presented("mb-tun-notice")
        .expect("mb-tun-notice rendered on mismatch");
    assert!(
        nx + nw <= 326.5,
        "mismatch notice overflows 340pt menubar preview"
    );
    click_key(&mut rt, "mb-tun", 0.40);

    rt.update(|s, _| {
        s.app.tun_status = TunStatus::Off;
        s.app.helper_service = HelperServiceState::Uninstalling;
    });
    rt.frame(0.45);
    assert!(rt.find("mb-tun-notice").is_some());
    click_key(&mut rt, "mb-tun", 0.50);

    let recorded: Vec<UiCommand> = std::iter::from_fn(|| cmd_rx.try_recv().ok()).collect();
    assert_eq!(
        recorded,
        vec![
            UiCommand::ToggleTun,
            UiCommand::ToggleTun,
            UiCommand::ToggleTun,
        ]
    );
}

#[test]
fn each_outbound_control_dispatches_the_same_mode_in_both_windows() {
    let (mut main, main_rx) = make_runtime(Page::Overview);
    let app = AppState::demo_fixture(ThemePreference::Dark, false);
    let (mut menu, menu_rx) = make_menubar_preview_runtime(app, (340.0, 800.0), true);
    for (idx, (slug, mode)) in [
        ("global", OutboundMode::Global),
        ("direct", OutboundMode::Direct),
        ("rule", OutboundMode::Rule),
    ]
    .into_iter()
    .enumerate()
    {
        let t = (idx + 1) as f64 * 0.1;
        click_key(&mut main, &format!("tb-{slug}"), t);
        click_key(&mut menu, &format!("mb-mode-{slug}"), t);
        assert_eq!(main.state.app.mode, mode);
        assert_eq!(menu.state.app.mode, mode);
        for rx in [&main_rx, &menu_rx] {
            let sent: Vec<_> = rx
                .try_iter()
                .filter_map(|cmd| {
                    if let UiCommand::SetMode(value) = cmd {
                        Some(value)
                    } else {
                        None
                    }
                })
                .collect();
            assert_eq!(sent, [mode]);
        }
    }
}

#[test]
fn open_preview_keeps_restore_conflict_and_tun_priorities_when_state_changes() {
    use meowoo_model::UpdateRestore;

    for (theme, dark) in [
        (ThemePreference::Dark, true),
        (ThemePreference::Light, false),
    ] {
        let mut app = AppState::demo_fixture(theme, false);
        app.active_port = Some(Port::try_new(17890).unwrap());
        app.system_proxy = SystemProxyState::OtherApp {
            endpoint: PAC_AUTO_CONFIG_ENDPOINT.into(),
        };
        app.tun_status = TunStatus::InstallingHelper;
        app.helper_service = HelperServiceState::Installing;
        app.update_restore = UpdateRestore::WaitingForPort;
        let (mut rt, commands) = make_menubar_preview_runtime(app, (340.0, 920.0), dark);
        let header = |rt: &Runtime<UiState>| texts_under_key(rt, "mb-status")[0].clone();
        assert!(rt.find("mb-port").is_none());
        assert_eq!(header(&rt), "端口 17890 已被占用 · 释放后自动重试");
        assert!(texts_under_key(&rt, "mb-sysproxy-other-notice")[0].contains("自动代理配置 (PAC)"));
        assert!(rt.find("mb-tun-notice").is_none());

        rt.update(|s, _| s.app.update_restore = UpdateRestore::Idle);
        rt.frame(0.1);
        assert_eq!(header(&rt), "系统代理由其他应用控制");
        assert_eq!(texts_under_key(&rt, "mb-port"), ["监听端口 17890"]);
        rt.update(|s, _| s.app.system_proxy = SystemProxyState::Off);
        rt.frame(0.2);
        assert_eq!(header(&rt), "正在安装 TUN 特权助手…");
        assert!(rt.find("mb-tun-notice").is_some());
        assert!(rt.find("mb-sysproxy-other-notice").is_none());
        click_key(&mut rt, "mb-tun-sw", 0.3);
        assert!(commands.try_recv().is_err());

        rt.update(|s, _| {
            s.app.helper_service = HelperServiceState::Installed;
            s.app.tun_status = TunStatus::Running;
        });
        rt.frame(0.4);
        assert!(header(&rt).starts_with("正在接管流量 · "));
        assert!(switch_checked(&rt, "mb-tun-sw"));
        assert!(rt.find("mb-tun-notice").is_none());
        click_key(&mut rt, "mb-tun-sw", 0.5);
        assert_eq!(
            commands.try_iter().collect::<Vec<_>>(),
            [UiCommand::ToggleTun]
        );
    }
}
