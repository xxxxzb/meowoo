use super::*;

#[test]
fn subscription_usage_consistency_across_overview_menubar_settings_and_stats() {
    use meowoo_model::format::format_bytes;

    for (sub_id, expect_estimated) in [("nebula", false), ("backup-local", true)] {
        let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
        app.settings.active_subscription_id = Some(sub_id.into());
        app.stats.selected_subscription_id = Some(sub_id.into());

        let expected = app.resolved_active_subscription_usage();
        let expected_quota = expected.quota_bytes.expect("fixture sub has quota");
        let expected_full = format!(
            "{} / {}",
            format_bytes(expected.used_bytes),
            format_bytes(expected_quota)
        );
        let expected_used_gb = format!("{:.1}", expected.used_bytes as f64 / 1_073_741_824.0);

        let mut ov_rt = Runtime::new(
            UiState::new(app.clone(), None),
            shell::view,
            (1280.0, 820.0),
            Env::new(true, 2.0),
        );
        ov_rt.frame(0.0);
        assert_eq!(
            texts_under_key(&ov_rt, "ov-usage-amount"),
            vec![expected_full.clone()],
            "{sub_id}: Overview usage amount must match unified resolver"
        );
        assert_eq!(
            texts_under_key(&ov_rt, "ov-usage-source-badge"),
            vec![if expect_estimated {
                "本地估算"
            } else {
                "机场数据"
            }]
        );

        let mut mb_state = UiState::new(app.popover_snapshot(), None);
        mb_state.menubar_only = true;
        let mut mb_rt = Runtime::new(mb_state, shell::view, (380.0, 620.0), Env::new(true, 2.0));
        mb_rt.frame(0.0);
        let mb_quota_texts = texts_under_key(&mb_rt, "mb-sub-quota");
        assert!(
            mb_quota_texts
                .iter()
                .any(|t| t.contains(&expected_used_gb) && t.contains("200 GB")),
            "{sub_id}: Menubar quota ({mb_quota_texts:?}) must match unified used_bytes ({expected_used_gb} GB / 200 GB)"
        );
        assert_eq!(
            mb_rt.find("mb-sub-est-badge").is_some(),
            expect_estimated,
            "{sub_id}: Menubar estimation badge presence must match LocalEstimate state"
        );

        let mut set_app = app.clone();
        set_app.page = Page::Settings;
        let mut set_rt = Runtime::new(
            UiState::new(set_app, None),
            shell::view,
            (1280.0, 820.0),
            Env::new(true, 2.0),
        );
        set_rt.frame(0.0);
        let usage_key = format!("sub-usage-{sub_id}");
        let est_key = format!("sub-est-{sub_id}");
        assert_eq!(
            texts_under_key(&set_rt, &usage_key),
            vec![expected_full],
            "{sub_id}: Settings subscription row usage must match unified resolver"
        );
        assert_eq!(
            set_rt.find(&est_key).is_some(),
            expect_estimated,
            "{sub_id}: Settings estimation badge presence must match LocalEstimate state"
        );

        let mut st_app = app;
        st_app.page = Page::Stats;
        st_app.stats.tab = meowoo_model::StatsTab::Usage;
        let mut st_rt = Runtime::new(
            UiState::new(st_app, None),
            shell::view,
            (1280.0, 820.0),
            Env::new(true, 2.0),
        );
        st_rt.frame(0.0);
        let st_hero_texts = texts_under_key(&st_rt, "stats-usage-hero-card");
        assert!(
            st_hero_texts.iter().any(|t| t.contains(&expected_used_gb)),
            "{sub_id}: Stats hero card ({st_hero_texts:?}) must display unified used_bytes ({expected_used_gb})"
        );
        assert_eq!(
            texts_under_key(&st_rt, "stats-source-badge"),
            vec![if expect_estimated {
                "本地估算"
            } else {
                "机场数据"
            }]
        );
    }

    // Calibrating `backup-local` on Stats must synchronize identically across all 4 surfaces.
    let (mut rt, _cmd_rx) = make_runtime(Page::Stats);
    rt.update(|s, _| {
        s.app.settings.active_subscription_id = Some("backup-local".into());
        s.app.stats.tab = meowoo_model::StatsTab::Usage;
        s.app.stats.selected_subscription_id = Some("backup-local".into());
        s.stats_calibrate_edit.replace_text("155");
    });
    rt.frame(0.05);
    click_key(&mut rt, "stats-calibrate-btn", 0.10);

    confirm_usage_calibration(&mut rt, "backup-local", 155, 0.11);
    let cal_expected = format!(
        "{} / {}",
        format_bytes(155 * 1_073_741_824),
        format_bytes(200 * 1_073_741_824)
    );
    click_key(&mut rt, "nav-Overview", 0.15);
    assert_eq!(
        texts_under_key(&rt, "ov-usage-amount"),
        vec![cal_expected.clone()]
    );
    click_key(&mut rt, "nav-Settings", 0.20);
    assert_eq!(
        texts_under_key(&rt, "sub-usage-backup-local"),
        vec![cal_expected]
    );
    let mut mb_state = UiState::new(rt.state.app.popover_snapshot(), None);
    mb_state.menubar_only = true;
    let mut mb_rt = Runtime::new(mb_state, shell::view, (380.0, 620.0), Env::new(true, 2.0));
    mb_rt.frame(0.0);
    assert_eq!(
        texts_under_key(&mb_rt, "mb-sub-quota"),
        vec!["155.0 / 200 GB"]
    );
    assert!(mb_rt.find("mb-sub-est-badge").is_some());
}

