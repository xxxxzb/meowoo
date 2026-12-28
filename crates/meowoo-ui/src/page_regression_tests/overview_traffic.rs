use super::*;

#[test]
fn overview_minutes5_chart_primitives_stay_bounded_across_catppuccin_and_multi_pastel() {
    use std::time::Instant;

    const KIND_SEGMENT: f32 = 5.0;
    const KIND_TRIANGLE: f32 = 6.0;

    for (mode_label, pref, is_dark) in [
        ("dark", ThemePreference::Dark, true),
        ("light", ThemePreference::Light, false),
    ] {
        for (win_label, window) in [
            ("60s", meowoo_model::TrafficWindow::Seconds60),
            ("5m(300pts)", meowoo_model::TrafficWindow::Minutes5),
        ] {
            let app = AppState::demo_fixture(pref, false);
            assert_eq!(
                app.down_history.len(),
                meowoo_model::TrafficWindow::Minutes5.sample_count(),
                "demo_fixture must carry 300 samples for Minutes5 coverage"
            );

            let mut ui = UiState::new(app, None);
            ui.traffic_window = window;
            let mut rt = Runtime::new(ui, shell::view, (1280.0, 820.0), Env::new(is_dark, 2.0));
            rt.frame(0.0);

            let tris = rt
                .instances
                .iter()
                .filter(|i| (i.params[1] - KIND_TRIANGLE).abs() < 0.01)
                .count();
            let segs = rt
                .instances
                .iter()
                .filter(|i| (i.params[1] - KIND_SEGMENT).abs() < 0.01)
                .count();
            let total = rt.instances.len();

            rt.update(|s, _| {
                s.app
                    .apply_event(BackendEvent::Traffic(meowoo_model::TrafficSample {
                        down: 42,
                        up: 18,
                        down_total: s.app.session_down_bytes,
                        up_total: s.app.session_up_bytes,
                    }));
            });
            rt.frame(1.0 / 60.0);

            rt.update(|s, _| {
                s.app
                    .apply_event(BackendEvent::Traffic(meowoo_model::TrafficSample {
                        down: 134_637_158,
                        up: 966_656,
                        down_total: s.app.session_down_bytes,
                        up_total: s.app.session_up_bytes,
                    }));
            });
            let mut anim_frames = 0usize;
            let mut frame_ms = Vec::new();
            for _ in 0..30 {
                let tf = Instant::now();
                let active = rt.frame(1.0 / 60.0);
                frame_ms.push(tf.elapsed().as_secs_f64() * 1000.0);
                if active {
                    anim_frames += 1;
                } else {
                    break;
                }
            }
            let max_frame_ms = frame_ms.iter().copied().fold(0.0_f64, f64::max);
            eprintln!(
                "[AFTER] {mode_label:16} | {win_label:10} | tris={tris:5} segs={segs:4} total_inst={total:5} | max_frame={max_frame_ms:6.3}ms anim_frames={anim_frames}"
            );

            assert!(
                tris > 40,
                "{mode_label}/{win_label}: area fill must render triangles"
            );
            assert!(
                segs > 40,
                "{mode_label}/{win_label}: curves must render segments"
            );
            assert!(
                tris <= 2_200,
                "{mode_label}/{win_label}: triangle count {tris} regressed above budget (old baseline was ~13,085–13,356)"
            );
            assert!(
                segs <= 900,
                "{mode_label}/{win_label}: segment count {segs} regressed above budget (old baseline was ~2,204–2,856)"
            );
            assert_eq!(
                anim_frames, 0,
                "{mode_label}/{win_label}: rate digit jump must not start layout-spring frames"
            );
        }
    }
}

