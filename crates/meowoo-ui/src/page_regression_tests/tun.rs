use super::*;

#[test]
fn settings_tun_and_helper_render_all_states_dispatch_commands_and_fit_dark_light_sizes() {
    for (theme, size, label) in [
        (ThemePreference::Dark, (1280.0, 820.0), "dark-1280x820"),
        (ThemePreference::Light, (960.0, 640.0), "light-960x640"),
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
            size,
            Env::new(true, 2.0),
        );
        rt.frame(0.0);

        rt.wheel(size.0 * 0.6, size.1 * 0.5, -240.0);
        rt.frame(0.05);

        let ([trx, _, trw, _], _) = rt
            .presented("set-tun-row")
            .unwrap_or_else(|| panic!("{label}: set-tun-row missing"));
        let ([tx, _, tw, _], _) = rt
            .presented("set-tun")
            .unwrap_or_else(|| panic!("{label}: set-tun missing"));
        assert!(tx + tw <= trx + trw + 0.5, "{label}: set-tun overflows row");

        let ([hrx, _, hrw, _], _) = rt
            .presented("set-helper-row")
            .unwrap_or_else(|| panic!("{label}: set-helper-row missing"));
        let ([ix, _, iw, _], _) = rt
            .presented("set-helper-install")
            .unwrap_or_else(|| panic!("{label}: set-helper-install missing"));
        assert!(
            ix + iw <= hrx + hrw + 0.5,
            "{label}: set-helper-install overflows row"
        );

        click_key(&mut rt, "set-tun", 0.10);
        assert_eq!(
            cmd_rx.try_recv().expect("ToggleTun dispatched"),
            UiCommand::ToggleTun
        );
        click_key(&mut rt, "set-helper-install", 0.15);
        assert_eq!(
            cmd_rx.try_recv().expect("InstallHelper dispatched"),
            UiCommand::InstallHelper
        );

        ev_tx
            .send(BackendEvent::Tun(TunStatus::InstallingHelper))
            .expect("send installing tun");
        ev_tx
            .send(BackendEvent::HelperService(HelperServiceState::Installing))
            .expect("send installing helper");
        rt.update(|s, _| {
            s.drain_backend_events();
        });
        rt.frame(0.20);
        assert!(rt.find("set-tun-status-badge").is_some());
        assert!(rt.find("set-helper-busy").is_some());
        click_key(&mut rt, "set-tun", 0.25);
        assert!(
            cmd_rx.try_recv().is_err(),
            "{label}: busy InstallingHelper state must ignore duplicate ToggleTun click"
        );

        ev_tx
            .send(BackendEvent::CoreStatus(CoreStatus::Running {
                version: "0.30.0".into(),
                pid: Some(4242),
                started_at_unix: 100,
                under_helper: true,
            }))
            .expect("send under-helper core");
        ev_tx
            .send(BackendEvent::HelperService(HelperServiceState::Installed))
            .expect("send installed helper");
        ev_tx
            .send(BackendEvent::Tun(TunStatus::Running))
            .expect("send running tun");
        rt.update(|s, _| {
            s.drain_backend_events();
        });
        rt.frame(0.30);
        assert!(rt.find("set-tun-status-badge").is_some());
        let ([hrx, _, hrw, _], _) = rt
            .presented("set-helper-row")
            .expect("set-helper-row installed");
        let ([ux, _, uw, _], _) = rt
            .presented("set-helper-uninstall")
            .expect("set-helper-uninstall presented");
        assert!(
            ux + uw <= hrx + hrw + 0.5,
            "{label}: set-helper-uninstall overflows row"
        );
        click_key(&mut rt, "set-tun", 0.35);
        assert_eq!(
            cmd_rx.try_recv().expect("ToggleTun off dispatched"),
            UiCommand::ToggleTun
        );
        click_key(&mut rt, "set-helper-uninstall", 0.40);
        assert_eq!(
            cmd_rx.try_recv().expect("UninstallHelper dispatched"),
            UiCommand::UninstallHelper
        );

        ev_tx
            .send(BackendEvent::Tun(TunStatus::BlockedByOther {
                reason: "utun 已被其他代理占用".into(),
            }))
            .expect("send blocked tun");
        rt.update(|s, _| {
            s.drain_backend_events();
        });
        rt.frame(0.45);
        assert!(rt.find("set-tun-status-badge").is_some());
        let ([trx, _, trw, _], _) = rt.presented("set-tun-row").expect("set-tun-row blocked");
        let ([dx, _, dw, _], _) = rt
            .presented("set-tun-status-detail")
            .expect("set-tun-status-detail blocked");
        assert!(
            dx + dw <= trx + trw + 0.5,
            "{label}: blocked detail overflows set-tun-row"
        );

        ev_tx
            .send(BackendEvent::HelperService(
                HelperServiceState::VersionMismatch {
                    installed: 1,
                    expected: 2,
                },
            ))
            .expect("send mismatch helper");
        ev_tx
            .send(BackendEvent::Tun(TunStatus::HelperVersionMismatch {
                installed: 1,
                expected: 2,
            }))
            .expect("send mismatch tun");
        rt.update(|s, _| {
            s.drain_backend_events();
        });
        rt.frame(0.50);
        let ([hrx, _, hrw, _], _) = rt
            .presented("set-helper-row")
            .expect("set-helper-row mismatch");
        let ([rx, _, rw, _], _) = rt
            .presented("set-helper-repair")
            .expect("set-helper-repair presented");
        let ([ux, _, uw, _], _) = rt
            .presented("set-helper-uninstall")
            .expect("set-helper-uninstall mismatch presented");
        assert!(
            rx + rw <= hrx + hrw + 0.5 && ux + uw <= hrx + hrw + 0.5,
            "{label}: mismatch helper buttons overflow row"
        );
        click_key(&mut rt, "set-helper-repair", 0.55);
        assert_eq!(
            cmd_rx.try_recv().expect("InstallHelper repair dispatched"),
            UiCommand::InstallHelper
        );
        click_key(&mut rt, "set-helper-uninstall", 0.60);
        assert_eq!(
            cmd_rx
                .try_recv()
                .expect("UninstallHelper mismatch dispatched"),
            UiCommand::UninstallHelper
        );

        ev_tx
            .send(BackendEvent::Tun(TunStatus::Off))
            .expect("send tun off");
        ev_tx
            .send(BackendEvent::HelperService(
                HelperServiceState::Uninstalling,
            ))
            .expect("send uninstalling helper");
        rt.update(|s, _| {
            s.drain_backend_events();
        });
        rt.frame(0.65);
        assert!(rt.find("set-tun-status-badge").is_some());
        assert!(rt.find("set-helper-busy").is_some());
        click_key(&mut rt, "set-tun", 0.70);
        assert!(
            cmd_rx.try_recv().is_err(),
            "{label}: Uninstalling state must ignore ToggleTun click"
        );
    }
}