#[test]
fn stats_usage_sync_failure_degrades_reveals_manual_input_retry_and_matches_all_four_surfaces() {
    use meowoo_model::format::format_bytes;
    use meowoo_model::{
        BackendEvent, DailyWeightedBytes, LedgerCalibrationSource, SubscriptionUsageCalibration,
        SubscriptionUsageConfig, SubscriptionUsageSummary, TrafficAccountingSummary,
    };

    const GIB: u64 = 1_073_741_824;
    const MIB: u64 = 1_048_576;

    let synced_at = 1_796_304_000u64; // 2026-12-03T12:00:00Z
    let now_unix = 1_796_390_400u64; // 2026-12-04T12:00:00Z
    let baseline = 88 * GIB;
    let delta = 2_560 * MIB; // +2.5 GiB post-anchor weighted proxy delta
    let quota = 200 * GIB;

    let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
    app.page = Page::Stats;
    app.stats.tab = StatsTab::Usage;
    app.settings.active_subscription_id = Some("nebula".into());
    app.stats.selected_subscription_id = Some("nebula".into());
    if let Some(sub) = app
        .settings
        .subscriptions
        .iter_mut()
        .find(|s| s.id == "nebula")
    {
        sub.used_bytes = Some(baseline);
        sub.total_bytes = Some(quota);
        sub.userinfo_synced_at_unix = Some(synced_at);
        sub.usage_sync_error = None;
    }
    let sub_summary = SubscriptionUsageSummary {
        subscription_id: "nebula".into(),
        config: SubscriptionUsageConfig {
            enabled: true,
            quota_bytes: Some(quota),
            reset_day: Some(1),
            reset_offset: Default::default(),
        },
        calibration: SubscriptionUsageCalibration {
            baseline_used_bytes: baseline,
            calibrated_at_unix: synced_at,
            delta_since_calibration_bytes: delta,
            cycle_key: Some("2026-12-01".into()),
            source: LedgerCalibrationSource::ProviderHeader,
            post_calibration_daily_weighted: vec![DailyWeightedBytes {
                day_epoch: now_unix / 86_400,
                weighted_bytes: delta,
            }],
        },
        effective_quota_bytes: Some(quota),
        estimated_used_bytes: baseline + delta,
        remaining_bytes: Some(quota - (baseline + delta)),
        usage_ratio: Some((baseline + delta) as f64 / quota as f64),
        avg_daily_proxy_bytes: 5 * GIB,
        estimated_days_remaining: Some(21),
        current_cycle_key: Some("2026-12-01".into()),
        cycle_weighted_proxy_bytes: 12 * GIB,
        cycle_daily_weighted_bytes: vec![DailyWeightedBytes {
            day_epoch: now_unix / 86_400,
            weighted_bytes: delta,
        }],
        calibration_in_current_cycle: true,
    };
    let mut subscription_usages = std::collections::BTreeMap::new();
    subscription_usages.insert("nebula".into(), sub_summary.clone());
    app.traffic_accounting = TrafficAccountingSummary {
        as_of_unix: now_unix,
        active_subscription_usage: Some(sub_summary),
        subscription_usages,
        ..TrafficAccountingSummary::default()
    };

    // 1. Before failure: ProviderData shows baseline + post-anchor delta (90.5 GB / 200.0 GB) consistently across all 4 surfaces.
    let expected_full = format!(
        "{} / {}",
        format_bytes(baseline + delta),
        format_bytes(quota)
    );
    assert_eq!(
        app.resolved_active_subscription_usage().used_bytes,
        baseline + delta
    );
    assert_eq!(
        app.resolved_active_subscription_usage().source_state,
        UsageSourceState::ProviderData
    );
    let (cmd_tx, cmd_rx) = std::sync::mpsc::sync_channel::<UiCommand>(32);
    let (ev_tx, ev_rx) = std::sync::mpsc::sync_channel::<BackendEvent>(32);
    let bridge = UiBridge {
        command_tx: cmd_tx,
        event_rx: ev_rx,
        on_waker_ready: None,
        on_ready: None,
        on_quit: None,
    };
    let mut rt = Runtime::new(
        UiState::new(app.clone(), Some(bridge)),
        shell::view,
        (1280.0, 820.0),
        Env::new(true, 2.0),
    );
    rt.frame(0.0);
    assert_eq!(texts_under_key(&rt, "stats-source-badge"), vec!["机场数据"]);
    assert!(rt.find("stats-calibrate-in").is_none());

    click_key(&mut rt, "stats-calibrate-btn", 0.05);
    assert_eq!(
        cmd_rx.try_recv().expect("SyncSubscriptionUsage dispatched"),
        UiCommand::SyncSubscriptionUsage {
            request_id: rt.state.usage_sync.as_ref().unwrap().0,
            subscription_id: "nebula".into()
        }
    );
    assert!(rt.state.app.toast.is_none());

    // 2. Backend reports sync failure (HTTP 404) -> switches to degraded LocalEstimate, exposes manual input & retry button.
    let mut degraded_subs = rt.state.app.settings.subscriptions.clone();
    degraded_subs[0].usage_sync_error = Some("订阅链接返回 HTTP 404".into());
    ev_tx
        .send(BackendEvent::Subscriptions(
            degraded_subs.clone(),
            Some("nebula".into()),
        ))
        .unwrap();
    let finish = |rt: &mut Runtime<UiState>| {
        let (request_id, subscription_id) = rt.state.usage_sync.clone().unwrap();
        ev_tx
            .send(BackendEvent::SubscriptionUsageSyncFinished {
                request_id,
                subscription_id,
            })
            .unwrap();
        rt.update(|s, _| {
            assert!(s.drain_backend_events());
        });
    };
    finish(&mut rt);
    rt.frame(0.10);

    assert_eq!(
        rt.state.app.resolved_stats_usage().source_state,
        UsageSourceState::LocalEstimate
    );
    assert!(rt.state.app.resolved_stats_usage().is_sync_degraded());
    assert_eq!(
        texts_under_key(&rt, "stats-source-badge"),
        vec!["同步失败 · 本地估算"]
    );
    assert!(
        rt.find("stats-calibrate-in").is_some(),
        "degraded state must expose manual baseline input"
    );
    assert!(
        rt.find("stats-resync-btn").is_some(),
        "degraded remote subscription must expose retry sync button"
    );
    assert!(
        rt.find("stats-sync-err").is_some(),
        "degraded state must render explicit sync failure banner"
    );

    click_key(&mut rt, "stats-resync-btn", 0.15);
    assert_eq!(
        cmd_rx.try_recv().expect("retry SyncSubscriptionUsage"),
        UiCommand::SyncSubscriptionUsage {
            request_id: rt.state.usage_sync.as_ref().unwrap().0,
            subscription_id: "nebula".into()
        }
    );

    // 3. Verify all 4 surfaces (Overview, Menubar, Settings, Stats) agree on degraded badge & 90.5 GB / 200.0 GB.
    let degraded_app = rt.state.app.clone();
    let mut ov_app = degraded_app.clone();
    ov_app.page = Page::Overview;
    let mut ov_rt = Runtime::new(
        UiState::new(ov_app, None),
        shell::view,
        (960.0, 640.0),
        Env::new(true, 2.0),
    );
    ov_rt.frame(0.0);
    assert_eq!(
        texts_under_key(&ov_rt, "ov-usage-source-badge"),
        vec!["同步失败 · 本地估算"]
    );
    assert_eq!(
        texts_under_key(&ov_rt, "ov-usage-amount"),
        vec![expected_full.clone()]
    );

    let mut set_app = degraded_app.clone();
    set_app.page = Page::Settings;
    let mut set_rt = Runtime::new(
        UiState::new(set_app, None),
        shell::view,
        (960.0, 640.0),
        Env::new(true, 2.0),
    );
    set_rt.frame(0.0);
    assert_eq!(
        texts_under_key(&set_rt, "sub-usage-nebula"),
        vec![expected_full]
    );
    assert_eq!(
        texts_under_key(&set_rt, "sub-est-nebula"),
        vec!["同步失败 · 本地估算"]
    );

    let mut mb_state = UiState::new(degraded_app.popover_snapshot(), None);
    mb_state.menubar_only = true;
    let mut mb_rt = Runtime::new(mb_state, shell::view, (380.0, 620.0), Env::new(true, 2.0));
    mb_rt.frame(0.0);
    assert_eq!(
        texts_under_key(&mb_rt, "mb-sub-quota"),
        vec!["90.5 / 200 GB"]
    );
    assert_eq!(texts_under_key(&mb_rt, "mb-sub-est-badge"), vec!["失败·估"]);

    // 4. Manual calibration in degraded mode updates baseline cleanly across all 4 surfaces.
    rt.update(|s, _| {
        s.stats_calibrate_edit.replace_text("105");
    });
    rt.frame(0.20);
    click_key(&mut rt, "stats-calibrate-btn", 0.25);
    assert!(matches!(
        cmd_rx.try_recv().expect("CalibrateSubscriptionUsage after manual calibration"),
        UiCommand::CalibrateSubscriptionUsage { ref subscription_id, used_bytes }
            if subscription_id == "nebula" && used_bytes == 105 * GIB
    ));
    assert!(cmd_rx.try_recv().is_err());
    finish(&mut rt);
    confirm_usage_calibration(&mut rt, "nebula", 105, 0.26);
    assert_eq!(rt.state.app.resolved_stats_usage().used_bytes, 105 * GIB);
    assert!(rt.state.usage_sync.is_none());
    assert!(rt.find("stats-sync-shimmer").is_none());

    for is_dark in [true, false] {
        let theme = if is_dark {
            ThemePreference::Dark
        } else {
            ThemePreference::Light
        };
        for page in [Page::Overview, Page::Stats] {
            let mut check_app = degraded_app.clone();
            check_app.settings.theme = theme;
            check_app.page = page;
            check_app.stats.tab = StatsTab::Usage;
            let mut check_rt = Runtime::new(
                UiState::new(check_app, None),
                shell::view,
                (960.0, 640.0),
                Env::new(is_dark, 2.0),
            );
            check_rt.frame(0.0);
            let target_key = if page == Page::Overview {
                "ov-usage-card"
            } else {
                "stats-usage-hero-card"
            };
            let _ = assert_card_bounds_invariant(
                &check_rt,
                target_key,
                &format!("degraded-{page:?}-{theme:?}-960x640"),
            );
        }
    }
}