#[test]
fn overview_rate_jumps_stay_tight_stable_and_decoupled_from_chart_rebuilds() {
    for (size_label, size) in [("1280x820", (1280.0, 820.0)), ("960x640", (960.0, 640.0))] {
        let app = AppState::demo_fixture(ThemePreference::Dark, false);

        let mut ui = UiState::new(app, None);
        ui.traffic_window = meowoo_model::TrafficWindow::Minutes5;
        let mut rt = Runtime::new(ui, shell::view, size, Env::new(true, 2.0));
        crate::chart::reset_traffic_chart_build_count();
        rt.frame(0.0);
        assert_eq!(
            crate::chart::traffic_chart_build_count(),
            1,
            "{size_label}: initial Overview render should build chart once"
        );

        // Decoupling proof: high-frequency rate text & non-history updates must hit rune::memo
        // and perform ZERO traffic_chart rebuilds.
        crate::chart::reset_traffic_chart_build_count();
        for (proxy_bps, direct_bps) in [
            (8_u64, 4_u64),
            (42, 18),
            (966_656, 65_536),
            (13_002_342, 840_704),
            (134_637_158, 10_328_474),
        ] {
            rt.update(|s, _| {
                s.app.current_proxy_bps = proxy_bps;
                s.app.current_direct_bps = direct_bps;
                s.app.uptime_secs = s.app.uptime_secs.saturating_add(1);
                s.app.session_down_bytes = s.app.session_down_bytes.saturating_add(proxy_bps);
            });
            let active = rt.frame(1.0 / 60.0);
            assert!(
                !active,
                "{size_label}: rate text change ({proxy_bps} / {direct_bps}) must land instantly with 0 spring frames"
            );
        }
        assert_eq!(
            crate::chart::traffic_chart_build_count(),
            0,
            "{size_label}: high-frequency rate text / uptime updates must not rebuild traffic_chart"
        );

        let (x60, y60) = rt.find("win-60s").expect("win-60s present");
        rt.pointer_down(x60, y60);
        rt.pointer_up(x60, y60);
        for _ in 0..30 {
            if !rt.frame(1.0 / 60.0) {
                break;
            }
        }
        assert_eq!(
            rt.state.traffic_window,
            meowoo_model::TrafficWindow::Seconds60
        );
        assert!(
            crate::chart::traffic_chart_build_count() >= 1,
            "{size_label}: switching to 60s must rebuild chart"
        );

        crate::chart::reset_traffic_chart_build_count();
        let (x5m, y5m) = rt.find("win-5m").expect("win-5m present");
        rt.pointer_down(x5m, y5m);
        rt.pointer_up(x5m, y5m);
        for _ in 0..30 {
            if !rt.frame(1.0 / 60.0) {
                break;
            }
        }
        assert_eq!(
            rt.state.traffic_window,
            meowoo_model::TrafficWindow::Minutes5
        );
        assert_eq!(
            crate::chart::traffic_chart_build_count(),
            1,
            "{size_label}: switching back to 5m should rebuild chart exactly once (even while seg indicator animates)"
        );

        // Measure direct column anchor & unit gaps across full BackendEvent::Traffic B/s <-> KB/s <-> MB/s jumps.
        let find_rect = |rt: &Runtime<UiState>, key: &str| -> [f32; 4] {
            rt.elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some(key))
                .unwrap_or_else(|| panic!("{size_label}: missing element key '{key}'"))
                .rect
        };
        let card_rect = find_rect(&rt, "ov-traffic-card");
        let baseline_direct_x = find_rect(&rt, "ov-direct-col")[0];

        let samples: &[(u64, u64)] = &[
            (8, 5),
            (42, 512),
            (966_656, 65_536),
            (13_002_342, 840_704),
            (134_637_158, 10_328_474),
            (900_000_000, 120_000_000),
            (655_360, 49_152),
            (3_586_130, 319_488),
        ];

        for &(down_bps, up_bps) in samples {
            rt.update(|s, _| {
                s.app
                    .apply_event(BackendEvent::Traffic(meowoo_model::TrafficSample {
                        down: down_bps,
                        up: up_bps,
                        down_total: s.app.session_down_bytes.saturating_add(down_bps),
                        up_total: s.app.session_up_bytes.saturating_add(up_bps),
                    }));
            });
            // Check IMMEDIATELY on the very first 60fps frame (no settle loop!).
            let active = rt.frame(1.0 / 60.0);
            assert!(
                !active,
                "{size_label}: Traffic sample ({down_bps}/{up_bps}) must land without triggering layout springs"
            );

            let p_num = find_rect(&rt, "ov-proxy-num");
            let p_unit = find_rect(&rt, "ov-proxy-unit");
            let d_col = find_rect(&rt, "ov-direct-col");
            let d_num = find_rect(&rt, "ov-direct-num");
            let d_unit = find_rect(&rt, "ov-direct-unit");

            let p_gap = p_unit[0] - (p_num[0] + p_num[2]);
            let d_gap = d_unit[0] - (d_num[0] + d_num[2]);
            assert!(
                (p_gap - 6.0).abs() <= 1.2,
                "{size_label} ({down_bps}): proxy num->unit gap drifted to {p_gap:.2}pt (num={p_num:?}, unit={p_unit:?})"
            );
            assert!(
                (d_gap - 6.0).abs() <= 1.2,
                "{size_label} ({up_bps}): direct num->unit gap drifted to {d_gap:.2}pt (num={d_num:?}, unit={d_unit:?})"
            );
            assert!(
                (d_col[0] - baseline_direct_x).abs() <= 0.5,
                "{size_label} ({down_bps}/{up_bps}): direct column jumped horizontally from {baseline_direct_x:.2} to {:.2}",
                d_col[0]
            );
            assert!(
                d_unit[0] + d_unit[2] <= card_rect[0] + card_rect[2] - 292.0,
                "{size_label} ({down_bps}/{up_bps}): direct rate ({d_unit:?}) overflowed into right stats column (card={card_rect:?})"
            );
        }
    }
}

