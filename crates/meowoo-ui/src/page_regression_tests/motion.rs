use super::*;

fn rect_max_delta(a: [f32; 4], b: [f32; 4]) -> f32 {
    (0..4).map(|k| (a[k] - b[k]).abs()).fold(0.0_f32, f32::max)
}

fn find_rect_by_suffix<S: 'static>(rt: &Runtime<S>, suffix: &str) -> Option<([f32; 4], bool)> {
    rt.elements()
        .into_iter()
        .find(|e| e.path.ends_with(suffix))
        .map(|e| (e.rect, e.moving))
}

#[test]
fn sidebar_indicator_flies_smoothly_on_rapid_page_clicks_and_settles_at_rest() {
    let (mut rt, _cmd_rx) = make_runtime(Page::Overview);
    let initial_ind = rt
        .elements()
        .into_iter()
        .find(|e| e.path.ends_with("/nav-active-indicator"))
        .expect("initial persistent sidebar indicator");
    let initial_bg = rt
        .elements()
        .into_iter()
        .find(|e| e.path.ends_with("/nav-active-bg"))
        .expect("initial persistent sidebar active background");
    let expected_ind_path = initial_ind.path;
    let expected_bg_path = initial_bg.path;
    assert!(!initial_ind.moving, "initial frame must be settled");
    assert!(
        (initial_ind.rect[2] - 2.5).abs() < 0.5 && (initial_ind.rect[3] - 16.0).abs() < 0.5,
        "unexpected indicator size: {:?}",
        initial_ind.rect
    );

    let (ov_rect, _) = rt.presented("nav-Overview").expect("nav-Overview");
    let (set_rect, _) = rt.presented("nav-Settings").expect("nav-Settings");
    let min_y = ov_rect[1] + 9.0;
    let max_y = set_rect[1] + 9.0;

    let mut last_rect = initial_ind.rect;
    let mut saw_mid_flight = false;
    for (target_key, step_frames) in [
        ("nav-Proxies", 24usize),
        ("nav-Connections", 24usize),
        ("nav-Settings", 24usize),
        ("nav-Overview", 24usize),
        ("nav-Rules", 5usize),
        ("nav-Logs", 5usize),
        ("nav-Connections", 70usize),
    ] {
        let (x, y) = rt.find(target_key).expect("sidebar nav target present");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        for f in 0..step_frames {
            rt.frame(1.0 / 60.0);
            let els = rt.elements();
            let indicators: Vec<_> = els
                .iter()
                .filter(|e| e.path.ends_with("/nav-active-indicator"))
                .collect();
            assert_eq!(
                indicators.len(),
                1,
                "expected exactly one persistent nav-active-indicator on {target_key} frame {f}, found {}",
                indicators.len()
            );
            let ind = indicators[0];
            assert_eq!(
                ind.path, expected_ind_path,
                "nav-active-indicator remounted under a different path ({} -> {}) on {target_key} frame {f} (causes pop-out/pop-in/appear-then-jump)",
                expected_ind_path, ind.path
            );
            assert!(
                !ind.exiting && ind.opacity >= 0.99,
                "nav-active-indicator must stay continuously visible without pop-in/pop-out: exiting={}, opacity={}",
                ind.exiting,
                ind.opacity
            );

            let bg = els
                .iter()
                .find(|e| e.path == expected_bg_path)
                .unwrap_or_else(|| {
                    panic!("expected persistent {expected_bg_path} on {target_key} frame {f}")
                });
            assert!(
                (ind.rect[0] - bg.rect[0]).abs() < 0.5
                    && (ind.rect[1] - (bg.rect[1] + 9.0)).abs() < 0.5,
                "nav-active-indicator detached from nav-active-bg on {target_key} frame {f}: ind={:?}, bg={:?}",
                ind.rect,
                bg.rect
            );
            assert!(
                ind.rect[0] >= 0.0 && ind.rect[0] + ind.rect[2] <= SIDEBAR_WIDTH,
                "sidebar indicator overflowed sidebar horizontally: {:?}",
                ind.rect
            );
            assert!(
                ind.rect[1] >= min_y - 0.5 && ind.rect[1] <= max_y + 0.5,
                "sidebar indicator overshot vertical nav bounds [{min_y}, {max_y}]: {:?}",
                ind.rect
            );
            if (ind.rect[1] - last_rect[1]).abs() > 0.1 {
                saw_mid_flight = true;
            }
            saw_mid_flight |= ind.moving;
            last_rect = ind.rect;
        }
    }

    assert!(
        saw_mid_flight,
        "sidebar indicator must glide smoothly during 60fps page transitions"
    );

    let (nav_conn_rect, _) = rt
        .presented("nav-Connections")
        .expect("nav-Connections presented");
    let (final_rect, final_moving) = find_rect_by_suffix(&rt, "/nav-active-indicator")
        .expect("final persistent nav-active-indicator");
    assert!(
        !final_moving && !rt.animating,
        "sidebar indicator must settle cleanly with zero residual animation"
    );
    assert!(
        (final_rect[0] - nav_conn_rect[0]).abs() < 0.5
            && (final_rect[1] - (nav_conn_rect[1] + 9.0)).abs() < 0.5,
        "indicator did not land cleanly on nav-Connections: indicator={final_rect:?}, nav={nav_conn_rect:?}"
    );
}

