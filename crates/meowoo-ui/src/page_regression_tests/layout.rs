use super::*;

#[test]
fn table_cards_separate_outer_shadow_and_1px_border_from_inner_clipped_content() {
    let sizes = [(960.0, 640.0), (1280.0, 820.0)];
    let themes = [ThemePreference::Light, ThemePreference::Dark];
    let pages: &[(Page, &str, &str)] = &[
        (Page::Connections, "conn-table-card", "conn-table-header"),
        (Page::Rules, "rule-table-card", "rule-table-header"),
        (Page::Dns, "dns-table-card", "dns-table-header"),
        (Page::Logs, "log-table-card", "log-list-scroll"),
    ];

    for theme in themes {
        for size in sizes {
            for &(page, card_key, first_child_key) in pages {
                let mut app = AppState::demo_fixture(theme, false);
                app.page = page;
                let mut ui = UiState::new(app, None);
                if page == Page::Connections {
                    // Also select the last connection row to verify selected fill stays inset.
                    ui.connections.selected_id =
                        ui.app.connections.connections.last().map(|c| c.id.clone());
                }
                let mut rt = Runtime::new(
                    ui,
                    shell::view,
                    size,
                    Env::new(theme == ThemePreference::Dark, 2.0),
                );
                rt.frame(0.0);

                let ([cx, cy, cw, ch], _) = rt
                    .presented(card_key)
                    .unwrap_or_else(|| panic!("{page:?} {theme:?} {size:?}: missing {card_key}"));
                let ([fx, fy, fw, _fh], _) = rt.presented(first_child_key).unwrap_or_else(|| {
                    panic!("{page:?} {theme:?} {size:?}: missing {first_child_key}")
                });

                // Outer card reserves 1px border on all sides via border_layout; inner content
                // starts strictly inside the 1px frame so filled headers/rows never overwrite it.
                assert!(
                    (fx - (cx + 1.0)).abs() <= 0.5,
                    "{page:?} {theme:?} {size:?}: {first_child_key} left ({fx}) must sit 1pt inside {card_key} ({cx})"
                );
                assert!(
                    (fy - (cy + 1.0)).abs() <= 0.5,
                    "{page:?} {theme:?} {size:?}: {first_child_key} top ({fy}) must sit 1pt inside {card_key} ({cy})"
                );
                assert!(
                    ((fx + fw) - (cx + cw - 1.0)).abs() <= 0.5,
                    "{page:?} {theme:?} {size:?}: {first_child_key} right ({}) must sit 1pt inside {card_key} ({})",
                    fx + fw,
                    cx + cw
                );

                // Verify the two-layer structure: card outer -> dedicated inner clip container -> header/scroll.
                let elements = rt.elements();
                let card_idx = elements
                    .iter()
                    .position(|e| e.key.as_deref() == Some(card_key))
                    .expect("card element present");
                let child_el = elements
                    .iter()
                    .find(|e| e.key.as_deref() == Some(first_child_key))
                    .expect("first child element present");
                let inner_idx = child_el.parent.expect("child has inner clip parent");
                assert_ne!(
                    inner_idx, card_idx,
                    "{page:?}: {first_child_key} must live inside inner clip container, not directly under outer {card_key}"
                );
                assert_eq!(
                    elements[inner_idx].parent,
                    Some(card_idx),
                    "{page:?}: inner clip container must be a direct child of outer {card_key}"
                );

                // In Latte light theme, the outer card shell must retain its unclipped outer drop shadow.
                let pose = rt
                    .presented_pose(card_key)
                    .expect("card pose should be present");
                if theme == ThemePreference::Light {
                    assert!(
                        pose.shadows().iter().any(|sh| !sh.inset),
                        "{page:?} {size:?}: Latte {card_key} must keep its outer box_shadow on outer shell"
                    );
                }

                // For Logs, confirm the first log row stays inset horizontally and inside the 1px frame.
                if page == Page::Logs {
                    let ([lx, ly, lw, _lh], _) =
                        rt.presented("log-1").expect("log-1 presented in Logs");
                    assert!(
                        (lx - (cx + 1.0)).abs() <= 0.5
                            && ((lx + lw) - (cx + cw - 1.0)).abs() <= 0.5
                            && ly >= cy + 1.0 - 0.5,
                        "Logs {theme:?} {size:?}: log-1 [{lx}, {ly}, {lw}] must remain inside 1pt card frame [{cx}, {cy}, {cw}, {ch}]"
                    );
                }

                // For Connections, verify the scroll viewport ends 1pt above the card bottom and
                // the selected last row stays strictly inside the 1px border frame.
                if page == Page::Connections {
                    let ([_sx, sy, _sw, sh], _) = rt
                        .presented("conn-list-scroll")
                        .expect("conn-list-scroll presented");
                    assert!(
                        ((sy + sh) - (cy + ch - 1.0)).abs() <= 0.5,
                        "{page:?} {theme:?} {size:?}: conn-list-scroll bottom ({}) must sit 1pt above {card_key} bottom ({})",
                        sy + sh,
                        cy + ch
                    );
                    let last_id = rt
                        .state
                        .app
                        .connections
                        .connections
                        .last()
                        .expect("demo connections non-empty")
                        .id
                        .clone();
                    let last_key = format!("conn-{last_id}");
                    let ([lx, ly, lw, lh], _) = rt
                        .presented(&last_key)
                        .unwrap_or_else(|| panic!("missing {last_key}"));
                    assert!(
                        (lx - (cx + 1.0)).abs() <= 0.5
                            && ((lx + lw) - (cx + cw - 1.0)).abs() <= 0.5
                            && ly + lh <= cy + ch - 1.0 + 0.5,
                        "{page:?} {theme:?} {size:?}: selected last row [{lx}, {ly}, {lw}, {lh}] must remain inside 1pt frame of {card_key} [{cx}, {cy}, {cw}, {ch}]"
                    );
                }
            }
        }
    }
}