#[test]
fn toolbar_tun_switch_renders_all_states_guards_busy_dispatches_and_syncs_with_settings_and_menubar()
 {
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
    app.system_proxy = SystemProxyState::Off;
    app.tun_status = TunStatus::Off;
    app.helper_service = HelperServiceState::NotInstalled;

    let mut main_rt = Runtime::new(
        UiState::new(app.clone(), Some(bridge)),
        shell::view,
        (1280.0, 820.0),
        Env::new(true, 2.0),
    );
    main_rt.frame(0.0);
    // Scroll Settings so `set-tun` is mounted & visible alongside toolbar `tb-tun`.
    main_rt.wheel(760.0, 410.0, -240.0);
    main_rt.frame(0.05);

    let mut mb_state = UiState::new(app.popover_snapshot(), None);
    mb_state.menubar_only = true;
    let mut popover_rt = Runtime::new(mb_state, shell::view, (340.0, 900.0), Env::new(true, 2.0));
    popover_rt.frame(0.0);

    let sync_and_render =
        |main_rt: &mut Runtime<UiState>, popover_rt: &mut Runtime<UiState>, t: f64| {
            main_rt.update(|s, _| {
                s.drain_backend_events();
            });
            main_rt.frame(t);
            let snap = main_rt.state.app.popover_snapshot();
            popover_rt.update(|p, _| {
                p.app = snap;
            });
            popover_rt.frame(t);
        };

    let has_tun_label = main_rt.elements().iter().any(|el| {
        !el.exiting && el.path.contains("/tb-tun-cluster/") && el.text.as_deref() == Some("TUN")
    });
    assert!(has_tun_label, "toolbar TUN cluster must render label 'TUN'");

    assert!(!switch_checked(&main_rt, "tb-tun"));
    assert!(!switch_checked(&main_rt, "set-tun"));
    assert!(!switch_checked(&popover_rt, "mb-tun-sw"));
    assert!(main_rt.find("tb-tun-warn-dot").is_none());
    assert!(main_rt.find("tb-tun-busy-dot").is_none());

    click_key(&mut main_rt, "tb-tun", 0.10);
    assert_eq!(
        cmd_rx.try_recv().expect("toolbar ToggleTun in Off state"),
        UiCommand::ToggleTun
    );

    ev_tx
        .send(BackendEvent::Tun(TunStatus::InstallingHelper))
        .expect("send InstallingHelper");
    ev_tx
        .send(BackendEvent::HelperService(HelperServiceState::Installing))
        .expect("send Installing");
    sync_and_render(&mut main_rt, &mut popover_rt, 0.15);

    assert!(!switch_checked(&main_rt, "tb-tun"));
    assert!(!switch_checked(&main_rt, "set-tun"));
    assert!(!switch_checked(&popover_rt, "mb-tun-sw"));
    let ([_, _, bw, bh], _) = main_rt
        .presented("tb-tun-busy-dot")
        .expect("tb-tun-busy-dot rendered during InstallingHelper");
    assert!((bw - 6.0).abs() < 0.5 && (bh - 6.0).abs() < 0.5);
    assert!(main_rt.find("tb-tun-warn-dot").is_none());

    click_key(&mut main_rt, "tb-tun", 0.20);
    assert!(
        cmd_rx.try_recv().is_err(),
        "InstallingHelper must suppress duplicate ToggleTun clicks"
    );

    ev_tx
        .send(BackendEvent::CoreStatus(CoreStatus::Running {
            version: "0.30.0".into(),
            pid: Some(4242),
            started_at_unix: 100,
            under_helper: true,
        }))
        .expect("send under-helper core");
    ev_tx
        .send(BackendEvent::HelperService(HelperServiceState::Installed))
        .expect("send Installed");
    ev_tx
        .send(BackendEvent::Tun(TunStatus::Running))
        .expect("send Running");
    sync_and_render(&mut main_rt, &mut popover_rt, 0.25);

    assert!(switch_checked(&main_rt, "tb-tun"));
    assert!(switch_checked(&main_rt, "set-tun"));
    assert!(switch_checked(&popover_rt, "mb-tun-sw"));
    assert!(main_rt.find("tb-tun-warn-dot").is_none());
    assert!(main_rt.find("tb-tun-busy-dot").is_none());

    click_key(&mut main_rt, "tb-tun", 0.30);
    assert_eq!(
        cmd_rx
            .try_recv()
            .expect("toolbar ToggleTun in Running state"),
        UiCommand::ToggleTun
    );

    ev_tx
        .send(BackendEvent::HelperService(
            HelperServiceState::Uninstalling,
        ))
        .expect("send Uninstalling while Running");
    sync_and_render(&mut main_rt, &mut popover_rt, 0.35);

    assert!(switch_checked(&main_rt, "tb-tun"));
    assert!(main_rt.find("tb-tun-busy-dot").is_some());
    assert!(main_rt.find("tb-tun-warn-dot").is_none());

    click_key(&mut main_rt, "tb-tun", 0.40);
    assert!(
        cmd_rx.try_recv().is_err(),
        "helper_service.is_busy() must suppress ToggleTun even while TunStatus::Running"
    );

    ev_tx
        .send(BackendEvent::HelperService(HelperServiceState::Installed))
        .expect("send Installed");
    ev_tx
        .send(BackendEvent::Tun(TunStatus::BlockedByOther {
            reason: "检测到其他 VPN / TUN 虚拟网卡冲突（utun4 已被占用）".into(),
        }))
        .expect("send BlockedByOther");
    sync_and_render(&mut main_rt, &mut popover_rt, 0.45);

    assert!(!switch_checked(&main_rt, "tb-tun"));
    assert!(!switch_checked(&main_rt, "set-tun"));
    assert!(!switch_checked(&popover_rt, "mb-tun-sw"));
    let ([_, _, ww, wh], _) = main_rt
        .presented("tb-tun-warn-dot")
        .expect("tb-tun-warn-dot rendered on BlockedByOther");
    assert!((ww - 6.0).abs() < 0.5 && (wh - 6.0).abs() < 0.5);
    assert!(main_rt.find("tb-tun-busy-dot").is_none());

    click_key(&mut main_rt, "tb-tun", 0.50);
    assert_eq!(
        cmd_rx
            .try_recv()
            .expect("toolbar ToggleTun retry in BlockedByOther state"),
        UiCommand::ToggleTun
    );

    ev_tx
        .send(BackendEvent::HelperService(
            HelperServiceState::VersionMismatch {
                installed: 1,
                expected: 2,
            },
        ))
        .expect("send VersionMismatch helper");
    ev_tx
        .send(BackendEvent::Tun(TunStatus::HelperVersionMismatch {
            installed: 1,
            expected: 2,
        }))
        .expect("send HelperVersionMismatch tun");
    sync_and_render(&mut main_rt, &mut popover_rt, 0.55);

    assert!(!switch_checked(&main_rt, "tb-tun"));
    assert!(!switch_checked(&main_rt, "set-tun"));
    assert!(!switch_checked(&popover_rt, "mb-tun-sw"));
    let ([_, _, ww, wh], _) = main_rt
        .presented("tb-tun-warn-dot")
        .expect("tb-tun-warn-dot rendered on HelperVersionMismatch");
    assert!((ww - 6.0).abs() < 0.5 && (wh - 6.0).abs() < 0.5);
    assert!(main_rt.find("tb-tun-busy-dot").is_none());

    click_key(&mut main_rt, "tb-tun", 0.60);
    assert_eq!(
        cmd_rx
            .try_recv()
            .expect("toolbar ToggleTun repair in HelperVersionMismatch state"),
        UiCommand::ToggleTun
    );

    // HelperVersionMismatch + Installing (Warn + Busy concurrency): busy dot takes precedence
    // over warn dot and suppresses duplicate ToggleTun clicks.
    ev_tx
        .send(BackendEvent::HelperService(HelperServiceState::Installing))
        .expect("send Installing while HelperVersionMismatch");
    sync_and_render(&mut main_rt, &mut popover_rt, 0.62);

    assert!(!switch_checked(&main_rt, "tb-tun"));
    assert!(main_rt.find("tb-tun-busy-dot").is_some());
    assert!(main_rt.find("tb-tun-warn-dot").is_none());

    click_key(&mut main_rt, "tb-tun", 0.63);
    assert!(
        cmd_rx.try_recv().is_err(),
        "HelperVersionMismatch + Installing must prioritize busy guard and suppress ToggleTun"
    );

    ev_tx
        .send(BackendEvent::Tun(TunStatus::Off))
        .expect("send Off");
    ev_tx
        .send(BackendEvent::HelperService(
            HelperServiceState::Uninstalling,
        ))
        .expect("send Uninstalling");
    sync_and_render(&mut main_rt, &mut popover_rt, 0.65);

    assert!(!switch_checked(&main_rt, "tb-tun"));
    assert!(!switch_checked(&main_rt, "set-tun"));
    assert!(!switch_checked(&popover_rt, "mb-tun-sw"));
    assert!(main_rt.find("tb-tun-busy-dot").is_some());
    assert!(main_rt.find("tb-tun-warn-dot").is_none());

    click_key(&mut main_rt, "tb-tun", 0.70);
    assert!(
        cmd_rx.try_recv().is_err(),
        "Off + Uninstalling must suppress ToggleTun click"
    );

    ev_tx
        .send(BackendEvent::HelperService(
            HelperServiceState::NotInstalled,
        ))
        .expect("send NotInstalled");
    sync_and_render(&mut main_rt, &mut popover_rt, 0.75);

    assert!(main_rt.find("tb-tun-busy-dot").is_none());
    assert!(main_rt.find("tb-tun-warn-dot").is_none());
    click_key(&mut main_rt, "tb-tun", 0.80);
    assert_eq!(
        cmd_rx
            .try_recv()
            .expect("toolbar ToggleTun recovered after Uninstalling"),
        UiCommand::ToggleTun
    );
}