#[test]
fn sidebar_indicator_60fps_cross_group_has_zero_motion_gate_findings_and_aligns_all_pages() {
    let (rt, _cmd_rx) = make_runtime(Page::Overview);
    let mut run = motion_gate::Run::new(rt, 60.0);
    run.idle(0.1);
    run.step();

    for (target_key, settle_secs) in [
        ("nav-Proxies", 0.40),
        ("nav-Connections", 0.40),
        ("nav-Settings", 0.45),
        ("nav-Overview", 0.45),
        ("nav-Rules", 0.12),
        ("nav-Logs", 0.12),
        ("nav-Dns", 0.40),
        ("nav-Overview", 0.55),
    ] {
        run.act(&format!("tap {target_key}"), |rt| {
            motion_gate::Run::tap(rt, target_key);
        });
        run.play(settle_secs);
    }
    run.quiet();
    run.play(0.25);

    // At 60fps, a 288pt critically damped spring launch has analytic acceleration ~21 pt/frame^2
    // (exceeding motion_gate's 120Hz-calibrated 10 pt/frame `jerk` threshold), so gate every
    // discontinuity / lifecycle / settle finding here (and verify zero findings at all at rest).
    let indicator_findings: Vec<_> = run
        .finish()
        .into_iter()
        .filter(|f| {
            (f.element.contains("nav-active-indicator") || f.element.contains("nav-active-bg"))
                && f.kind != "jerk"
        })
        .collect();
    assert!(
        indicator_findings.is_empty(),
        "60fps cross-group sidebar transitions must have zero motion_gate findings (appear-then-jump/pop-in/pop-out/jump/overshoot/reversal/wakes-after-end): {indicator_findings:#?}"
    );

    let (mut rt, _cmd_rx) = make_runtime(Page::Overview);
    for page in Page::ALL {
        let key = format!("nav-{page:?}");
        click_key(&mut rt, &key, 0.016);
        for _ in 0..60 {
            rt.frame(1.0 / 60.0);
        }
        let (nav_rect, _) = rt
            .presented(&key)
            .unwrap_or_else(|| panic!("missing {key}"));
        let (ind_rect, ind_moving) = find_rect_by_suffix(&rt, "/nav-active-indicator")
            .unwrap_or_else(|| panic!("missing nav-active-indicator on {page:?}"));
        let (bg_rect, bg_moving) = find_rect_by_suffix(&rt, "/nav-active-bg")
            .unwrap_or_else(|| panic!("missing nav-active-bg on {page:?}"));
        assert!(
            !ind_moving && !bg_moving && !rt.animating,
            "sidebar indicator failed to settle at rest on {page:?}"
        );
        assert!(
            (bg_rect[0] - nav_rect[0]).abs() < 0.5
                && (bg_rect[1] - nav_rect[1]).abs() < 0.5
                && (ind_rect[0] - nav_rect[0]).abs() < 0.5
                && (ind_rect[1] - (nav_rect[1] + 9.0)).abs() < 0.5,
            "sidebar indicator misaligned on {page:?}: nav={nav_rect:?}, bg={bg_rect:?}, ind={ind_rect:?}"
        );
    }
}