#[test]
fn scrollable_lists_mount_bounded_clip_fade_viewports_and_stay_interactive() {
    for (page, page_key, scroll_key, first_row_key) in [
        (
            Page::Connections,
            "page-Connections",
            "conn-list-scroll",
            "conn-c2",
        ),
        (Page::Logs, "page-Logs", "log-list-scroll", "log-1"),
        (Page::Rules, "page-Rules", "rule-list-scroll", "rule-0"),
    ] {
        for size in [(1280.0, 820.0), (960.0, 640.0)] {
            let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
            app.page = page;
            // Expand lists so wheel scrolling actually exercises overflow across all three pages.
            if page == Page::Connections {
                let template = app.connections.connections[0].clone();
                for idx in 0..24 {
                    let mut extra = template.clone();
                    extra.id = format!("extra-conn-{idx}");
                    app.connections.connections.push(extra);
                }
            } else if page == Page::Logs {
                let template = app.logs[0].clone();
                for idx in 100..135 {
                    let mut extra = template.clone();
                    extra.id = idx;
                    app.logs.push_back(extra);
                }
            }
            let mut ui = UiState::new(app, None);
            ui.rules.add_open = page == Page::Rules && size == (960.0, 640.0);

            let mut rt = Runtime::new(ui, shell::view, size, Env::new(true, 2.0));
            rt.frame(0.0);

            // Page root fits strictly within the viewport with zero outer scroll overflow
            // (preventing nested vertical scroll trapping in Rune).
            let ([_px, py, _pw, ph], _) = rt
                .presented(page_key)
                .unwrap_or_else(|| panic!("{page:?} at {size:?}: missing {page_key}"));
            assert!(
                py + ph <= size.1 + 1.0,
                "{page:?} at {size:?}: {page_key} overflowed viewport (bottom={}, viewport_h={})",
                py + ph,
                size.1
            );

            let ([sx, sy, sw, sh], _) = rt
                .presented(scroll_key)
                .unwrap_or_else(|| panic!("{page:?} at {size:?}: missing {scroll_key}"));
            assert!(
                sw > 400.0 && sh >= 120.0 && sy + sh <= size.1 + 1.0,
                "{page:?} at {size:?}: {scroll_key} out of bounds rect=[{sx}, {sy}, {sw}, {sh}]"
            );
            let before_y = rt
                .presented(first_row_key)
                .unwrap_or_else(|| panic!("{page:?} at {size:?}: missing {first_row_key}"))
                .0[1];
            assert!(
                !rt.animating,
                "{page:?} at {size:?}: static list must settle with zero idle animation"
            );

            rt.wheel(sx + sw * 0.5, sy + sh * 0.5, -180.0);
            for _ in 0..45 {
                rt.frame(1.0 / 60.0);
            }
            let after_y = rt
                .presented(first_row_key)
                .map(|(r, _)| r[1])
                .unwrap_or(-1000.0);
            assert!(
                after_y < before_y - 20.0,
                "{page:?} at {size:?}: wheel scroll did not advance {scroll_key} (before_y={before_y}, after_y={after_y})"
            );

            rt.update(|s, _| match page {
                Page::Connections => s.connections.search.replace_text("__no_match_xyz__"),
                Page::Logs => s.logs.search.replace_text("__no_match_xyz__"),
                Page::Rules => s.rules.search.replace_text("__no_match_xyz__"),
                _ => {}
            });
            rt.frame(1.0 / 60.0);
            if page == Page::Rules {
                assert!(
                    rt.find("rule-empty-state").is_some(),
                    "Rules page must show rule-empty-state when filter matches 0 rows"
                );
            }
        }
    }

    let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
    app.page = Page::Connections;
    let mut ui = UiState::new(app, None);
    ui.connections.selected_id = Some("c2".into());
    let mut drawer_rt = Runtime::new(ui, shell::view, (960.0, 640.0), Env::new(true, 2.0));
    drawer_rt.frame(0.0);
    assert!(
        drawer_rt.find("drawer-body-scroll").is_some(),
        "conn-drawer must mount drawer-body-scroll"
    );
}