#[test]
fn toolbar_with_tun_switch_fits_without_overlap_squeeze_or_overflow_across_all_pages_sizes_and_themes()
 {
    let pages = [
        (Page::Overview, false),
        (Page::Proxies, false),
        (Page::Proxies, true), // empty proxies has long subtitle "尚未添加节点 · 流量全部直连"
        (Page::Connections, false),
        (Page::Rules, false), // longest static subtitle "自上而下匹配，命中第一条即停止"
        (Page::Dns, false),
        (Page::Logs, false),
        (Page::Settings, false),
    ];

    let tun_variants: [(&str, TunStatus, HelperServiceState, Option<&str>); 4] = [
        (
            "warn-blocked",
            TunStatus::BlockedByOther {
                reason: "utun4 已被占用".into(),
            },
            HelperServiceState::Installed,
            Some("tb-tun-warn-dot"),
        ),
        (
            "warn-mismatch",
            TunStatus::HelperVersionMismatch {
                installed: 1,
                expected: 2,
            },
            HelperServiceState::VersionMismatch {
                installed: 1,
                expected: 2,
            },
            Some("tb-tun-warn-dot"),
        ),
        (
            "busy-installing",
            TunStatus::InstallingHelper,
            HelperServiceState::Installing,
            Some("tb-tun-busy-dot"),
        ),
        (
            "running",
            TunStatus::Running,
            HelperServiceState::Installed,
            None,
        ),
    ];

    for (win_w, win_h) in [(960.0_f32, 640.0_f32), (1280.0_f32, 820.0_f32)] {
        let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
        // Keep system proxy conflict dot active simultaneously to test worst-case width.
        app.system_proxy = SystemProxyState::OtherApp {
            endpoint: "127.0.0.1:7890".into(),
        };
        let full_proxies = app.proxies.clone();

        let mut rt = Runtime::new(
            UiState::new(app, None),
            shell::view,
            (win_w, win_h),
            Env::new(true, 2.0),
        );
        let dt_60fps = 1.0_f64 / 60.0;

        for pref in [ThemePreference::Dark, ThemePreference::Light] {
            for (variant_name, tun_status, helper_service, expected_dot_key) in &tun_variants {
                for (page, empty_proxies) in pages {
                    rt.update(|s, _| {
                        s.app.settings.theme = pref;
                        s.app.page = page;
                        s.app.tun_status = tun_status.clone();
                        s.app.helper_service = *helper_service;
                        s.app.proxies = if empty_proxies {
                            ProxiesSnapshot::default()
                        } else {
                            full_proxies.clone()
                        };
                    });
                    // Step at real 60fps dt so transient spring layout mismatches are caught.
                    rt.frame(dt_60fps);

                    let ctx = format!(
                        "{win_w:.0}x{win_h:.0} {pref:?} {variant_name} {page:?} (empty_proxies={empty_proxies})"
                    );

                    let (tb_rect, _) = rt
                        .presented("toolbar")
                        .unwrap_or_else(|| panic!("{ctx}: toolbar missing"));
                    assert!(
                        (tb_rect[0] - SIDEBAR_WIDTH).abs() < 0.5
                            && tb_rect[1].abs() < 0.5
                            && (tb_rect[2] - (win_w - SIDEBAR_WIDTH)).abs() < 0.5
                            && (tb_rect[3] - TOOLBAR_HEIGHT).abs() < 0.5,
                        "{ctx}: unexpected toolbar rect {tb_rect:?}"
                    );

                    let assert_inside_toolbar = |name: &str, r: [f32; 4]| {
                        assert!(
                            r[2] > 0.0 && r[3] > 0.0,
                            "{ctx}: {name} collapsed to zero size: {r:?}"
                        );
                        assert!(
                            r[0] >= tb_rect[0] - 0.5
                                && r[0] + r[2] <= tb_rect[0] + tb_rect[2] + 0.5
                                && r[0] + r[2] <= win_w + 0.5
                                && r[1] >= tb_rect[1] - 0.5
                                && r[1] + r[3] <= tb_rect[1] + tb_rect[3] + 0.5,
                            "{ctx}: {name} overflows toolbar/window bounds: rect={r:?}, toolbar={tb_rect:?}"
                        );
                    };

                    let (hdr_rect, _) = rt
                        .presented("tb-header")
                        .unwrap_or_else(|| panic!("{ctx}: tb-header missing"));
                    let (title_rect, _) = rt
                        .presented("tb-title")
                        .unwrap_or_else(|| panic!("{ctx}: tb-title missing"));
                    let (mode_rect, _) = rt
                        .presented("main:mode-seg")
                        .unwrap_or_else(|| panic!("{ctx}: main:mode-seg missing"));
                    let (sys_cluster_rect, _) = rt
                        .presented("tb-sysproxy-cluster")
                        .unwrap_or_else(|| panic!("{ctx}: tb-sysproxy-cluster missing"));
                    let (sys_dot_rect, _) = rt
                        .presented("tb-sysproxy-conflict-dot")
                        .unwrap_or_else(|| panic!("{ctx}: tb-sysproxy-conflict-dot missing"));
                    let (sys_sw_rect, _) = rt
                        .presented("tb-sysproxy")
                        .unwrap_or_else(|| panic!("{ctx}: tb-sysproxy missing"));
                    let (tun_cluster_rect, _) = rt
                        .presented("tb-tun-cluster")
                        .unwrap_or_else(|| panic!("{ctx}: tb-tun-cluster missing"));
                    let (tun_sw_rect, _) = rt
                        .presented("tb-tun")
                        .unwrap_or_else(|| panic!("{ctx}: tb-tun missing"));
                    let (app_rect, _) = rt
                        .presented("tb-appearance")
                        .unwrap_or_else(|| panic!("{ctx}: tb-appearance missing"));
                    let (theme_rect, _) = rt
                        .presented("tb-theme")
                        .unwrap_or_else(|| panic!("{ctx}: tb-theme missing"));

                    for (name, r) in [
                        ("tb-header", hdr_rect),
                        ("tb-title", title_rect),
                        ("main:mode-seg", mode_rect),
                        ("tb-sysproxy-cluster", sys_cluster_rect),
                        ("tb-sysproxy-conflict-dot", sys_dot_rect),
                        ("tb-sysproxy", sys_sw_rect),
                        ("tb-tun-cluster", tun_cluster_rect),
                        ("tb-tun", tun_sw_rect),
                        ("tb-appearance", app_rect),
                        ("tb-theme", theme_rect),
                    ] {
                        assert_inside_toolbar(name, r);
                    }

                    // Fixed interactive controls must never be squeezed below their canonical geometry.
                    assert!(
                        (sys_sw_rect[2] - 32.0).abs() < 0.5 && (sys_sw_rect[3] - 18.0).abs() < 0.5,
                        "{ctx}: tb-sysproxy squeezed: {sys_sw_rect:?}"
                    );
                    assert!(
                        (tun_sw_rect[2] - 32.0).abs() < 0.5 && (tun_sw_rect[3] - 18.0).abs() < 0.5,
                        "{ctx}: tb-tun squeezed: {tun_sw_rect:?}"
                    );
                    assert!(
                        (theme_rect[2] - 28.0).abs() < 0.5,
                        "{ctx}: appearance button squeezed: theme={theme_rect:?}"
                    );
                    assert!(
                        title_rect[2] >= 24.0,
                        "{ctx}: tb-title squeezed: {title_rect:?}"
                    );

                    // Subtitle must sit strictly to the right of title inside tb-header without overlap.
                    if page != Page::Settings {
                        let (sub_rect, _) = rt
                            .presented("tb-subtitle")
                            .unwrap_or_else(|| panic!("{ctx}: tb-subtitle missing"));
                        assert_inside_toolbar("tb-subtitle", sub_rect);
                        assert_eq!(
                            rect_intersection_area(title_rect, sub_rect),
                            0.0,
                            "{ctx}: tb-title and tb-subtitle overlap: {title_rect:?} vs {sub_rect:?}"
                        );
                        assert!(
                            title_rect[0] + title_rect[2] <= sub_rect[0] + 0.5,
                            "{ctx}: tb-subtitle not to the right of tb-title: {title_rect:?} vs {sub_rect:?}"
                        );
                        assert!(
                            sub_rect[0] + sub_rect[2] <= hdr_rect[0] + hdr_rect[2] + 0.5,
                            "{ctx}: tb-subtitle overflows tb-header: {sub_rect:?} vs {hdr_rect:?}"
                        );
                        if page == Page::Rules {
                            assert!(
                                sub_rect[2] >= 160.0,
                                "{ctx}: Rules longest subtitle squeezed too narrow: {sub_rect:?}"
                            );
                        }
                    }

                    if let Some(dot_key) = expected_dot_key {
                        let (dot_rect, _) = rt
                            .presented(dot_key)
                            .unwrap_or_else(|| panic!("{ctx}: {dot_key} missing"));
                        assert_inside_toolbar(dot_key, dot_rect);
                        assert!(
                            (dot_rect[2] - 6.0).abs() < 0.5 && (dot_rect[3] - 6.0).abs() < 0.5,
                            "{ctx}: {dot_key} not 6x6: {dot_rect:?}"
                        );
                        assert!(
                            dot_rect[0] + dot_rect[2] < tun_sw_rect[0],
                            "{ctx}: {dot_key} overlaps or sits right of tb-tun: {dot_rect:?} vs {tun_sw_rect:?}"
                        );
                    }

                    let ordered_groups = [
                        ("tb-header", hdr_rect),
                        ("main:mode-seg", mode_rect),
                        ("tb-sysproxy-cluster", sys_cluster_rect),
                        ("tb-tun-cluster", tun_cluster_rect),
                        ("tb-appearance", app_rect),
                    ];
                    for pair in ordered_groups.windows(2) {
                        let (left_name, left_r) = pair[0];
                        let (right_name, right_r) = pair[1];
                        assert_eq!(
                            rect_intersection_area(left_r, right_r),
                            0.0,
                            "{ctx}: {left_name} overlaps {right_name}: {left_r:?} vs {right_r:?}"
                        );
                        assert!(
                            left_r[0] + left_r[2] <= right_r[0] + 0.5,
                            "{ctx}: {left_name} intrudes into {right_name}: {left_r:?} vs {right_r:?}"
                        );
                    }
                }
            }
        }

        // Verify 60fps dot appear/disappear transitions on Rules (worst-case subtitle) produce
        // zero transient overlap, zero horizontal wobble, zero unmount/remount (`path` stability,
        // no `exiting` ghosts, full opacity), and preserve smooth `tb-tun/knob` sliding motion.
        rt.update(|s, _| {
            s.app.page = Page::Rules;
            s.app.system_proxy = SystemProxyState::OtherApp {
                endpoint: "127.0.0.1:7890".into(),
            };
            s.app.tun_status = TunStatus::InstallingHelper;
            s.app.helper_service = HelperServiceState::Installing;
        });
        for _ in 0..20 {
            rt.frame(dt_60fps);
        }
        let find_path = |rt: &Runtime<UiState>, suffix: &str| -> String {
            rt.elements()
                .into_iter()
                .find(|e| !e.exiting && e.path.ends_with(suffix))
                .unwrap_or_else(|| panic!("expected active element ending with '{suffix}'"))
                .path
        };
        let baseline_tun_path = find_path(&rt, "/tb-tun");
        let baseline_sys_path = find_path(&rt, "/tb-sysproxy");
        let baseline_tun_label_path = find_path(&rt, "/tb-tun-label");
        let baseline_sys_label_path = find_path(&rt, "/tb-sysproxy-label");
        let (baseline_tun_sw, _) = rt.presented("tb-tun").expect("baseline tb-tun");
        let mut saw_midflight_knob = false;

        rt.update(|s, _| {
            s.app.system_proxy = SystemProxyState::Off;
            s.app.tun_status = TunStatus::Running;
            s.app.helper_service = HelperServiceState::Installed;
        });
        for frame_idx in 0..30 {
            rt.frame(dt_60fps);
            let (hdr_r, _) = rt.presented("tb-header").expect("tb-header frame");
            let (mode_r, _) = rt.presented("main:mode-seg").expect("mode-seg frame");
            let (sys_r, _) = rt
                .presented("tb-sysproxy-cluster")
                .expect("sysproxy-cluster frame");
            let (tun_r, _) = rt.presented("tb-tun-cluster").expect("tun-cluster frame");
            let (app_r, _) = rt.presented("tb-appearance").expect("appearance frame");
            let (tun_sw_r, tun_opacity) = rt.presented("tb-tun").expect("tb-tun frame");
            let (_, sys_opacity) = rt.presented("tb-sysproxy").expect("tb-sysproxy frame");

            assert!(
                tun_opacity > 0.99 && sys_opacity > 0.99,
                "{win_w:.0}x{win_h:.0} frame {frame_idx}: switch faded/remounted on dot toggle (tb-tun={tun_opacity}, tb-sysproxy={sys_opacity})"
            );
            assert!(
                (tun_sw_r[0] - baseline_tun_sw[0]).abs() < 0.5,
                "{win_w:.0}x{win_h:.0} frame {frame_idx}: tb-tun wobbled horizontally during dot toggle ({} vs {})",
                tun_sw_r[0],
                baseline_tun_sw[0]
            );

            let elements = rt.elements();
            for (expected_path, suffix) in [
                (&baseline_tun_path, "/tb-tun"),
                (&baseline_sys_path, "/tb-sysproxy"),
                (&baseline_tun_label_path, "/tb-tun-label"),
                (&baseline_sys_label_path, "/tb-sysproxy-label"),
            ] {
                assert!(
                    !elements
                        .iter()
                        .any(|e| e.exiting && e.path.ends_with(suffix)),
                    "{win_w:.0}x{win_h:.0} frame {frame_idx}: exiting ghost detected for '{suffix}'"
                );
                let active_path = elements
                    .iter()
                    .find(|e| !e.exiting && e.path.ends_with(suffix))
                    .map(|e| e.path.as_str());
                assert_eq!(
                    active_path,
                    Some(expected_path.as_str()),
                    "{win_w:.0}x{win_h:.0} frame {frame_idx}: path drifted for '{suffix}'"
                );
            }

            if let Some(tun_idx) = elements
                .iter()
                .position(|e| !e.exiting && e.path == baseline_tun_path)
                && let Some(knob) = elements.iter().find(|e| e.parent == Some(tun_idx))
            {
                let rel_x = knob.rect[0] - elements[tun_idx].rect[0];
                if rel_x > 2.5 && rel_x < 15.5 {
                    saw_midflight_knob = true;
                }
            }

            for pair in [hdr_r, mode_r, sys_r, tun_r, app_r].windows(2) {
                assert_eq!(
                    rect_intersection_area(pair[0], pair[1]),
                    0.0,
                    "{win_w:.0}x{win_h:.0} frame {frame_idx}: transient toolbar overlap {:?} vs {:?}",
                    pair[0],
                    pair[1]
                );
            }
        }
        assert!(
            saw_midflight_knob,
            "{win_w:.0}x{win_h:.0}: tb-tun knob must glide smoothly from OFF to ON during dot toggle"
        );
        assert!(
            switch_checked(&rt, "tb-tun"),
            "{win_w:.0}x{win_h:.0}: tb-tun must settle checked after Running transition"
        );
    }
}