#[test]
fn mode_segmented_control_glides_on_rapid_clicks_and_isolates_main_and_popover_scopes() {
    let (mut rt, _cmd_rx) = make_runtime(Page::Overview);
    let (rule_rect, _) = rt.presented("tb-rule").expect("tb-rule presented");
    let (direct_rect, _) = rt.presented("tb-direct").expect("tb-direct presented");
    let min_x = rule_rect[0];
    let max_right = direct_rect[0] + direct_rect[2];

    let (mut last_pill, _) = find_rect_by_suffix(&rt, "/main:mode-seg/seg-indicator")
        .expect("initial main seg-indicator on tb-rule");
    let mut saw_moving = false;

    for (target, frames) in [
        ("tb-global", 6usize),
        ("tb-direct", 6usize),
        ("tb-rule", 6usize),
        ("tb-direct", 120usize),
    ] {
        let (x, y) = rt.find(target).expect("toolbar mode target present");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        for _ in 0..frames {
            rt.frame(1.0 / 120.0);
            let (rect, moving) = find_rect_by_suffix(&rt, "/main:mode-seg/seg-indicator")
                .expect("expected main seg-indicator while switching toolbar mode");
            assert!(
                rect[0] >= min_x - 0.5 && rect[0] + rect[2] <= max_right + 0.5,
                "main seg-indicator overshot/overflowed segmented container: pill={rect:?}, bounds=[{min_x}, {max_right}]"
            );
            assert!(
                rect_max_delta(rect, last_pill) < 20.0,
                "main seg-indicator jumped during rapid click retarget: {last_pill:?} -> {rect:?}"
            );
            saw_moving |= moving;
            last_pill = rect;
        }
    }
    assert!(
        saw_moving,
        "main mode segmented indicator must animate smoothly"
    );
    assert!(
        !rt.animating,
        "main mode segmented control must reach zero-redraw rest state"
    );
    assert!(
        (last_pill[0] - direct_rect[0]).abs() < 1.0,
        "main seg-indicator did not land on tb-direct: pill={last_pill:?}, tb-direct={direct_rect:?}"
    );

    let mut mb_state = UiState::new(AppState::demo_fixture(ThemePreference::Dark, false), None);
    mb_state.menubar_only = true;
    let mut pop_rt = Runtime::new(mb_state, shell::view, (340.0, 800.0), Env::new(true, 2.0));
    pop_rt.frame(0.0);
    let (mb_rule_rect, _) = pop_rt
        .presented("mb-mode-rule")
        .expect("mb-mode-rule presented");
    let (mb_direct_rect, _) = pop_rt
        .presented("mb-mode-direct")
        .expect("mb-mode-direct presented");
    let (mut pop_last, _) = find_rect_by_suffix(&pop_rt, "/menubar:mode-seg/seg-indicator")
        .expect("initial popover seg-indicator on mb-mode-rule");
    let mut pop_moving = false;

    for (target, frames) in [("mb-mode-global", 6usize), ("mb-mode-direct", 120usize)] {
        let (x, y) = pop_rt.find(target).expect("popover mode target present");
        pop_rt.pointer_down(x, y);
        pop_rt.pointer_up(x, y);
        for _ in 0..frames {
            pop_rt.frame(1.0 / 120.0);
            let (rect, moving) = find_rect_by_suffix(&pop_rt, "/menubar:mode-seg/seg-indicator")
                .expect("expected popover seg-indicator");
            assert!(
                rect[0] >= mb_rule_rect[0] - 0.5
                    && rect[0] + rect[2] <= mb_direct_rect[0] + mb_direct_rect[2] + 0.5,
                "popover seg-indicator overflowed container: {rect:?}"
            );
            assert!(
                rect_max_delta(rect, pop_last) < 20.0,
                "popover seg-indicator jumped during rapid retarget: {pop_last:?} -> {rect:?}"
            );
            pop_moving |= moving;
            pop_last = rect;
        }
    }
    assert!(
        pop_moving,
        "popover mode seg-indicator must animate smoothly"
    );
    assert!(
        !pop_rt.animating,
        "popover mode segmented control must settle cleanly at rest"
    );
    assert!(
        (pop_last[0] - mb_direct_rect[0]).abs() < 1.0,
        "popover seg-indicator did not land on mb-mode-direct: pill={pop_last:?}, target={mb_direct_rect:?}"
    );
}