#[test]
fn stats_usage_distinguishes_full_quota_from_overage() {
    let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
    app.page = Page::Stats;
    let mut rt = Runtime::new(
        UiState::new(app, None),
        shell::view,
        (1280.0, 820.0),
        Env::new(true, 2.0),
    );
    rt.frame(0.0);
    click_key(&mut rt, "stats-tab-usage", 0.05);
    click_key(&mut rt, "stats-sub-backup-local", 0.15);
    rt.update(|s, _| s.stats_calibrate_edit.replace_text("200"));
    rt.frame(0.20);
    click_key(&mut rt, "stats-calibrate-btn", 0.25);
    assert_eq!(
        texts_under_key(&rt, "stats-usage-alert-badge"),
        ["已达套餐上限"]
    );
    assert_eq!(texts_under_key(&rt, "stats-usage-remaining"), ["剩余 0 B"]);
    assert!(
        texts_under_key(&rt, "stats-usage-budget")
            .join("")
            .contains("已用完")
    );
    assert!(
        rt.state
            .app
            .toast
            .as_ref()
            .is_some_and(|notice| notice.title.contains("已达 100%"))
    );
}

#[test]
fn stats_usage_cycle_labels_wait_for_accounting_and_keep_controls_visible() {
    let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
    app.page = Page::Stats;
    app.stats.tab = StatsTab::Usage;
    app.stats.usage_telemetry_by_sub.clear();
    app.traffic_accounting = Default::default();
    let mut sub = app.settings.subscriptions[0].clone();
    sub.name = "超长订阅名称测试 · 2026 Enterprise Global BGP IPLC Premium Edition v2".into();
    sub.used_bytes = Some(185 * 1_073_741_824u64);
    sub.total_bytes = Some(200 * 1_073_741_824u64);
    sub.userinfo_synced_at_unix = None;
    sub.expire_date = Some("2027-03-18".into());
    sub.usage_sync_error = Some("HTTP 403".into());
    app.settings.usage_estimate_mut(Some(&sub.id)).reset_day = 1;
    app.settings.active_subscription_id = Some(sub.id.clone());
    app.stats.selected_subscription_id = Some(sub.id.clone());
    app.settings.subscriptions = vec![sub.clone(), sub.clone(), sub];
    app.settings.subscriptions[1].id = "second".into();
    app.settings.subscriptions[2].id = "third".into();
    let mut rt = Runtime::new(
        UiState::new(app, None),
        shell::view,
        (960.0, 640.0),
        Env::new(true, 2.0),
    );
    rt.frame(0.0);
    assert_eq!(texts_under_key(&rt, "stats-usage-used-val"), vec!["185.00"]);
    assert!(rt.find("stats-usage-projection-badge").is_none());
    assert!(
        texts_under_key(&rt, "stats-usage-budget")
            .join("")
            .contains("等待计费周期数据")
    );
    assert!(
        texts_under_key(&rt, "stats-cycle-meta")
            .join("")
            .contains("等待周期数据")
    );
    rt.update(|s, _| s.app.traffic_accounting.as_of_unix = 1_798_718_400);
    rt.frame(0.2);
    assert!(
        texts_under_key(&rt, "stats-usage-budget")
            .join("")
            .contains("明日重置")
    );
    assert!(
        !texts_under_key(&rt, "stats-usage-budget")
            .join("")
            .contains("每天")
    );
    assert_eq!(
        texts_under_key(&rt, "stats-curve-today-axis"),
        vec!["今天 12/31 · 第 31 天"]
    );
    assert_eq!(
        texts_under_key(&rt, "stats-curve-range-axis")[1],
        "下次重置 01/01 · UTC+00:00"
    );
    for key in [
        "stats-sub-second",
        "stats-sub-third",
        "stats-plan-balance-second",
        "stats-plan-active",
        "stats-plan-viewing",
        "stats-usage-view-hint",
        "stats-usage-settings-btn",
        "stats-usage-alert-badge",
        "stats-cycle-meta",
    ] {
        let ([x, _, width, _], _) = rt.presented(key).unwrap_or_else(|| panic!("missing {key}"));
        assert!(
            width > 24.0 && x + width <= 936.5,
            "{key} at {x} width {width}"
        );
    }
    click_key(&mut rt, "stats-usage-settings-btn", 0.4);
    assert!(rt.state.stats_config_modal_open);
    let ([close_x, _, close_w, _], _) = rt.presented("stats-modal-close").expect("close");
    let ([modal_x, _, modal_w, _], _) = rt.presented("stats-usage-modal").expect("modal");
    assert!(close_x + close_w <= modal_x + modal_w);
    click_key(&mut rt, "stats-modal-system-notifications", 0.5);
    rt.update(|s, _| s.stats_modal_reset_edit.replace_text("32"));
    rt.frame(0.55);
    click_key(&mut rt, "stats-modal-save", 0.6);
    assert!(switch_checked(&rt, "stats-modal-system-notifications"));
    for key in ["stats-usage-modal", "stats-modal-error", "stats-modal-save"] {
        let ([_, y, _, height], _) = rt.presented(key).unwrap_or_else(|| panic!("missing {key}"));
        assert!(
            y >= 46.0 && y + height <= 640.5,
            "{key} at {y} height {height}"
        );
    }
}