#[test]
fn overview_redesign_layout_today_stats_usage_ring_and_stats_navigation() {
    for theme in [ThemePreference::Dark, ThemePreference::Light] {
        for (size_label, size) in [("1280x820", (1280.0, 820.0)), ("960x640", (960.0, 640.0))] {
            let label = format!("ov-redesign-{theme:?}-{size_label}");
            let mut app = AppState::demo_fixture(theme, false);
            app.page = Page::Overview;
            app.settings.active_subscription_id = Some("backup-local".into());

            let mut rt = Runtime::new(
                UiState::new(app, None),
                shell::view,
                size,
                Env::new(theme == ThemePreference::Dark, 2.0),
            );
            rt.frame(0.0);

            for key in [
                "ov-traffic-card",
                "ov-proxy-col",
                "ov-direct-col",
                "ov-traffic-chart",
                "ov-today-cell",
                "ov-today-total",
                "ov-today-ratio-bar",
                "ov-today-proxy",
                "ov-today-direct",
                "ov-conn-cell",
                "ov-mem-cell",
                "ov-mid-row",
                "ov-exit-card",
                "ov-usage-card",
                "ov-usage-ring",
                "ov-usage-source-badge",
                "ov-usage-go-stats",
                "ov-usage-amount",
                "ov-bottom-row",
                "ov-top-hosts-card",
                "ov-host-row-0",
                "ov-host-route-0",
                "ov-rule-hits-card",
                "ov-rule-row-0",
            ] {
                assert!(
                    rt.find(key).is_some(),
                    "{label}: expected redesigned overview key '{key}' to be present"
                );
            }

            assert_eq!(
                texts_under_key(&rt, "ov-usage-source-badge"),
                vec!["本地估算"],
                "{label}: active local-estimate subscription must show '本地估算' badge"
            );

            assert_eq!(texts_under_key(&rt, "ov-host-route-0"), vec!["代理"]);
            assert_eq!(texts_under_key(&rt, "ov-host-route-3"), vec!["直连"]);
            assert_eq!(texts_under_key(&rt, "ov-host-route-4"), vec!["拦截"]);
            let rule_texts = texts_under_key(&rt, "ov-rule-hits-card");
            assert!(
                rule_texts
                    .iter()
                    .any(|t| t.contains("当前活跃连接 · 按连接数")),
                "{label}: rule hits card must indicate today's connection-count basis: {rule_texts:?}"
            );
            assert!(
                rule_texts.iter().any(|t| t.contains("1,310 次")),
                "{label}: rule hits card must display today's connection counts: {rule_texts:?}"
            );

            click_key(&mut rt, "ov-usage-go-stats", 0.05);
            assert_eq!(
                rt.state.app.page,
                Page::Stats,
                "{label}: expected Page::Stats"
            );
            assert_eq!(
                rt.state.app.stats.tab,
                meowoo_model::StatsTab::Usage,
                "{label}: expected StatsTab::Usage"
            );
            assert_eq!(
                rt.state.app.stats.selected_subscription_id.as_deref(),
                Some("backup-local"),
                "{label}: stats usage jump must target the active subscription"
            );
            assert!(rt.find("page-Stats").is_some());
            assert!(rt.find("stats-usage-view").is_some());
        }
    }

    let mut unset_app = AppState::demo_fixture(ThemePreference::Dark, false);
    unset_app.page = Page::Overview;
    unset_app.settings.active_subscription_id = Some("backup-local".into());
    unset_app.settings.remove_usage_estimate("backup-local");
    let mut rt = Runtime::new(
        UiState::new(unset_app, None),
        shell::view,
        (1280.0, 820.0),
        Env::new(true, 2.0),
    );
    rt.frame(0.0);
    assert_eq!(
        texts_under_key(&rt, "ov-usage-source-badge"),
        vec!["未设置"]
    );
    assert!(rt.find("ov-usage-setup-btn").is_some());
    click_key(&mut rt, "ov-usage-setup-btn", 0.05);
    assert_eq!(rt.state.app.page, Page::Stats);
    assert_eq!(rt.state.app.stats.tab, meowoo_model::StatsTab::Usage);
}

