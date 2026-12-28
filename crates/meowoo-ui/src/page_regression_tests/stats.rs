use super::*;

#[test]
fn stats_demo_keeps_live_connection_counts_across_ranges_and_rankings() {
    for (scene, dark) in [("stats", true), ("stats-light", false)] {
        let mut state = UiState::new(AppState::default(), None);
        let (_, init) = crate::SCENES
            .iter()
            .find(|(name, _)| *name == scene)
            .expect("stats scene");
        init(&mut state);
        let mut rt = Runtime::new(state, shell::view, (1280.0, 1100.0), Env::new(dark, 2.0));
        rt.frame(0.0);
        let assert_counts = |rt: &Runtime<UiState>, expected: &str| {
            assert_eq!(
                texts_under_key(rt, "stats-active-connections"),
                [expected, "不随日期变化 · 历史新建与拦截次数未记录"],
                "{scene}"
            );
        };
        let initial = "当前活跃连接 7 条 · 其中拦截标记 0 条";
        assert_counts(&rt, initial);
        let mut time = 0.0;
        for (range, dim) in [
            (StatsRange::Today, StatsRankDimension::Rule),
            (StatsRange::Days30, StatsRankDimension::Node),
            (StatsRange::Days90, StatsRankDimension::Domain),
            (StatsRange::Days7, StatsRankDimension::App),
        ] {
            for key in [
                format!("stats-range-{}", range.slug()),
                format!("stats-rank-{}", dim.slug()),
                "stats-rank-live".into(),
                "stats-rank-history".into(),
            ] {
                time += 0.2;
                click_key(&mut rt, &key, time);
                let stats = &rt.state.app.stats;
                assert_eq!(stats.range, range);
                if key == "stats-rank-history" {
                    assert!(!stats.rank_live);
                } else if key.starts_with("stats-rank-") {
                    assert_eq!(stats.rank_dim, dim);
                    assert_eq!(stats.rank_live, key == "stats-rank-live");
                }
                assert_counts(&rt, initial);
            }
        }
        rt.update(|s, _| {
            s.app.connections.connections.push(ConnectionEntry {
                chains: vec!["REJECT-DROP".into()],
                ..Default::default()
            })
        });
        rt.frame(time + 0.2);
        assert_counts(&rt, "当前活跃连接 8 条 · 其中拦截标记 1 条");
        click_key(&mut rt, "stats-rank-live", time + 0.4);
        assert_counts(&rt, "当前活跃连接 8 条 · 其中拦截标记 1 条");
    }
}