#[test]
fn switch_knob_animates_without_overshoot_on_rapid_toggles_and_settles() {
    let (mut rt, _cmd_rx) = make_runtime(Page::Settings);
    rt.wheel(640.0, 400.0, -320.0);
    rt.frame(0.01);
    let (track, _) = rt.presented("set-lan").expect("set-lan switch rendered");
    let (initial_knob, _) =
        find_rect_by_suffix(&rt, "/set-lan/knob").expect("set-lan knob rendered");
    let knob_w = initial_knob[2];
    let min_x = track[0] + 2.0;
    let max_x = track[0] + track[2] - knob_w - 2.0;

    let mut saw_mid_position = false;
    let mut last_x = initial_knob[0];
    for frames in [5usize, 5usize, 120usize] {
        let (cx, cy) = rt.find("set-lan").expect("set-lan hit target");
        rt.pointer_down(cx, cy);
        rt.pointer_up(cx, cy);
        for _ in 0..frames {
            rt.frame(1.0 / 120.0);
            let (knob, _) = find_rect_by_suffix(&rt, "/set-lan/knob").expect("knob mounted");
            assert!(
                knob[0] >= min_x - 0.5 && knob[0] <= max_x + 0.5,
                "switch knob overshot track bounds: x={}, allowed=[{min_x}, {max_x}]",
                knob[0]
            );
            assert!(
                (knob[0] - last_x).abs() < 6.0,
                "switch knob jumped unexpectedly: {last_x} -> {}",
                knob[0]
            );
            if knob[0] > min_x + 1.0 && knob[0] < max_x - 1.0 {
                saw_mid_position = true;
            }
            last_x = knob[0];
        }
    }

    assert!(
        saw_mid_position,
        "switch knob should pass smoothly through intermediate positions"
    );
    assert!(
        !rt.animating,
        "switch animation must settle to zero-redraw rest state"
    );
    assert!(
        (last_x - max_x).abs() < 1.0,
        "switch knob did not land on right edge after 3 toggles: x={last_x}, max_x={max_x}"
    );
}

#[test]
fn matched_proxy_badge_drawer_and_modal_transitions_settle_cleanly_at_rest() {
    let (mut rt, _cmd_rx) = make_runtime(Page::Proxies);
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
    let nodes: Vec<String> = rt
        .elements()
        .into_iter()
        .filter_map(|e| e.key)
        .filter(|k| k.starts_with("node-"))
        .collect();
    assert!(nodes.len() >= 2, "expected multiple proxy nodes: {nodes:?}");
    click_key(&mut rt, &nodes[1], 0.016);
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
    assert!(
        !rt.animating,
        "matched proxy check badge transition must settle at rest"
    );

    let (mut rt, _cmd_rx) = make_runtime(Page::Connections);
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
    click_key(&mut rt, "conn-c2", 0.016);
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.presented("conn-drawer").is_some());
    assert!(!rt.animating, "conn-drawer entrance must settle at rest");
    click_key(&mut rt, "drawer-close", 0.016);
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.presented("conn-drawer").is_none());
    assert!(!rt.animating, "conn-drawer dismissal must settle at rest");
}