#[test]
fn stats_usage_explains_sync_failure_and_sparse_history() {
    let mut state = UiState::new(AppState::demo_fixture(ThemePreference::Dark, false), None);
    let (_, load) = crate::SCENES
        .iter()
        .find(|(name, _)| *name == "stats-usage-degraded")
        .unwrap();
    load(&mut state);
    let mut rt = Runtime::new(state, shell::view, (960.0, 640.0), Env::new(true, 2.0));
    rt.frame(0.0);
    let note = texts_under_key(&rt, "stats-usage-budget-note").join("");
    assert!(
        note.contains("同步失败") && note.contains("上次同步 昨天") && note.contains("本机估算"),
        "{note}"
    );
    rt.update(|s, _| {
        s.app
            .traffic_accounting
            .subscription_daily_history
            .get_mut("nebula")
            .unwrap()
            .clear();
        s.app
            .traffic_accounting
            .subscription_usages
            .get_mut("nebula")
            .unwrap()
            .cycle_daily_weighted_bytes
            .clear();
    });
    rt.frame(0.1);
    let advice = texts_under_key(&rt, "stats-usage-budget").join("");
    assert!(
        advice.contains("样本不足") && advice.contains("每天可用") && !advice.contains("够用"),
        "{advice}"
    );
    assert_eq!(
        texts_under_key(&rt, "stats-usage-projection-badge"),
        ["样本不足"]
    );
}