#[test]
fn stats_split_keeps_sampled_totals_after_close_and_marks_live_domain_scope() {
    use meowoo_model::{
        CivilDate, ConnectionEntry, ConnectionsSnapshot, OutboundMode, TrafficLedger,
        TrafficSampler, WeightedConnectionSampleOutcome,
    };
    let (mut rt, _) = make_runtime(Page::Stats);
    let ts = CivilDate::try_new(2026, 12, 25).unwrap().start_local_secs() as u64 - 8 * 3600 + 60;
    let mut conn = ConnectionEntry {
        id: "open".into(),
        chains: vec!["DIRECT".into()],
        download: 2 * 1024 * 1024,
        ..Default::default()
    };
    conn.metadata.process = "LocalBrowser".into();
    conn.metadata.host = "active.example".into();
    let snap = ConnectionsSnapshot {
        download_total: conn.download,
        connections: vec![
            conn,
            ConnectionEntry {
                id: "block".into(),
                chains: vec!["REJECT".into()],
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let mut sampler = TrafficSampler::new();
    let WeightedConnectionSampleOutcome::Complete(sample) =
        sampler.sample_connections_weighted(&snap, OutboundMode::Rule, None)
    else {
        panic!("sample should be attributable");
    };
    let mut ledger = TrafficLedger::default();
    ledger.record_sample(ts, sample, None, 1, Default::default(), 8 * 3600);
    rt.update(|s, _| {
        s.app.stats.split_by_range.clear();
        s.app.traffic_accounting =
            ledger.summarize_with_local_time(ts, &s.app.settings, |_| 8 * 3600);
        s.app.connections = snap;
    });
    rt.frame(0.1);
    assert!(
        texts_under_key(&rt, "stats-retention-note")
            .join("")
            .contains("UTC+08:00")
    );
    assert!(texts_under_key(&rt, "stats-split-bar-chart").contains(&"12/25".to_owned()));
    let active = texts_under_key(&rt, "stats-active-connections").join("");
    assert!(active.contains("当前活跃连接 2 条") && active.contains("拦截标记 1 条"));
    assert!(active.contains("未记录"));
    click_key(&mut rt, "stats-rank-domain", 0.2);
    let title = texts_under_key(&rt, "stats-rank-scope").join("");
    assert!(title.contains("域名仅实时显示"));
    click_key(&mut rt, "stats-range-30d", 0.3);
    assert_eq!(texts_under_key(&rt, "stats-rank-scope").join(""), title);
    assert_eq!(
        texts_under_key(&rt, "stats-active-connections").join(""),
        active
    );
    assert!(texts_under_key(&rt, "stats-split-rank-card").contains(&"active.example".to_owned()));
    let total = texts_under_key(&rt, "stats-kpi-total");
    assert!(!total.join("").contains("新建"));
    rt.update(|s, _| s.app.connections.connections.clear());
    rt.frame(0.4);
    assert_eq!(texts_under_key(&rt, "stats-kpi-total"), total);
    assert!(
        texts_under_key(&rt, "stats-rank-empty")
            .join("")
            .contains("没有活跃连接")
    );
    assert!(
        !texts_under_key(&rt, "stats-split-rank-card")
            .join("")
            .contains("前 0 项")
    );
    click_key(&mut rt, "stats-rank-history", 0.5);
    assert!(texts_under_key(&rt, "stats-rank-row-0").contains(&"LocalBrowser".to_owned()));
    assert!(
        texts_under_key(&rt, "stats-rank-scope")
            .join("")
            .contains("采样覆盖 1 个本地日")
    );
    assert!(
        !texts_under_key(&rt, "stats-rank-row-0")
            .join("")
            .contains("连接")
    );
}

#[test]
fn stats_domain_consent_is_explicit_and_follows_confirmed_ledger_state() {
    let (mut rt, commands) = make_runtime(Page::Stats);
    click_key(&mut rt, "stats-rank-domain", 0.1);
    assert!(
        texts_under_key(&rt, "stats-domain-history")
            .join("")
            .contains("开启域名历史")
    );
    click_key(&mut rt, "stats-domain-history", 0.2);
    assert!(
        commands
            .try_iter()
            .any(|c| c == UiCommand::SetDomainHistory(true))
    );
    assert!(!rt.state.app.traffic_accounting.domain_history_enabled);
    rt.update(|s, _| s.app.traffic_accounting.domain_history_enabled = true);
    rt.frame(0.3);
    assert!(
        texts_under_key(&rt, "stats-domain-history")
            .join("")
            .contains("关闭并清空")
    );
    click_key(&mut rt, "stats-rank-live", 0.4);
    click_key(&mut rt, "stats-rank-history", 0.5);
    assert_eq!(rt.state.app.stats.rank_dim, StatsRankDimension::Domain);
    click_key(&mut rt, "stats-domain-history", 0.6);
    assert!(
        commands
            .try_iter()
            .any(|c| c == UiCommand::SetDomainHistory(false))
    );
}

#[test]
fn stats_domain_rank_admits_a_late_large_host_and_marks_only_truncated_history() {
    use meowoo_model::{
        SECS_PER_DAY, TrafficLedger, TrafficSampler, WeightedConnectionSampleOutcome,
    };

    let now = 20_000 * SECS_PER_DAY;
    let snap = ConnectionsSnapshot {
        download_total: 10_064,
        connections: (0..=64)
            .map(|i| ConnectionEntry {
                id: format!("{i:02}"),
                metadata: ConnectionMetadata {
                    host: format!("site{i}.example"),
                    process: "Browser".into(),
                    ..Default::default()
                },
                chains: vec!["DIRECT".into()],
                download: if i == 64 { 10_000 } else { 1 },
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    };
    let mut ledger = TrafficLedger::default();
    ledger.set_domain_history(true);
    let WeightedConnectionSampleOutcome::Complete(sample) =
        TrafficSampler::new().sample_with_history(&snap, OutboundMode::Rule, None, true)
    else {
        panic!("unexpected fallback");
    };
    ledger.record_sample(now, sample, None, 1, Default::default(), 0);
    let summary = ledger.summarize(now + SECS_PER_DAY, &[], None);
    let ranks = &summary.sampled_rankings[&StatsRange::Days7];
    assert_eq!(ranks.domains.sampled_bytes, 10_063);
    assert_eq!(ranks.domains.items[0].bytes, 10_000);
    assert_eq!(ranks.apps.sampled_bytes, 10_064);
    assert_eq!(summary.last_7d.direct_down, 10_064);
    let (mut rt, _) = make_runtime(Page::Stats);
    rt.update(|s, _| {
        s.app.stats.split_by_range.clear();
        s.app.stats.range = StatsRange::Days7;
        s.app.traffic_accounting = summary;
    });
    rt.frame(0.1);
    let scope = |rt: &Runtime<UiState>| texts_under_key(rt, "stats-rank-scope").join("");
    assert!(!scope(&rt).contains("截断"));
    click_key(&mut rt, "stats-rank-domain", 0.2);
    assert!(texts_under_key(&rt, "stats-rank-row-0").contains(&"site64.example".to_owned()));
    assert!(scope(&rt).contains("每日最多 64 项，排行已截断"));
    click_key(&mut rt, "stats-range-today", 0.3);
    assert!(!scope(&rt).contains("截断"));
    click_key(&mut rt, "stats-range-7d", 0.4);
    click_key(&mut rt, "stats-rank-live", 0.5);
    assert!(!scope(&rt).contains("截断"));
}

#[test]
fn stats_dense_ranges_group_equal_local_day_spans_and_label_each_start() {
    use meowoo_model::{CivilDate, TrafficLedger, TrafficSplitBytes};
    let (mut rt, _) = make_runtime(Page::Stats);
    let mut ledger = TrafficLedger::default();
    let local = 8 * 3600;
    let first = CivilDate::try_new(2026, 12, 2).unwrap().start_local_secs() as u64 - local + 60;
    for day in [0, 1, 2, 3, 4, 5, 6, 7, 29] {
        ledger.record_delta(
            first + day * 86400,
            TrafficSplitBytes {
                direct_up: 2,
                proxy_down: 1,
                ..Default::default()
            },
            None,
        );
    }
    rt.update(|s, _| {
        s.app.stats.split_by_range.clear();
        s.app.traffic_accounting =
            ledger.summarize_with_local_time(first + 29 * 86400, &s.app.settings, |_| local as i32);
    });
    rt.frame(0.1);
    click_key(&mut rt, "stats-range-30d", 0.2);
    let period = rt.state.app.resolved_split_period();
    assert_eq!(period.total_bytes, 27);
    assert_eq!(
        period
            .buckets
            .iter()
            .map(|b| b.proxy_bytes)
            .collect::<Vec<_>>(),
        [5, 3, 0, 0, 0, 1]
    );
    assert_eq!(period.buckets[0].label, "12/02");
    assert_eq!(period.buckets[5].label, "12/27");
    assert!(
        texts_under_key(&rt, "stats-split-bar-card")
            .join("")
            .contains("每柱 5 天，标首日")
    );
    click_key(&mut rt, "stats-range-90d", 0.3);
    let period = rt.state.app.resolved_split_period();
    assert_eq!(
        period
            .buckets
            .iter()
            .map(|b| b.direct_bytes)
            .collect::<Vec<_>>(),
        [0, 0, 0, 0, 16, 2]
    );
    assert_eq!(period.buckets[4].label, "12/02");
    assert!(
        texts_under_key(&rt, "stats-split-bar-card")
            .join("")
            .contains("每柱 15 天，标首日")
    );
}

#[test]
fn stats_reset_zone_is_validated_pinned_persisted_and_visible_at_month_end() {
    use meowoo_model::{CivilDate, TrafficLedger};
    let (mut rt, commands, events) = make_event_runtime(Page::Stats);
    click_key(&mut rt, "stats-tab-usage", 0.1);
    click_key(&mut rt, "stats-sub-backup-local", 0.2);
    click_key(&mut rt, "stats-usage-settings-btn", 0.3);
    assert!(rt.find("stats-modal-zone-in").is_some());
    assert_eq!(rt.state.stats_modal_zone_edit.text, "+00:00");
    rt.update(|s, _| s.stats_modal_zone_edit.replace_text("+14:15"));
    rt.frame(0.4);
    click_key(&mut rt, "stats-modal-save", 0.5);
    assert!(rt.state.stats_config_modal_open);
    assert!(
        texts_under_key(&rt, "stats-modal-error")
            .join("")
            .contains("时区")
    );
    assert!(commands.try_recv().is_err());
    rt.update(|s, _| {
        s.stats_modal_zone_edit.replace_text("+05:45");
        s.stats_modal_reset_edit.replace_text("31");
    });
    rt.frame(0.6);
    click_key(&mut rt, "stats-modal-save", 0.7);
    rt.update(|s, _| confirm_usage_save(s, &commands, &events, "backup-local", false));
    let saved = rt.state.app.settings.clone();
    let cfg = saved.usage_estimate_for(Some("backup-local"));
    assert_eq!(cfg.reset_offset.to_string(), "UTC+05:45");
    assert_eq!(
        saved
            .usage_estimate_for(Some("nebula"))
            .reset_offset
            .to_string(),
        "UTC+00:00"
    );
    let now = CivilDate::try_new(2026, 2, 28).unwrap().start_local_secs() as u64 - 345 * 60 + 60;
    rt.update(|s, _| {
        s.app.stats.usage_telemetry_by_sub.clear();
        s.app.traffic_accounting = TrafficLedger::default().summarize_with_settings(now, &saved);
    });
    rt.frame(0.8);
    assert!(
        texts_under_key(&rt, "stats-cycle-meta")
            .join("")
            .contains("UTC+05:45")
    );
    assert_eq!(
        texts_under_key(&rt, "stats-curve-today-axis"),
        ["今天 02/28 · 第 1 天"]
    );
    assert_eq!(
        texts_under_key(&rt, "stats-curve-range-axis")[1],
        "下次重置 03/31 · UTC+05:45"
    );
    click_key(&mut rt, "stats-usage-settings-btn", 0.9);
    assert_eq!(rt.state.stats_modal_zone_edit.text, "+05:45");
}

#[test]
fn stats_page_split_tab_ranges_ranks_retention_no_export_and_empty_state() {
    let (mut rt, _cmd_rx) = make_runtime(Page::Overview);

    click_key(&mut rt, "nav-Stats", 0.05);
    assert_eq!(rt.state.app.page, Page::Stats);
    assert!(rt.find("page-Stats").is_some());

    rt.update(|s, _| s.go(Page::Overview));
    rt.frame(0.10);
    rt.update(|s, tx| {
        let handled = on_key(
            s,
            &KeyEvent {
                key: Key::Command('4'),
                mods: Mods::default(),
            },
            tx,
        );
        assert!(handled);
    });
    rt.frame(0.15);
    assert_eq!(rt.state.app.page, Page::Stats);

    for required in [
        "stats-tab-split",
        "stats-tab-usage",
        "stats-retention-note",
        "stats-kpi-total",
        "stats-kpi-proxy",
        "stats-kpi-direct",
        "stats-kpi-unclassified",
        "stats-split-bar-chart",
        "stats-split-donut-chart",
        "stats-donut-proxy",
        "stats-donut-direct",
        "stats-donut-unclassified",
        "stats-split-rank-card",
        "stats-rank-row-0",
    ] {
        assert!(
            rt.find(required).is_some(),
            "expected split-tab element '{required}' to render"
        );
    }

    assert!(rt.find("stats-export").is_none());
    assert!(rt.find("stats-export-btn").is_none());

    for (idx, (key, expected)) in [
        ("stats-range-today", StatsRange::Today),
        ("stats-range-30d", StatsRange::Days30),
        ("stats-range-90d", StatsRange::Days90),
        ("stats-range-7d", StatsRange::Days7),
    ]
    .into_iter()
    .enumerate()
    {
        click_key(&mut rt, key, 0.20 + idx as f64 * 0.05);
        assert_eq!(rt.state.app.stats.range, expected);
        assert!(rt.find("stats-split-bar-chart").is_some());
    }

    rt.wheel(640.0, 420.0, -240.0);
    rt.frame(0.45);
    for (idx, (key, expected)) in [
        ("stats-rank-domain", StatsRankDimension::Domain),
        ("stats-rank-rule", StatsRankDimension::Rule),
        ("stats-rank-node", StatsRankDimension::Node),
        ("stats-rank-app", StatsRankDimension::App),
    ]
    .into_iter()
    .enumerate()
    {
        click_key(&mut rt, key, 0.50 + idx as f64 * 0.05);
        assert_eq!(rt.state.app.stats.rank_dim, expected);
        assert!(rt.find("stats-rank-row-0").is_some());
    }

    rt.update(|s, _| {
        s.app.stats.split_by_range.clear();
        s.app.traffic_accounting = Default::default();
        s.app.connections.connections.clear();
    });
    rt.frame(0.75);
    assert!(rt.find("stats-split-empty").is_some());
    assert!(rt.find("stats-kpi-row").is_none());
}

#[test]
fn stats_page_dark_light_and_sizes_have_no_overflow_clip_or_traffic_light_overlap() {
    for mode in [ThemePreference::Dark, ThemePreference::Light] {
        let is_dark = mode == ThemePreference::Dark;
        for (w, h) in [(1280.0, 820.0), (960.0, 640.0)] {
            let mut app = AppState::demo_fixture(mode, false);
            app.page = Page::Stats;
            let mut rt = Runtime::new(
                UiState::new(app, None),
                shell::view,
                (w, h),
                Env::new(is_dark, 2.0),
            );
            rt.frame(0.0);

            for key in [
                "page-Stats",
                "stats-kpi-total",
                "stats-kpi-unclassified",
                "stats-split-bar-card",
                "stats-split-donut-card",
                "stats-split-rank-card",
            ] {
                let ([x, _y, cw, ch], _) = rt
                    .presented(key)
                    .unwrap_or_else(|| panic!("{mode:?} {w}x{h}: missing {key}"));
                assert!(
                    x >= -0.5 && x + cw <= w + 0.5 && ch > 20.0,
                    "{mode:?} {w}x{h} {key}: invalid bounds [{x}, {cw}, {ch}]"
                );
            }

            rt.update(|s, _| {
                s.app.stats.tab = StatsTab::Usage;
                s.app.stats.selected_subscription_id = Some("backup-local".into());
            });
            rt.frame(0.05);
            for key in [
                "stats-usage-hero-card",
                "stats-usage-curve-card",
                "stats-usage-breakdown-card",
            ] {
                let ([x, _y, cw, ch], _) = rt
                    .presented(key)
                    .unwrap_or_else(|| panic!("{mode:?} {w}x{h}: missing {key}"));
                assert!(
                    x >= -0.5 && x + cw <= w + 0.5 && ch > 40.0,
                    "{mode:?} {w}x{h} {key}: invalid bounds [{x}, {cw}, {ch}]"
                );
            }

            rt.update(|s, _| s.open_stats_usage_modal());
            rt.frame(0.10);
            let ([mx, my, mw, mh], _) = rt
                .presented("stats-usage-modal")
                .unwrap_or_else(|| panic!("{mode:?} {w}x{h}: missing stats-usage-modal"));
            assert!(
                mx >= 0.0 && my >= 46.0 && mx + mw <= w + 0.5 && my + mh <= h + 0.5,
                "{mode:?} {w}x{h}: modal bounds [{mx}, {my}, {mw}, {mh}] overflow or collide with traffic lights"
            );
        }
    }
}

#[test]
fn stats_inactive_subscription_excludes_active_nodes_and_global_history() {
    use meowoo_model::{StatsUsageConfig, TrafficLedger, TrafficSplitBytes};
    let mut app = AppState::default();
    app.page = Page::Stats;
    app.stats.tab = StatsTab::Usage;
    app.settings.active_subscription_id = Some("active".into());
    app.stats.selected_subscription_id = Some("other".into());
    for id in ["active", "other"] {
        app.settings.subscriptions.push(SubscriptionMeta {
            id: id.into(),
            name: id.into(),
            kind: SubscriptionKind::LocalFile,
            ..Default::default()
        });
        *app.settings.usage_estimate_mut(Some(id)) = StatsUsageConfig {
            quota_bytes: Some(1 << 30),
            ..Default::default()
        };
    }
    let mut ledger = TrafficLedger::default();
    ledger.record_delta(
        1_796_390_400,
        TrafficSplitBytes {
            proxy_down: 1 << 29,
            ..Default::default()
        },
        Some("active"),
    );
    app.traffic_accounting = ledger.summarize_with_settings(1_796_390_400, &app.settings);
    app.connections.connections.push(ConnectionEntry {
        chains: vec!["Tokyo".into()],
        download: 1 << 28,
        ..Default::default()
    });
    assert_eq!(app.resolved_active_subscription_usage().used_bytes, 1 << 29);
    assert_eq!(app.resolved_stats_usage().used_bytes, 0);
    assert!(app.resolved_stats_usage().node_breakdown.is_empty());
    let mut runtime = Runtime::new(
        UiState::new(app, None),
        shell::view,
        (1280.0, 820.0),
        Env::new(true, 2.0),
    );
    runtime.frame(0.0);
    assert_eq!(texts_under_key(&runtime, "stats-usage-used-val"), ["0"]);
    ledger.calibrate_subscription("active", 900 * 1024 * 1024, 1_796_390_401);
    runtime.update(|s, _| {
        s.app.traffic_accounting = ledger.summarize_with_settings(1_796_390_401, &s.app.settings);
        let active = s.app.resolved_active_subscription_usage();
        let (threshold, notice) = active
            .take_usage_alert(s.app.settings.usage_estimate_mut(Some("active")))
            .expect("80% on the active plan");
        assert_eq!(threshold, 80);
        s.app.apply_event(BackendEvent::Toast(notice));
    });
    assert!(
        runtime
            .state
            .app
            .toast
            .as_ref()
            .is_some_and(|toast| toast.title.contains("80%"))
    );
    assert_eq!(runtime.state.app.resolved_stats_usage().used_bytes, 0);
}

#[test]
fn stats_today_marker_centers_the_label_and_clamps_at_cycle_edges() {
    for width in [960.0, 1280.0] {
        for day in [1, 4, 17, 31] {
            let mut state =
                UiState::new(AppState::demo_fixture(ThemePreference::Dark, false), None);
            let (_, load) = crate::SCENES
                .iter()
                .find(|(name, _)| *name == "stats-usage-degraded")
                .expect("degraded scene");
            load(&mut state);
            state.app.traffic_accounting.as_of_unix = 1_796_131_200 + (day - 1) * 86_400;
            let mut rt = Runtime::new(state, shell::view, (width, 640.0), Env::new(true, 2.0));
            rt.frame(0.0);
            let ([left, _, chart_width, _], _) =
                rt.presented("stats-usage-projection-chart").expect("chart");
            let ([x, _, label_width, _], _) =
                rt.presented("stats-curve-today-label").expect("today");
            let plot_width = chart_width - 54.0;
            let marker = plot_width * (day - 1) as f32 / 30.0;
            let expected = left + (marker - label_width / 2.0).clamp(0.0, plot_width - label_width);
            assert!(
                (x - expected).abs() < 1.0,
                "day {day} at {width}: x={x}, expected={expected}, label={label_width}"
            );
        }
    }
}

#[test]
fn split_cards_and_donut_share_each_category_with_distinct_units_and_precision() {
    use meowoo_model::format::{format_bytes, format_bytes_parts};
    let (mut rt, _rx) = make_runtime(Page::Stats);
    rt.update(|s, _| {
        let split = s
            .app
            .stats
            .split_by_range
            .get_mut(&s.app.stats.range)
            .unwrap();
        split.total_bytes = 8192;
        split.proxy_bytes = 4096;
        split.direct_bytes = 3072;
        split.unclassified_bytes = 1024;
    });
    rt.frame(0.1);
    for (category, name, bytes, percent) in [
        ("proxy", "代理", 4096, "50.0%"),
        ("direct", "直连", 3072, "37.5%"),
        ("unclassified", "未归类", 1024, "12.5%"),
    ] {
        let (value, unit) = format_bytes_parts(bytes);
        assert_eq!(
            texts_under_key(&rt, &format!("stats-kpi-{category}")),
            [
                format!("{name}流量"),
                value,
                unit.into(),
                format!("占比 {percent}")
            ]
        );
        assert_eq!(
            texts_under_key(&rt, &format!("stats-donut-{category}")),
            [name.to_string(), percent.into(), format_bytes(bytes)]
        );
    }
}

#[test]
fn stats_preview_ranks_do_not_override_recorded_domain_history() {
    use meowoo_model::SplitRankItem;
    let (mut rt, _) = make_runtime(Page::Stats);
    let row = |name: &str| SplitRankItem {
        name: name.into(),
        bytes: 1024,
        ..Default::default()
    };
    rt.update(|s, _| {
        let stats = &mut s.app.stats;
        let preview = stats.split_by_range.entry(stats.range).or_default();
        preview.top_rules = vec![row("PreviewRule")];
        preview.top_domains = vec![row("preview.example")];
        stats.rank_dim = StatsRankDimension::Rule;
        stats.rank_live = false;
        let ledger = &mut s.app.traffic_accounting;
        ledger.domain_history_enabled = true;
        let history = ledger.sampled_rankings.entry(stats.range).or_default();
        history.rules.items = vec![row("RecordedRule")];
        history.domains.items = vec![row("recorded.example")];
        history.truncated = vec![StatsRankDimension::Rule];
    });
    rt.frame(0.1);
    let top = |rt: &Runtime<UiState>| texts_under_key(rt, "stats-rank-row-0");
    let scope = |rt: &Runtime<UiState>| texts_under_key(rt, "stats-rank-scope").join("");
    assert!(top(&rt).iter().any(|name| name == "PreviewRule"));
    assert!(!scope(&rt).contains("截断"));
    click_key(&mut rt, "stats-rank-domain", 0.2);
    assert!(top(&rt).iter().any(|name| name == "recorded.example"));
    assert!(!scope(&rt).contains("截断"));
    rt.update(|s, _| s.app.stats.split_by_range.clear());
    rt.frame(0.3);
    click_key(&mut rt, "stats-rank-rule", 0.4);
    assert!(top(&rt).iter().any(|name| name == "RecordedRule"));
    assert!(scope(&rt).contains("按规则类型汇总"));
    assert!(scope(&rt).contains("排行已截断"));
}