#[test]
fn shimmer_reveal_matched_and_subtab_transitions_render_and_settle_cleanly() {
    let (mut rt, _cmd_rx) = make_runtime(Page::Proxies);
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.presented("px-group-indicator").is_some());
    rt.update(|s, _| {
        s.app.testing_group = s
            .proxy
            .selected_group
            .clone()
            .or_else(|| Some("自动选择".into()));
    });
    rt.frame(0.016);
    assert!(rt.presented("px-test-shimmer").is_some());
    rt.update(|s, _| {
        s.app.testing_group = None;
    });
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.presented("px-test-shimmer").is_none());

    let (mut rt, _cmd_rx) = make_runtime(Page::Settings);
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.presented("settings-theme-ring").is_some());
    click_key(&mut rt, "theme-浅色", 0.016);
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
    assert!(!rt.animating, "settings theme ring must settle at rest");

    rt.update(|s, _| {
        s.app.app_update = AppUpdateStatus::Checking { manual: true };
    });
    rt.frame(0.016);
    assert!(rt.presented("app-update-shimmer").is_some());

    let (mut rt, _cmd_rx) = make_runtime(Page::Stats);
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.presented("stats-body-split").is_some());
    click_key(&mut rt, "stats-tab-usage", 0.016);
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.presented("stats-body-usage").is_some());
    assert!(!rt.animating, "stats sub-tab switch must settle at rest");

    let (mut rt, _cmd_rx) = make_runtime(Page::Rules);
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
    click_key(&mut rt, "rule-add-open", 0.016);
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.presented("rule-add-form").is_some());
    assert!(!rt.animating, "rule-add-form reveal must settle at rest");

    let (mut rt, _cmd_rx) = make_runtime(Page::Logs);
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.presented("log-growth-stack").is_some());
    rt.update(|s, _| {
        s.app.logs.push_front(meowoo_model::LogEntry {
            id: 99_999,
            timestamp: "18:00:00".into(),
            level: meowoo_model::LogLevel::Info,
            module: "proxy".into(),
            message: "growth stack streaming test".into(),
        });
    });
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.presented("log-99999").is_some());
    assert!(
        !rt.animating,
        "new log row in growth stack must settle at rest"
    );

    let (mut rt, _cmd_rx) = make_runtime(Page::Stats);
    rt.update(|s, _| {
        s.app.stats.tab = StatsTab::Usage;
        s.open_stats_usage_modal();
    });
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.presented("window-stage").is_some());
    assert!(rt.presented("stats-usage-modal").is_some());
    assert!(!rt.animating, "modal + stage blur must settle at rest");
}

#[test]
fn live_scene_polls_apply_each_tick_once_and_stop_at_the_last_sample() {
    let mut ui = UiState::new(AppState::default(), None);
    crate::apply_scene(&mut ui, "overview-5m-live");
    let mut tx = rune::Tx::default();
    for (clock, down, up) in [
        (0.15, 42, 18),
        (0.35, 966_656, 65_536),
        (0.55, 13_002_342, 840_704),
        (0.75, 8, 512),
        (0.95, 134_637_158, 10_328_474),
        (1.15, 655_360, 49_152),
        (1.35, 3_586_130, 319_488),
    ] {
        assert!(!crate::on_poll(&mut ui, clock - 0.001, &mut tx));
        assert!(crate::on_poll(&mut ui, clock, &mut tx));
        assert_eq!((ui.app.current_down_bps, ui.app.current_up_bps), (down, up));
        assert!(!crate::on_poll(&mut ui, clock, &mut tx));
    }
    assert!(ui.scene_rate_ticks.is_empty());
    assert!(!crate::on_poll(&mut ui, 10.0, &mut tx));
    crate::apply_scene(&mut ui, "overview-5m-live");
    crate::apply_scene(&mut ui, "overview-5m");
    assert!(!crate::on_poll(&mut ui, 10.0, &mut tx));
}

#[test]
fn shutdown_preempts_backend_events_and_disconnection_preempts_update_quit() {
    let (mut rt, commands, events) = make_event_runtime(Page::Settings);
    let (control, rx) = mpsc::channel();
    let ui = &mut rt.state;
    ui.window_control_rx = Some(rx);
    ui.app.focus_app_update = true;
    events.send(BackendEvent::RequestAppQuitForUpdate).unwrap();
    drop(events);
    control.send(crate::WindowControl::ShutdownWindow).unwrap();
    let mut tx = rune::Tx::default();
    assert!(crate::on_poll(ui, 0.0, &mut tx));
    assert!(ui.exiting_window_only);
    assert!(!ui.pending_quit_for_update && !ui.backend_disconnected);
    assert!(ui.app.focus_app_update);
    assert!(crate::on_poll(ui, 0.1, &mut tx));
    assert!(ui.pending_quit_for_update && ui.backend_disconnected);
    assert!(ui.app.focus_app_update);
    crate::on_window_quit(ui, &mut tx);
    assert!(commands.try_recv().is_err());
}