#[test]
fn stats_usage_calibrated_scene_clarity_collapsible_details_active_conn_scope_and_four_surfaces() {
    let mut state = UiState::new(AppState::demo_fixture(ThemePreference::Dark, false), None);
    let scene_fn = crate::SCENES
        .iter()
        .find(|(name, _)| *name == "stats-usage-calibrated")
        .map(|(_, f)| *f)
        .expect("stats-usage-calibrated scene registered");
    scene_fn(&mut state);

    let app_calibrated = state.app.clone();
    let mut rt = Runtime::new(state, shell::view, (1280.0, 820.0), Env::new(true, 2.0));
    rt.frame(0.0);

    assert_eq!(texts_under_key(&rt, "stats-source-badge"), vec!["手动校准"]);
    let note = texts_under_key(&rt, "stats-usage-budget-note").join("");
    assert!(
        note.contains("同步失败") && note.contains("手动校准值") && note.contains("本机新增"),
        "{note}"
    );
    let cal_status = texts_under_key(&rt, "stats-calibrate-status").join(" ");
    assert!(
        cal_status.contains("手动校准已生效")
            && cal_status.contains("78.80 GB")
            && cal_status.contains("本地估算")
            && cal_status.contains("988 KB"),
        "expected manual calibration active status, got: {cal_status}"
    );
    assert_eq!(texts_under_key(&rt, "stats-usage-used-val"), vec!["78.80"]);
    assert_eq!(
        texts_under_key(&rt, "stats-usage-quota-val"),
        vec!["/ 150.00 GB"]
    );
    assert_eq!(
        texts_under_key(&rt, "stats-usage-remaining"),
        vec!["剩余 71.20 GB"]
    );
    assert_eq!(texts_under_key(&rt, "stats-usage-pct"), vec!["52.5%"]);
    let sync_err_text = texts_under_key(&rt, "stats-sync-err").join(" ");
    assert!(
        sync_err_text.contains("HTTP 403") && sync_err_text.contains("不影响当前手动校准"),
        "expected independent sync-failure notice, got: {sync_err_text}"
    );
    assert!(rt.find("stats-resync-btn").is_some());

    let proj_badge = texts_under_key(&rt, "stats-usage-projection-badge").join(" ");
    assert!(
        proj_badge.contains("143.70 GB"),
        "expected ~143.70 GB end projection, got: {proj_badge}"
    );
    let proj_basis = texts_under_key(&rt, "stats-usage-projection-basis").join(" ");
    assert!(
        proj_basis.contains("按本周期日均用量预测") && proj_basis.contains("校准起点"),
        "expected clear projection basis & pre-anchor note, got: {proj_basis}"
    );

    let all_usage_texts = texts_under_key(&rt, "stats-usage-view").join(" ");
    assert!(
        !all_usage_texts.contains("校准偏移量") && !all_usage_texts.contains("+71.82"),
        "internal calibration offset must never appear in user-facing UI: {all_usage_texts}"
    );
    assert!(
        texts_under_key(&rt, "stats-metric-baseline")
            .join(" ")
            .contains("78.80 GB")
    );
    assert!(
        texts_under_key(&rt, "stats-metric-post-delta")
            .join(" ")
            .contains("988 KB")
    );
    assert!(
        texts_under_key(&rt, "stats-metric-current-used")
            .join(" ")
            .contains("78.80 GB")
    );

    assert!(rt.find("stats-usage-details-panel").is_none());
    let ([_, y, _, h], _) = rt
        .presented("stats-usage-details-toggle")
        .expect("details toggle");
    assert!(y + h <= 820.0, "details toggle below viewport: {y} + {h}");
    click_key(&mut rt, "stats-usage-details-toggle", 0.10);
    assert!(rt.find("stats-usage-details-panel").is_some());
    assert!(
        texts_under_key(&rt, "stats-ref-cycle-raw")
            .join(" ")
            .contains("6.98 GB")
    );
    assert!(
        texts_under_key(&rt, "stats-ref-cycle-weighted")
            .join(" ")
            .contains("6.98 GB")
    );
    assert_eq!(
        texts_under_key(&rt, "stats-node-scope-title"),
        vec!["当前活跃连接节点流量"]
    );
    assert!(
        texts_under_key(&rt, "stats-node-scope-note")
            .join(" ")
            .contains("仅统计当前活跃连接")
    );
    assert!(
        texts_under_key(&rt, "stats-node-mult-row-0")
            .join(" ")
            .contains("东京 03 · 1.5x")
    );
    assert!(
        texts_under_key(&rt, "stats-node-mult-row-1")
            .join(" ")
            .contains("洛杉矶 01")
    );

    let mut est_state = UiState::new(AppState::demo_fixture(ThemePreference::Dark, false), None);
    let est_scene = crate::SCENES
        .iter()
        .find(|(name, _)| *name == "stats-usage-estimate")
        .map(|(_, f)| *f)
        .expect("stats-usage-estimate scene");
    est_scene(&mut est_state);
    let mut est_rt = Runtime::new(est_state, shell::view, (1280.0, 820.0), Env::new(true, 2.0));
    est_rt.frame(0.0);
    assert!(est_rt.find("stats-metric-baseline").is_none());
    assert!(est_rt.find("stats-metric-post-delta").is_none());
    assert!(est_rt.find("stats-metric-cycle-raw").is_some());
    assert!(est_rt.find("stats-metric-cycle-weighted").is_some());
    assert!(
        !texts_under_key(&est_rt, "stats-usage-view")
            .join(" ")
            .contains("校准偏移量")
    );

    let expected_pair = "78.80 GB / 150.00 GB";
    let mut ov_app = app_calibrated.clone();
    ov_app.page = Page::Overview;
    let mut ov_rt = Runtime::new(
        UiState::new(ov_app, None),
        shell::view,
        (960.0, 640.0),
        Env::new(true, 2.0),
    );
    ov_rt.frame(0.0);
    assert_eq!(
        texts_under_key(&ov_rt, "ov-usage-source-badge"),
        vec!["手动校准"]
    );
    assert_eq!(
        texts_under_key(&ov_rt, "ov-usage-amount"),
        vec![expected_pair]
    );

    let mut set_app = app_calibrated.clone();
    set_app.page = Page::Settings;
    let mut set_rt = Runtime::new(
        UiState::new(set_app, None),
        shell::view,
        (960.0, 640.0),
        Env::new(true, 2.0),
    );
    set_rt.frame(0.0);
    assert_eq!(texts_under_key(&set_rt, "sub-est-nebula"), vec!["手动校准"]);
    assert_eq!(
        texts_under_key(&set_rt, "sub-usage-nebula"),
        vec![expected_pair]
    );

    let mut mb_state = UiState::new(app_calibrated.popover_snapshot(), None);
    mb_state.menubar_only = true;
    let mut mb_rt = Runtime::new(mb_state, shell::view, (380.0, 620.0), Env::new(true, 2.0));
    mb_rt.frame(0.0);
    assert_eq!(texts_under_key(&mb_rt, "mb-sub-est-badge"), vec!["校准"]);
    assert_eq!(
        texts_under_key(&mb_rt, "mb-sub-quota"),
        vec!["78.8 / 150 GB"]
    );

    for is_dark in [true, false] {
        let theme = if is_dark {
            ThemePreference::Dark
        } else {
            ThemePreference::Light
        };
        let mut check_app = app_calibrated.clone();
        check_app.settings.theme = theme;
        let mut check_rt = Runtime::new(
            UiState::new(check_app, None),
            shell::view,
            (960.0, 640.0),
            Env::new(is_dark, 2.0),
        );
        check_rt.frame(0.0);
        for key in [
            "stats-usage-hero-card",
            "stats-usage-curve-card",
            "stats-usage-breakdown-card",
        ] {
            let _ = assert_card_bounds_invariant(
                &check_rt,
                key,
                &format!("calibrated-collapsed-{theme:?}-960x640-{key}"),
            );
        }
        check_rt.update(|s, _| {
            s.stats_usage_details_expanded = true;
        });
        let mut settled = false;
        for _ in 0..90 {
            if !check_rt.frame(1.0 / 60.0) {
                settled = true;
                break;
            }
        }
        assert!(
            settled,
            "calibrated-expanded-{theme:?}-960x640 must settle to idle zero-redraw"
        );
        let _ = assert_card_bounds_invariant(
            &check_rt,
            "stats-usage-breakdown-card",
            &format!("calibrated-expanded-{theme:?}-960x640"),
        );
    }
}

#[test]
fn stats_low_multiplier_action_follows_active_plan_and_budget() {
    let (mut rt, _) = make_runtime(Page::Stats);
    click_key(&mut rt, "stats-tab-usage", 0.1);
    click_key(&mut rt, "stats-sub-backup-local", 0.2);
    assert!(rt.find("stats-low-multiplier").is_none());
    rt.update(|s, _| s.app.settings.active_subscription_id = Some("backup-local".into()));
    rt.frame(0.4);
    assert!(rt.find("stats-low-multiplier").is_some());
    assert!(
        texts_under_key(&rt, "stats-usage-budget")
            .join("")
            .contains("按本周期日均用量，约 4 天用完。")
    );
    rt.update(|s, _| {
        s.app
            .settings
            .usage_estimate_mut(Some("backup-local"))
            .quota_bytes = Some(1_000u64 << 30);
    });
    rt.frame(0.6);
    assert!(rt.find("stats-low-multiplier").is_none());
    assert!(
        texts_under_key(&rt, "stats-usage-budget")
            .join("")
            .contains("按本周期日均用量，预计够用到重置。")
    );
}