#[test]
fn traffic_stage_switches_between_live_wave_60s_and_5m_cleanly() {
    crate::chart::reset_traffic_chart_build_count();
    let (mut rt, _cmd_rx) = make_runtime(Page::Overview);
    rt.frame(0.0);

    assert_eq!(rt.state.traffic_window, meowoo_model::TrafficWindow::Wave);
    assert!(rt.find("win-wave").is_some());
    assert!(rt.find("win-60s").is_some());
    assert!(rt.find("win-5m").is_some());
    assert!(
        rt.presented("ov-exit-wave").is_none(),
        "exit card should stay clean now that wave lives in the real-time traffic stage"
    );

    let (card_rect, _) = rt.presented("ov-traffic-card").expect("ov-traffic-card");
    let (chart_rect, _) = rt.presented("ov-traffic-chart").expect("ov-traffic-chart");
    assert!(
        chart_rect[1] >= card_rect[1]
            && chart_rect[1] + chart_rect[3] <= card_rect[1] + card_rect[3] + 0.5,
        "ov-traffic-chart ({chart_rect:?}) must stay inside ov-traffic-card ({card_rect:?})"
    );
    assert!(
        chart_rect[3] >= 176.0,
        "live waveform stage should occupy the full 176pt chart area: {chart_rect:?}"
    );
    assert_eq!(
        crate::chart::traffic_chart_build_count(),
        0,
        "Wave mode should render live waveform without building stacked history chart"
    );

    for step in 1..=10 {
        let clock = step as f64 * (1.0 / 60.0);
        rt.update(|s, _| {
            s.advance_traffic_wave(clock);
        });
        rt.frame(1.0 / 60.0);
    }
    assert_eq!(crate::chart::traffic_chart_build_count(), 0);

    click_key(&mut rt, "win-60s", 0.016);
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
    assert_eq!(
        rt.state.traffic_window,
        meowoo_model::TrafficWindow::Seconds60
    );
    assert_eq!(crate::chart::traffic_chart_build_count(), 1);

    click_key(&mut rt, "win-wave", 0.016);
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
    assert_eq!(rt.state.traffic_window, meowoo_model::TrafficWindow::Wave);
    assert!(!rt.animating, "switching back to Wave must settle at rest");
}