#[test]
fn all_pages_cards_hold_bounds_and_stretch_invariants_at_960x640() {
    let size = (960.0, 640.0);
    let max_right = size.0 - 24.0 + 0.5;
    let max_bottom = size.1 - 24.0 + 0.5;

    for theme in [ThemePreference::Dark, ThemePreference::Light] {
        let dark = theme == ThemePreference::Dark;

        for page in Page::ALL {
            match page {
                Page::Overview => {
                    for empty_connections in [false, true] {
                        let label = format!("overview-{theme:?}-emptyconn-{empty_connections}");
                        let mut app = AppState::demo_fixture(theme, false);
                        app.page = Page::Overview;
                        if empty_connections {
                            app.connections.connections.clear();
                            app.stats.split_by_range.clear();
                        }
                        let mut rt = Runtime::new(
                            UiState::new(app, None),
                            shell::view,
                            size,
                            Env::new(dark, 2.0),
                        );
                        rt.frame(0.0);

                        let (traffic, _) =
                            assert_card_bounds_invariant(&rt, "ov-traffic-card", &label);
                        let (exit, _) = assert_card_bounds_invariant(&rt, "ov-exit-card", &label);
                        let (usage, _) = assert_card_bounds_invariant(&rt, "ov-usage-card", &label);
                        let (hosts, _) =
                            assert_card_bounds_invariant(&rt, "ov-top-hosts-card", &label);
                        let (hits, _) =
                            assert_card_bounds_invariant(&rt, "ov-rule-hits-card", &label);
                        for (k, r) in [
                            ("ov-traffic-card", traffic),
                            ("ov-exit-card", exit),
                            ("ov-usage-card", usage),
                            ("ov-top-hosts-card", hosts),
                            ("ov-rule-hits-card", hits),
                        ] {
                            assert!(
                                r[0] + r[2] <= max_right,
                                "{label}: {k} right ({}) exceeds 960pt content margin ({max_right})",
                                r[0] + r[2]
                            );
                        }
                        assert!(
                            (exit[3] - usage[3]).abs() <= 0.5,
                            "{label}: overview Row 2 cards must remain equal height (exit={}, usage={})",
                            exit[3],
                            usage[3]
                        );
                        assert!(
                            (hosts[3] - hits[3]).abs() <= 0.5,
                            "{label}: overview Row 3 cards must remain equal height (hosts={}, hits={})",
                            hosts[3],
                            hits[3]
                        );
                    }
                }
                Page::Proxies => {
                    let label = format!("proxies-{theme:?}-960x640");
                    let mut app = AppState::demo_fixture(theme, false);
                    app.page = Page::Proxies;
                    let mut rt = Runtime::new(
                        UiState::new(app, None),
                        shell::view,
                        size,
                        Env::new(dark, 2.0),
                    );
                    rt.frame(0.0);
                    let (groups, _) = assert_card_bounds_invariant(&rt, "px-groups-card", &label);
                    assert!(groups[0] + groups[2] <= max_right);
                }
                Page::Connections => {
                    let label = format!("connections-{theme:?}-960x640");
                    let mut app = AppState::demo_fixture(theme, false);
                    app.page = Page::Connections;
                    let sample = app.connections.connections[0].clone();
                    for i in 0..35 {
                        let mut c = sample.clone();
                        c.id = format!("extra-{i}");
                        app.connections.connections.push(c);
                    }
                    let mut rt = Runtime::new(
                        UiState::new(app, None),
                        shell::view,
                        size,
                        Env::new(dark, 2.0),
                    );
                    rt.frame(0.0);
                    let (table, inner) =
                        assert_card_bounds_invariant(&rt, "conn-table-card", &label);
                    assert!(table[0] + table[2] <= max_right);
                    assert!(
                        table[1] + table[3] <= max_bottom,
                        "{label}: conn-table-card bottom ({}) must stay bounded inside 640pt window",
                        table[1] + table[3]
                    );
                    let ([sx, sy, sw, sh], _) = rt
                        .presented("conn-list-scroll")
                        .expect("conn-list-scroll presented");
                    assert!(sh > 150.0, "{label}: conn-list-scroll collapsed to {sh}");
                    assert!(
                        ((sy + sh) - (inner[1] + inner[3])).abs() <= 0.5,
                        "{label}: conn-list-scroll bottom ({}) must align with inner bottom ({})",
                        sy + sh,
                        inner[1] + inner[3]
                    );
                    let first_before = rt.presented("conn-c1").expect("conn-c1 before scroll").0[1];
                    rt.wheel(sx + sw * 0.5, sy + sh * 0.5, -240.0);
                    rt.frame(0.05);
                    let first_after = rt.presented("conn-c1").expect("conn-c1 after scroll").0[1];
                    assert!(
                        first_after < first_before - 10.0,
                        "{label}: conn-list-scroll failed to scroll (before={first_before}, after={first_after})"
                    );
                }
                Page::Stats => {
                    let split_label = format!("stats-split-{theme:?}-960x640");
                    let mut app = AppState::demo_fixture(theme, false);
                    app.page = Page::Stats;
                    app.stats.tab = StatsTab::Split;
                    let mut rt = Runtime::new(
                        UiState::new(app, None),
                        shell::view,
                        size,
                        Env::new(dark, 2.0),
                    );
                    rt.frame(0.0);

                    let kpi_keys = [
                        "stats-kpi-total",
                        "stats-kpi-proxy",
                        "stats-kpi-direct",
                        "stats-kpi-unclassified",
                    ];
                    let mut first_kpi_h: Option<f32> = None;
                    for key in kpi_keys {
                        let (rect, _) = assert_card_bounds_invariant(&rt, key, &split_label);
                        assert!(
                            rect[0] + rect[2] <= max_right,
                            "{split_label}: {key} right ({}) exceeds 960pt content margin ({max_right})",
                            rect[0] + rect[2]
                        );
                        if let Some(h0) = first_kpi_h {
                            assert!(
                                (rect[3] - h0).abs() <= 0.5,
                                "{split_label}: KPI card '{key}' height ({}) != {h0}",
                                rect[3]
                            );
                        } else {
                            first_kpi_h = Some(rect[3]);
                        }
                    }
                    let (bar, _) =
                        assert_card_bounds_invariant(&rt, "stats-split-bar-card", &split_label);
                    let (donut, _) =
                        assert_card_bounds_invariant(&rt, "stats-split-donut-card", &split_label);
                    let (rank, _) =
                        assert_card_bounds_invariant(&rt, "stats-split-rank-card", &split_label);
                    for (k, r) in [
                        ("stats-split-bar-card", bar),
                        ("stats-split-donut-card", donut),
                        ("stats-split-rank-card", rank),
                    ] {
                        assert!(
                            r[0] + r[2] <= max_right,
                            "{split_label}: {k} right ({}) exceeds 960pt content margin ({max_right})",
                            r[0] + r[2]
                        );
                    }
                    assert!(
                        (bar[3] - donut[3]).abs() <= 0.5,
                        "{split_label}: stats charts row cards must remain equal height (bar={}, donut={})",
                        bar[3],
                        donut[3]
                    );

                    let usage_label = format!("stats-usage-{theme:?}-960x640");
                    let mut usage_app = AppState::demo_fixture(theme, false);
                    usage_app.page = Page::Stats;
                    usage_app.stats.tab = StatsTab::Usage;
                    let mut usage_rt = Runtime::new(
                        UiState::new(usage_app, None),
                        shell::view,
                        size,
                        Env::new(dark, 2.0),
                    );
                    usage_rt.frame(0.0);
                    for key in [
                        "stats-usage-hero-card",
                        "stats-usage-curve-card",
                        "stats-usage-breakdown-card",
                    ] {
                        let (rect, _) = assert_card_bounds_invariant(&usage_rt, key, &usage_label);
                        assert!(
                            rect[0] + rect[2] <= max_right,
                            "{usage_label}: {key} right ({}) exceeds 960pt content margin ({max_right})",
                            rect[0] + rect[2]
                        );
                    }
                }
                Page::Rules => {
                    let label = format!("rules-{theme:?}-960x640");
                    let mut app = AppState::demo_fixture(theme, false);
                    app.page = Page::Rules;
                    let prov_keys: Vec<String> = app
                        .rule_providers
                        .providers
                        .keys()
                        .map(|name| format!("rp-card-{name}"))
                        .collect();
                    let mut ui = UiState::new(app, None);
                    ui.rules.add_open = true;
                    let mut rt = Runtime::new(ui, shell::view, size, Env::new(dark, 2.0));
                    rt.frame(0.0);

                    let mut first_prov_h: Option<f32> = None;
                    for key in &prov_keys {
                        let (rect, _) = assert_card_bounds_invariant(&rt, key, &label);
                        assert!(rect[0] + rect[2] <= max_right);
                        if let Some(h0) = first_prov_h {
                            assert!(
                                (rect[3] - h0).abs() <= 0.5,
                                "{label}: rule provider card '{key}' height ({}) != {h0}",
                                rect[3]
                            );
                        } else {
                            first_prov_h = Some(rect[3]);
                        }
                    }
                    let (form, _) = assert_card_bounds_invariant(&rt, "rule-add-form", &label);
                    assert!(form[0] + form[2] <= max_right);

                    let (table, inner) =
                        assert_card_bounds_invariant(&rt, "rule-table-card", &label);
                    assert!(table[0] + table[2] <= max_right);
                    assert!(table[1] + table[3] <= max_bottom);
                    let ([_, sy, _, sh], _) = rt
                        .presented("rule-list-scroll")
                        .expect("rule-list-scroll presented");
                    assert!(sh > 100.0, "{label}: rule-list-scroll collapsed to {sh}");
                    assert!(((sy + sh) - (inner[1] + inner[3])).abs() <= 0.5);
                }
                Page::Dns => {
                    let label = format!("dns-{theme:?}-960x640");
                    let mut app = AppState::demo_fixture(theme, false);
                    app.page = Page::Dns;
                    let mut rt = Runtime::new(
                        UiState::new(app, None),
                        shell::view,
                        size,
                        Env::new(dark, 2.0),
                    );
                    rt.frame(0.0);
                    let (query, _) = assert_card_bounds_invariant(&rt, "dns-query-card", &label);
                    let (cache, _) = assert_card_bounds_invariant(&rt, "dns-cache-card", &label);
                    let (table, _) = assert_card_bounds_invariant(&rt, "dns-table-card", &label);
                    for rect in [query, cache, table] {
                        assert!(rect[0] + rect[2] <= max_right);
                    }
                    assert!(
                        (query[3] - cache[3]).abs() <= 0.5,
                        "{label}: dns top cards must stay equal height (query={}, cache={})",
                        query[3],
                        cache[3]
                    );
                }
                Page::Logs => {
                    let label = format!("logs-{theme:?}-960x640");
                    let mut app = AppState::demo_fixture(theme, false);
                    app.page = Page::Logs;
                    let mut rt = Runtime::new(
                        UiState::new(app, None),
                        shell::view,
                        size,
                        Env::new(dark, 2.0),
                    );
                    rt.frame(0.0);
                    let (table, inner) =
                        assert_card_bounds_invariant(&rt, "log-table-card", &label);
                    assert!(table[0] + table[2] <= max_right);
                    assert!(table[1] + table[3] <= max_bottom);
                    let ([_, sy, _, sh], _) = rt
                        .presented("log-list-scroll")
                        .expect("log-list-scroll presented");
                    assert!(sh > 150.0 && ((sy + sh) - (inner[1] + inner[3])).abs() <= 0.5);
                }
                Page::Settings => {
                    let label = format!("settings-{theme:?}-960x640");
                    let mut app = AppState::demo_fixture(theme, false);
                    app.page = Page::Settings;
                    app.core_status = CoreStatus::GaveUp {
                        reason: "mock crash limit reached".into(),
                    };
                    let mut ui = UiState::new(app, None);
                    ui.subscriptions.add_open = true;
                    let mut rt = Runtime::new(ui, shell::view, size, Env::new(dark, 2.0));
                    rt.frame(0.0);
                    assert!(
                        rt.find("set-core-card").is_none(),
                        "{label}: set-core-card must remain merged into set-app-update-card"
                    );
                    for key in [
                        "set-appearance-card",
                        "set-subscriptions-card",
                        "set-network-card",
                        "set-dns-card",
                        "set-app-update-card",
                        "set-general-card",
                        "set-core-gaveup-card",
                    ] {
                        let (rect, _) = assert_card_bounds_invariant(&rt, key, &label);
                        assert!(
                            rect[0] + rect[2] <= max_right,
                            "{label}: {key} right ({}) exceeds 960pt content margin ({max_right})",
                            rect[0] + rect[2]
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn page_shortcuts_follow_sidebar_order_and_keep_aliases() {
    let (mut rt, _commands) = make_runtime(Page::Settings);
    for (key, page) in [
        ('1', Page::Overview),
        ('2', Page::Proxies),
        ('3', Page::Connections),
        ('4', Page::Stats),
        ('5', Page::Rules),
        ('6', Page::Dns),
        ('7', Page::Logs),
        ('8', Page::Settings),
        ('o', Page::Overview),
        (',', Page::Settings),
    ] {
        rt.update(|s, tx| {
            let event = KeyEvent {
                key: Key::Command(key),
                mods: Mods::default(),
            };
            assert!(on_key(s, &event, tx));
            assert_eq!(s.app.page, page);
        });
    }
}

#[test]
fn icon_only_buttons_expose_button_role_and_descriptive_labels() {
    let assert_icon_btn = |rt: &Runtime<UiState>, key: &str| {
        let info = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(key))
            .unwrap_or_else(|| panic!("expected icon button '{key}' to be mounted"));
        assert_eq!(
            info.role, "button",
            "icon button '{key}' must set role(\"button\")"
        );
        assert!(
            info.label.as_deref().is_some_and(|l| !l.trim().is_empty()),
            "icon button '{key}' must set a non-empty descriptive label, got {:?}",
            info.label
        );
    };

    let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
    app.page = Page::Overview;
    app.toast = Some(ToastNotice::new(ToastLevel::Info, "测试通知", None, None));
    let mut rt = Runtime::new(
        UiState::new(app, None),
        shell::view,
        (1280.0, 820.0),
        Env::new(true, 2.0),
    );
    rt.frame(0.0);
    assert_icon_btn(&rt, "tb-theme");
    assert_icon_btn(&rt, "toast-close");

    rt.update(|s, _| {
        s.app.sysproxy_takeover = Some(SystemProxyTakeoverPrompt {
            endpoint: "127.0.0.1:7890".into(),
            our_port: 17890,
            kind: SystemProxyConflictKind::ActiveLocalProxy,
        });
    });
    rt.frame(0.05);
    assert_icon_btn(&rt, "sysproxy-takeover-close");

    let mut conn_app = AppState::demo_fixture(ThemePreference::Dark, false);
    conn_app.page = Page::Connections;
    let first_conn_id = conn_app.connections.connections[0].id.clone();
    let mut conn_ui = UiState::new(conn_app, None);
    conn_ui.connections.selected_id = Some(first_conn_id.clone());
    let mut conn_rt = Runtime::new(conn_ui, shell::view, (1280.0, 820.0), Env::new(true, 2.0));
    conn_rt.frame(0.0);
    assert_icon_btn(&conn_rt, &format!("conn-x-{first_conn_id}"));
    assert_icon_btn(&conn_rt, "drawer-close");

    let mut rule_app = AppState::demo_fixture(ThemePreference::Dark, false);
    rule_app.page = Page::Rules;
    let first_prov = rule_app
        .rule_providers
        .providers
        .keys()
        .next()
        .cloned()
        .expect("provider exists");
    let mut rule_rt = Runtime::new(
        UiState::new(rule_app, None),
        shell::view,
        (1280.0, 820.0),
        Env::new(true, 2.0),
    );
    rule_rt.frame(0.0);
    assert_icon_btn(&rule_rt, &format!("rp-ref-{first_prov}"));
    assert_icon_btn(&rule_rt, "rule-up-0");

    let mut stats_app = AppState::demo_fixture(ThemePreference::Dark, false);
    stats_app.page = Page::Stats;
    stats_app.stats.tab = StatsTab::Usage;
    let mut stats_ui = UiState::new(stats_app, None);
    stats_ui.open_stats_usage_modal();
    let mut stats_rt = Runtime::new(stats_ui, shell::view, (1280.0, 820.0), Env::new(true, 2.0));
    stats_rt.frame(0.0);
    assert_icon_btn(&stats_rt, "stats-modal-close");

    let mb_app = AppState::demo_fixture(ThemePreference::Dark, false);
    let (mb_rt, _) = make_menubar_preview_runtime(mb_app, (340.0, 820.0), true);
    assert_icon_btn(&mb_rt, "mb-open-win");
    assert_icon_btn(&mb_rt, "mb-open-settings");
}

#[test]
fn sidebar_and_open_menu_track_same_version_changing_update_action() {
    let (mut main, main_commands) = make_runtime(Page::Overview);
    let (mut menu, menu_commands) =
        make_menubar_preview_runtime(main.state.app.clone(), (340.0, 820.0), true);
    let url = "https://example.org/releases/v0.3.0";
    let ready = AppUpdateStatus::ReadyToRestart {
        version: "0.3.0".into(),
        release_url: url.into(),
        notes: None,
    };
    let manual = AppUpdateStatus::ManualDownloadRequired {
        version: "0.3.0".into(),
        release_url: url.into(),
        reason: ManualUpdateReason::ReadOnlyDirectory,
        notes: None,
    };
    for (time, status, pill, title, hint) in [
        (0.1, ready, "v0.3.0 更新就绪", "重启更新 v0.3.0", "已就绪"),
        (
            0.6,
            manual,
            "发现新版本 v0.3.0",
            "下载新版本 v0.3.0",
            "前往下载",
        ),
    ] {
        for rt in [&mut main, &mut menu] {
            rt.update(|s, _| s.app.app_update = status.clone());
            rt.frame(time);
        }
        assert_eq!(texts_under_key(&main, "sb-app-update-pill"), [pill]);
        assert_eq!(texts_under_key(&menu, "mb-app-update"), [title, hint]);
    }
    click_key(&mut main, "sb-app-update-pill", 1.1);
    assert_eq!(main.state.app.page, Page::Settings);
    assert!(main_commands.try_recv().is_err());
    click_key(&mut menu, "mb-app-update", 1.1);
    assert_eq!(
        menu_commands.try_iter().collect::<Vec<_>>(),
        [UiCommand::OpenAppReleasePage(url.into())]
    );
}