#[test]
fn overview_wave_ticks_skip_non_wave_rebuilds_and_compute_today_split_once_per_data_change() {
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
    app.page = Page::Overview;

    let mut rt = Runtime::new(
        UiState::new(app, Some(bridge)),
        shell::view,
        (960.0, 640.0),
        Env::new(true, 2.0),
    );
    crate::pages::overview::reset_overview_build_counts();
    crate::shell::reset_sidebar_build_count();
    rt.frame(0.0);

    assert_eq!(
        crate::pages::overview::overview_today_split_call_count(),
        1,
        "initial overview render must compute resolved_today_split() once, not twice"
    );
    assert_eq!(crate::shell::sidebar_build_count(), 1);

    let rev0 = rt.state.overview_data_rev();
    crate::pages::overview::reset_overview_build_counts();
    crate::shell::reset_sidebar_build_count();

    for step in 1..=20 {
        let clock = step as f64 / 60.0;
        rt.update(|s, _| {
            assert!(s.advance_traffic_wave(clock));
        });
        rt.frame(1.0 / 60.0);
    }
    assert_eq!(rt.state.overview_data_rev(), rev0);
    assert_eq!(
        crate::pages::overview::overview_non_wave_build_count(),
        0,
        "60 FPS wave ticks must reuse memoized overview non-wave panels"
    );
    assert_eq!(
        crate::pages::overview::overview_today_split_call_count(),
        0,
        "60 FPS wave ticks must never recompute resolved_today_split()"
    );
    assert_eq!(
        crate::shell::sidebar_build_count(),
        0,
        "60 FPS wave ticks must reuse memoized sidebar"
    );

    ev_tx
        .send(BackendEvent::Traffic(meowoo_model::TrafficSample {
            down: 1_048_576,
            up: 131_072,
            down_total: 10_000_000,
            up_total: 2_000_000,
        }))
        .expect("send 1Hz traffic sample");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    rt.frame(0.4);
    assert_eq!(
        rt.state.overview_data_rev(),
        rev0,
        "1Hz Traffic sample must not invalidate non-wave overview panels"
    );
    assert_eq!(
        crate::pages::overview::overview_non_wave_build_count(),
        0,
        "1Hz Traffic sample must not rebuild memoized overview non-wave panels"
    );
    assert_eq!(
        crate::shell::sidebar_build_count(),
        1,
        "1Hz Traffic sample updates sidebar rate readout once"
    );
    crate::shell::reset_sidebar_build_count();

    let mut conns = rt.state.app.connections.clone();
    conns.connections.push(ConnectionEntry {
        id: "wave-new-conn".into(),
        metadata: ConnectionMetadata {
            network: "tcp".into(),
            host: "memo-verify.example".into(),
            destination_port: 443,
            process: "Chrome".into(),
            ..Default::default()
        },
        upload: 2048,
        download: 4096,
        chains: vec!["香港 01".into(), "节点选择".into()],
        rule: "DOMAIN".into(),
        rule_payload: "memo-verify.example".into(),
        ..Default::default()
    });
    ev_tx
        .send(BackendEvent::Connections(conns))
        .expect("send connections");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    rt.frame(0.5);
    assert!(rt.state.overview_data_rev() > rev0);
    assert_eq!(
        crate::pages::overview::overview_today_split_call_count(),
        1,
        "data refresh must compute resolved_today_split() once across today cell and top hosts"
    );
    assert_eq!(crate::shell::sidebar_build_count(), 1);
}

#[test]
fn overview_rate_keys_keep_each_value_and_unit_under_their_own_column() {
    for (theme, dark) in [
        (ThemePreference::Dark, true),
        (ThemePreference::Light, false),
    ] {
        let mut app = AppState::demo_fixture(theme, false);
        app.current_proxy_bps = 1_048_576;
        app.current_direct_bps = 17;
        let mut rt = Runtime::new(
            UiState::new(app, None),
            shell::view,
            (960.0, 640.0),
            Env::new(dark, 2.0),
        );
        rt.frame(0.0);
        for (prefix, label, num, unit) in [
            ("ov-proxy", "代理", "1.00", "MB/s"),
            ("ov-direct", "直连", "17", "B/s"),
        ] {
            assert_eq!(
                texts_under_key(&rt, &format!("{prefix}-col")),
                [label, num, unit]
            );
            assert_eq!(texts_under_key(&rt, &format!("{prefix}-rate")), [num, unit]);
            assert_eq!(texts_under_key(&rt, &format!("{prefix}-num")), [num]);
            assert_eq!(texts_under_key(&rt, &format!("{prefix}-unit")), [unit]);
        }
    }
}
