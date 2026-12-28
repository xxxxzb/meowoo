use super::*;

#[test]
fn stats_usage_compares_same_name_plans_without_switching_the_active_subscription() {
    let (mut rt, commands) = make_runtime(Page::Stats);
    rt.update(|s, _| {
        for sub in &mut s.app.settings.subscriptions {
            sub.name = "同名套餐".into();
        }
    });
    rt.frame(0.01);
    click_key(&mut rt, "stats-tab-usage", 0.05);
    click_key(&mut rt, "stats-sub-backup-local", 0.10);
    assert!(commands.try_recv().is_err());
    assert_eq!(rt.state.app.active_subscription().unwrap().id, "nebula");
    assert_eq!(
        rt.state.app.stats_target_subscription().unwrap().id,
        "backup-local"
    );
    let active = texts_under_key(&rt, "stats-sub-nebula");
    let backup = texts_under_key(&rt, "stats-sub-backup-local");
    assert!(active.iter().any(|text| text == "同名套餐 · 1"));
    assert!(active.iter().any(|text| text == "使用中"));
    assert!(!active.iter().any(|text| text == "正在查看"));
    assert!(backup.iter().any(|text| text == "同名套餐 · 2"));
    assert!(backup.iter().any(|text| text == "正在查看"));
    assert!(!backup.iter().any(|text| text == "使用中"));
    assert_eq!(
        texts_under_key(&rt, "stats-plan-balance-backup-local"),
        ["剩余 36.00 GB"]
    );
    assert_eq!(
        rt.state
            .app
            .resolved_stats_usage()
            .budget_label()
            .as_deref(),
        Some("约 4 天用完 · 3 GB/天")
    );
    assert_eq!(
        rt.state
            .app
            .popover_snapshot()
            .resolved_active_subscription_usage()
            .budget_label(),
        rt.state
            .app
            .resolved_active_subscription_usage()
            .budget_label()
    );
    let primary_bytes = rt
        .state
        .app
        .resolved_active_subscription_usage()
        .remaining_bytes
        .unwrap();
    assert_eq!(
        texts_under_key(&rt, "stats-plan-balance-nebula"),
        [format!(
            "剩余 {}",
            meowoo_model::format::format_bytes(primary_bytes)
        )]
    );
    let advice = texts_under_key(&rt, "stats-usage-budget").join("");
    assert!(
        advice.contains("约 4 天用完")
            && advice.contains("余下 12 天")
            && advice.contains("每天可用约 3 GB")
    );
    let note = texts_under_key(&rt, "stats-usage-budget-note").join("");
    assert!(note.contains("本机估算") && note.contains("其他设备"));
    click_key(&mut rt, "stats-usage-settings-btn", 0.2);
    assert!(
        texts_under_key(&rt, "stats-usage-modal")
            .join("")
            .contains("同名套餐 · 2")
    );
    assert!(commands.try_recv().is_err());
}

#[test]
fn stats_demo_calibration_previews_each_crossing_only_once_without_a_backend() {
    let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
    app.page = Page::Stats;
    app.stats.tab = StatsTab::Usage;
    app.stats.selected_subscription_id = Some("backup-local".into());
    let mut rt = Runtime::new(
        UiState::new(app, None),
        shell::view,
        (1280.0, 820.0),
        Env::new(true, 2.0),
    );
    rt.frame(0.0);
    for (i, (amount, level, message)) in [
        ("184", ToastLevel::Warning, "90%"),
        ("188", ToastLevel::Success, "已校准"),
        ("206", ToastLevel::Error, "超出"),
    ]
    .into_iter()
    .enumerate()
    {
        rt.update(|s, _| {
            s.app.toast = None;
            s.stats_calibrate_edit.replace_text(amount);
        });
        rt.frame(i as f64 + 0.1);
        click_key(&mut rt, "stats-calibrate-btn", i as f64 + 0.2);
        let notice = rt.state.app.toast.as_ref().expect("calibration notice");
        assert_eq!(notice.level, level);
        assert!(notice.title.contains(message));
    }
    assert!(
        texts_under_key(&rt, "stats-usage-budget")
            .join("")
            .contains("已超额")
    );
}

#[test]
fn usage_save_failure_preserves_draft_and_ignores_late_receipts() {
    let (mut rt, commands, events) = make_event_runtime(Page::Stats);
    let ui = &mut rt.state;
    ui.open_stats_usage_modal();
    let before = ui.app.settings.clone();
    ui.stats_modal_quota_edit.replace_text("777");
    ui.save_stats_usage_modal();
    let UiCommand::SaveUsagePreferences {
        request_id,
        subscription_id,
        ..
    } = commands.try_recv().unwrap()
    else {
        panic!("missing usage save")
    };
    assert_eq!(ui.app.settings, before);
    events
        .send(BackendEvent::UsagePreferencesSaved {
            request_id,
            subscription_id: subscription_id.clone(),
            result: Err("磁盘满".into()),
        })
        .unwrap();
    ui.drain_backend_events();
    assert_eq!(ui.stats_modal_error.as_deref(), Some("磁盘满"));
    assert_eq!(ui.stats_modal_quota_edit.text, "777");
    ui.save_stats_usage_modal();
    events
        .send(BackendEvent::UsagePreferencesSaved {
            request_id,
            subscription_id,
            result: Ok(()),
        })
        .unwrap();
    ui.drain_backend_events();
    assert!(ui.stats_config_modal_open && ui.saving_usage());
    assert_eq!(ui.app.settings, before);
}

#[test]
fn stats_page_usage_three_states_calibration_modal_and_once_per_cycle_alerts() {
    let (mut rt, cmd_rx, events) = make_event_runtime(Page::Stats);

    click_key(&mut rt, "stats-tab-usage", 0.05);
    assert_eq!(rt.state.app.stats.tab, StatsTab::Usage);

    assert_eq!(
        rt.state.app.resolved_stats_usage().source_state,
        UsageSourceState::ProviderData
    );
    assert!(rt.find("stats-usage-hero-card").is_some());
    assert!(rt.find("stats-usage-projection-chart").is_some());
    assert!(rt.find("stats-usage-breakdown-card").is_some());

    // One-click provider calibration dispatches a real remote sync probe (never fakes local success).
    rt.update(|s, _| {
        s.app.toast = None;
    });
    click_key(&mut rt, "stats-calibrate-btn", 0.10);
    assert_eq!(
        cmd_rx
            .try_recv()
            .expect("SyncSubscriptionUsage after provider calibration"),
        UiCommand::SyncSubscriptionUsage {
            request_id: rt.state.usage_sync.as_ref().unwrap().0,
            subscription_id: "nebula".into()
        }
    );
    assert!(
        cmd_rx.try_recv().is_err(),
        "provider calibration must not optimistically dispatch SaveUsagePreferences or CalibrateSubscriptionUsage"
    );
    assert!(
        rt.state.app.toast.is_none(),
        "provider calibration must not emit a fake local success toast before backend reply"
    );

    click_key(&mut rt, "stats-sub-backup-local", 0.15);
    let est = rt.state.app.resolved_stats_usage();
    assert_eq!(est.source_state, UsageSourceState::LocalEstimate);
    assert_eq!(
        est.alert_level,
        UsageAlertLevel::Warning { threshold_pct: 80 }
    );
    assert!(rt.find("stats-usage-alert-badge").is_some());
    assert!(rt.find("stats-calibrate-in").is_some());

    rt.update(|s, _| {
        s.stats_calibrate_edit.replace_text("-5");
        s.app.toast = None;
    });
    rt.frame(0.20);
    click_key(&mut rt, "stats-calibrate-btn", 0.25);
    assert!(rt.state.stats_calibrate_error.is_some());
    assert!(rt.find("stats-calibrate-err").is_some());
    assert!(cmd_rx.try_recv().is_err());

    // Only the backend can claim thresholds when the window is connected.
    rt.update(|s, _| {
        s.stats_calibrate_edit.replace_text("184");
    });
    rt.frame(0.30);
    click_key(&mut rt, "stats-calibrate-btn", 0.35);
    assert!(rt.state.stats_calibrate_error.is_none());
    assert_eq!(
        cmd_rx.try_recv().unwrap(),
        UiCommand::CalibrateSubscriptionUsage {
            subscription_id: "backup-local".into(),
            used_bytes: 184 << 30
        }
    );
    assert!(cmd_rx.try_recv().is_err());
    assert_eq!(rt.state.app.toast.as_ref().unwrap().level, ToastLevel::Info);
    assert_eq!(rt.state.app.toast.as_ref().unwrap().title, "校准请求已提交");
    assert_ne!(rt.state.app.resolved_stats_usage().used_bytes, 184 << 30);
    confirm_usage_calibration(&mut rt, "backup-local", 184, 0.36);
    assert_eq!(
        rt.state.app.resolved_stats_usage().alert_level,
        UsageAlertLevel::Warning { threshold_pct: 90 }
    );

    // Re-calibrating to 188 GB (94%) in the SAME cycle must NOT re-fire 80% or 90% alert toast.
    rt.update(|s, _| {
        s.app.toast = None;
        s.stats_calibrate_edit.replace_text("188");
    });
    rt.frame(0.40);
    click_key(&mut rt, "stats-calibrate-btn", 0.45);
    assert_eq!(
        cmd_rx.try_recv().unwrap(),
        UiCommand::CalibrateSubscriptionUsage {
            subscription_id: "backup-local".into(),
            used_bytes: 188 << 30
        }
    );
    assert!(cmd_rx.try_recv().is_err());
    confirm_usage_calibration(&mut rt, "backup-local", 188, 0.46);
    assert_eq!(rt.state.app.resolved_stats_usage().used_bytes, 188 << 30);

    rt.update(|s, _| {
        s.app.toast = None;
        s.stats_calibrate_edit.replace_text("206");
    });
    rt.frame(0.50);
    click_key(&mut rt, "stats-calibrate-btn", 0.55);
    assert_eq!(
        cmd_rx.try_recv().unwrap(),
        UiCommand::CalibrateSubscriptionUsage {
            subscription_id: "backup-local".into(),
            used_bytes: 206 << 30
        }
    );
    assert!(cmd_rx.try_recv().is_err());
    confirm_usage_calibration(&mut rt, "backup-local", 206, 0.56);
    assert!(
        texts_under_key(&rt, "stats-usage-remaining")
            .join("")
            .contains("已超出")
    );
    assert_eq!(
        rt.state.app.resolved_stats_usage().alert_level,
        UsageAlertLevel::Critical { threshold_pct: 100 }
    );

    click_key(&mut rt, "stats-usage-settings-btn", 0.60);
    assert!(rt.state.stats_config_modal_open);
    assert!(rt.find("stats-usage-modal").is_some());
    assert!(!switch_checked(&rt, "stats-modal-system-notifications"));
    click_key(&mut rt, "stats-modal-system-notifications", 0.61);
    click_key(&mut rt, "stats-thresh-80", 0.62);
    click_key(&mut rt, "stats-modal-alerts", 0.63);
    assert!(rt.find("stats-modal-system-notifications").is_none());
    click_key(&mut rt, "stats-modal-alerts", 0.64);
    assert!(switch_checked(&rt, "stats-modal-system-notifications"));

    rt.update(|s, _| {
        s.stats_modal_reset_edit.replace_text("35");
    });
    rt.frame(0.65);
    click_key(&mut rt, "stats-modal-save", 0.70);
    assert!(rt.state.stats_modal_error.is_some());
    assert!(rt.find("stats-modal-error").is_some());
    assert!(rt.state.stats_config_modal_open);

    rt.update(|s, _| {
        s.stats_modal_reset_edit.replace_text("15");
    });
    rt.frame(0.75);
    click_key(&mut rt, "stats-quota-preset-500", 0.80);
    click_key(&mut rt, "stats-modal-auto-mult", 0.85);
    click_key(&mut rt, "stats-modal-save", 0.90);
    assert!(rt.state.stats_config_modal_open);
    rt.update(|s, _| confirm_usage_save(s, &cmd_rx, &events, "backup-local", false));
    rt.frame(0.92);
    assert!(!rt.state.stats_config_modal_open);
    let saved_cfg = rt.state.app.settings.clone();
    let saved_est = saved_cfg.usage_estimate_for(Some("backup-local"));
    assert_eq!(saved_est.reset_day, 15);
    assert_eq!(saved_est.quota_bytes, Some(500 * 1_073_741_824));
    assert!(!saved_est.auto_parse_multiplier);
    assert!(saved_est.system_notifications_enabled);
    assert_eq!(saved_est.alert_thresholds_pct, vec![90, 100]);
    assert!(
        !saved_cfg
            .usage_estimate_for(Some("nebula"))
            .system_notifications_enabled
    );

    click_key(&mut rt, "stats-usage-settings-btn", 0.95);
    assert!(rt.state.stats_config_modal_open);
    assert!(switch_checked(&rt, "stats-modal-system-notifications"));
    rt.update(|s, tx| {
        let handled = on_key(
            s,
            &KeyEvent {
                key: Key::Escape,
                mods: Mods::default(),
            },
            tx,
        );
        assert!(handled);
    });
    rt.frame(1.0);
    assert!(!rt.state.stats_config_modal_open);

    click_key(&mut rt, "stats-usage-settings-btn", 1.05);
    click_key(&mut rt, "stats-modal-clear", 1.10);
    rt.update(|s, _| confirm_usage_save(s, &cmd_rx, &events, "backup-local", true));
    rt.frame(1.12);
    assert_eq!(
        rt.state.app.resolved_stats_usage().source_state,
        UsageSourceState::Unconfigured
    );
    assert!(rt.find("stats-usage-unset-card").is_some());
    assert!(rt.find("stats-unset-config-btn").is_some());
}

#[test]
fn stats_live_traffic_accounting_drives_split_usage_and_once_per_cycle_backend_alerts() {
    use meowoo_model::{
        CivilDate, DailyTrafficBucket, SECS_PER_DAY, StatsUsageConfig, TrafficAccountingSummary,
        TrafficSplitBytes,
    };

    const GIB: u64 = 1_073_741_824;

    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(32);
    let bridge = UiBridge {
        command_tx: cmd_tx,
        event_rx: ev_rx,
        on_waker_ready: None,
        on_ready: None,
        on_quit: None,
    };

    let mut app = AppState::default();
    app.page = Page::Stats;
    app.settings.active_subscription_id = Some("live-sub".into());
    app.settings.subscriptions = vec![SubscriptionMeta {
        id: "live-sub".into(),
        name: "Live Self-Hosted".into(),
        kind: SubscriptionKind::LocalFile,
        ..SubscriptionMeta::default()
    }];
    *app.settings.usage_estimate_mut(Some("live-sub")) = StatsUsageConfig {
        quota_bytes: Some(100 * GIB),
        reset_day: 1,
        alerts_enabled: true,
        alert_thresholds_pct: vec![80, 90, 100],
        ..StatsUsageConfig::default()
    };

    let mut rt = Runtime::new(
        UiState::new(app, Some(bridge)),
        shell::view,
        (1280.0, 820.0),
        Env::new(true, 2.0),
    );
    rt.frame(0.0);
    assert!(rt.find("stats-split-empty").is_some());

    let dec18 = CivilDate::try_new(2026, 12, 18).expect("valid date");
    let dec18_epoch = dec18.to_unix_days() as u64;
    let acc_82 = TrafficAccountingSummary {
        as_of_unix: dec18_epoch * SECS_PER_DAY + 43_200,
        today: TrafficSplitBytes {
            proxy_up: 2 * GIB,
            proxy_down: 10 * GIB,
            direct_up: GIB,
            direct_down: 3 * GIB,
        },
        last_7d: TrafficSplitBytes {
            proxy_up: 12 * GIB,
            proxy_down: 70 * GIB,
            direct_up: 4 * GIB,
            direct_down: 16 * GIB,
        },
        daily_history: vec![DailyTrafficBucket {
            day_epoch: dec18_epoch,
            date: "2026-12-18".into(),
            split: TrafficSplitBytes {
                proxy_up: 12 * GIB,
                proxy_down: 70 * GIB,
                direct_up: 4 * GIB,
                direct_down: 16 * GIB,
            },
        }],
        ..TrafficAccountingSummary::default()
    };
    ev_tx
        .send(BackendEvent::TrafficAccounting(Box::new(acc_82.clone())))
        .expect("send live accounting");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    rt.frame(0.05);

    // Split tab now renders live backend traffic (no longer stuck on empty state).
    assert!(rt.find("stats-split-empty").is_none());
    assert!(rt.find("stats-kpi-total").is_some());
    assert!(rt.find("stats-split-bar-chart").is_some());

    // Only the resident claims thresholds. A raw snapshot never writes settings or replays a toast.
    assert!(rt.state.app.toast.is_none());
    assert!(cmd_rx.try_recv().is_err());
    let send_alert = |rt: &mut Runtime<UiState>| {
        let usage = rt.state.app.resolved_active_subscription_usage();
        let mut saved = rt.state.app.settings.clone();
        if let Some((_, toast)) = usage.take_usage_alert(saved.usage_estimate_mut(Some("live-sub")))
        {
            ev_tx.send(BackendEvent::Settings(Box::new(saved))).unwrap();
            ev_tx.send(BackendEvent::Toast(toast)).unwrap();
            rt.update(|s, _| assert!(s.drain_backend_events()));
        }
    };
    send_alert(&mut rt);
    let t80 = rt.state.app.toast.clone().expect("80% live alert toast");
    assert_eq!(t80.level, ToastLevel::Warning);
    assert!(t80.title.contains("80%"));
    assert!(cmd_rx.try_recv().is_err());
    assert_eq!(
        rt.state
            .app
            .settings
            .usage_estimate("live-sub")
            .unwrap()
            .fired_alerts_by_cycle["2026-12-01"],
        vec![80]
    );

    // Real billing cycle computed from as_of_unix (Dec 18 / 31 days -> NOT hardcoded elapsed=1 30x blowup!).
    let usage = rt.state.app.resolved_stats_usage();
    assert_eq!(usage.cycle_key, "2026-12-01");
    assert_eq!(usage.cycle_days, 31);
    assert_eq!(usage.elapsed_days, 18);
    assert_eq!(usage.used_bytes, 82 * GIB);
    assert!(
        usage.projected_end_bytes < 160 * GIB,
        "extrapolation must use real elapsed_days=18, got {}",
        usage.projected_end_bytes
    );

    // Second live update at 85% in the SAME cycle must NOT re-emit 80% toast.
    rt.update(|s, _| {
        s.app.toast = None;
    });
    let mut acc_85 = acc_82;
    acc_85.daily_history[0].split.proxy_down = 73 * GIB;
    ev_tx
        .send(BackendEvent::TrafficAccounting(Box::new(acc_85)))
        .expect("send second live accounting");
    rt.update(|s, _| {
        s.drain_backend_events();
    });
    send_alert(&mut rt);
    assert!(rt.state.app.toast.is_none());
    assert!(cmd_rx.try_recv().is_err());

    // Rolling into a new billing cycle (2027-01-05) allows 80% threshold to fire once again.
    let jan5_epoch = CivilDate::try_new(2027, 1, 5)
        .expect("valid date")
        .to_unix_days() as u64;
    let acc_next_cycle = TrafficAccountingSummary {
        as_of_unix: jan5_epoch * SECS_PER_DAY + 43_200,
        daily_history: vec![DailyTrafficBucket {
            day_epoch: jan5_epoch,
            date: "2027-01-05".into(),
            split: TrafficSplitBytes {
                proxy_up: 10 * GIB,
                proxy_down: 71 * GIB,
                ..TrafficSplitBytes::default()
            },
        }],
        ..TrafficAccountingSummary::default()
    };
    ev_tx
        .send(BackendEvent::TrafficAccounting(Box::new(acc_next_cycle)))
        .expect("send next cycle accounting");
    rt.update(|s, _| {
        s.drain_backend_events();
    });
    assert!(rt.state.app.toast.is_none());
    send_alert(&mut rt);
    assert!(cmd_rx.try_recv().is_err());
    let next_toast = rt
        .state
        .app
        .toast
        .clone()
        .expect("new cycle 80% alert fires once");
    assert_eq!(next_toast.level, ToastLevel::Warning);
    assert!(next_toast.title.contains("80%"));
}

#[test]
fn stats_toggling_auto_multiplier_after_calibration_preserves_used_and_future_delta() {
    const GIB: u64 = 1_073_741_824;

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
    click_key(&mut rt, "stats-sub-backup-local", 0.10);

    rt.update(|s, _| {
        s.stats_calibrate_edit.replace_text("170");
    });
    rt.frame(0.15);
    click_key(&mut rt, "stats-calibrate-btn", 0.20);
    assert_eq!(rt.state.app.resolved_stats_usage().used_bytes, 170 * GIB);

    // Toggle auto_parse_multiplier OFF via modal -> used_bytes must remain 170 GB (no jump/drop).
    click_key(&mut rt, "stats-usage-settings-btn", 0.25);
    click_key(&mut rt, "stats-modal-auto-mult", 0.30);
    click_key(&mut rt, "stats-modal-save", 0.35);
    assert_eq!(
        rt.state.app.resolved_stats_usage().used_bytes,
        170 * GIB,
        "toggling auto_parse_multiplier after calibration must not jump or drop used_bytes"
    );

    // Add 5 GB raw traffic on a 2x node (now billed at 1x because auto-parse is OFF) -> must add 5 GB, NOT be swallowed!
    rt.update(|s, _| {
        if let Some(tel) = s.app.stats.usage_telemetry_by_sub.get_mut("backup-local") {
            tel.node_raw_bytes[0].1 += 5 * GIB;
        }
    });
    assert_eq!(
        rt.state.app.resolved_stats_usage().used_bytes,
        175 * GIB,
        "future traffic after toggling auto_parse_multiplier off must accumulate without being swallowed"
    );
}

#[test]
fn stats_modal_pinned_target_aborts_cleanly_if_subscription_deleted_in_background() {
    let (mut rt, cmd_rx) = make_runtime(Page::Stats);
    click_key(&mut rt, "stats-tab-usage", 0.05);
    click_key(&mut rt, "stats-sub-backup-local", 0.10);

    click_key(&mut rt, "stats-usage-settings-btn", 0.15);
    assert_eq!(
        rt.state.stats_modal_target_sub_id.as_deref(),
        Some("backup-local")
    );

    rt.update(|s, _| {
        s.app
            .settings
            .subscriptions
            .retain(|sub| sub.id != "backup-local");
    });
    rt.frame(0.20);

    // Clicking Save must abort cleanly without writing to `nebula`.
    click_key(&mut rt, "stats-quota-preset-500", 0.25);
    click_key(&mut rt, "stats-modal-save", 0.30);
    assert!(!rt.state.stats_config_modal_open);
    assert!(
        rt.state
            .app
            .settings
            .usage_estimate_for(Some("nebula"))
            .quota_bytes
            .is_none(),
        "deleting pinned modal target must never corrupt another subscription"
    );
    assert!(cmd_rx.try_recv().is_err());
}

#[test]
fn stats_modal_uses_pinned_target_exclusively_and_usage_sync_blocks_reentrancy_and_unrelated_toasts()
 {
    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(16);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(16);
    let bridge = UiBridge {
        command_tx: cmd_tx,
        event_rx: ev_rx,
        on_waker_ready: None,
        on_ready: None,
        on_quit: None,
    };
    let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
    app.page = Page::Stats;
    app.stats.tab = StatsTab::Usage;
    app.settings.active_subscription_id = Some("backup-local".into());
    app.stats.selected_subscription_id = Some("backup-local".into());

    let mut ui = UiState::new(app, Some(bridge));
    let nebula_cfg_before = ui.app.settings.usage_estimate_for(Some("nebula"));

    ui.open_stats_usage_modal();
    assert_eq!(
        ui.stats_modal_target_sub_id.as_deref(),
        Some("backup-local")
    );
    ui.stats_modal_quota_edit.replace_text("350");
    ui.stats_modal_reset_edit.replace_text("15");
    ui.stats_modal_auto_mult = !ui.stats_modal_auto_mult;

    ui.app.settings.active_subscription_id = Some("nebula".into());
    ui.app.stats.selected_subscription_id = Some("nebula".into());

    ui.save_stats_usage_modal();
    ui.save_stats_usage_modal();
    assert!(ui.stats_config_modal_open);
    assert!(ui.saving_usage());
    confirm_usage_save(&mut ui, &cmd_rx, &ev_tx, "backup-local", false);

    let backup_cfg = ui.app.settings.usage_estimate_for(Some("backup-local"));
    assert_eq!(backup_cfg.quota_bytes, Some(350 * 1_073_741_824));
    assert_eq!(backup_cfg.reset_day, 15);
    assert_eq!(
        ui.app.settings.usage_estimate_for(Some("nebula")),
        nebula_cfg_before,
        "saving pinned backup-local modal must not mutate nebula"
    );
    let toast_summary = ui
        .app
        .toast
        .as_ref()
        .and_then(|t| t.summary.as_deref())
        .unwrap_or("");
    let backup_name = ui
        .app
        .settings
        .subscriptions
        .iter()
        .find(|s| s.id == "backup-local")
        .map(|s| s.name.as_str())
        .expect("backup-local exists");
    assert!(
        toast_summary.contains(backup_name),
        "save toast must reference pinned target '{backup_name}', got '{toast_summary}'"
    );
    let mut rt = Runtime::new(ui, shell::view, (1280.0, 820.0), Env::new(true, 2.0));
    rt.frame(0.0);

    click_key(&mut rt, "stats-calibrate-btn", 0.05);
    assert_eq!(
        cmd_rx.try_recv().expect("first SyncSubscriptionUsage"),
        UiCommand::SyncSubscriptionUsage {
            request_id: rt.state.usage_sync.as_ref().unwrap().0,
            subscription_id: "nebula".into()
        }
    );
    assert_eq!(rt.state.syncing_subscription(), Some("nebula"));

    click_key(&mut rt, "stats-calibrate-btn", 0.10);
    rt.update(|s, _| {
        s.submit_stats_calibration();
        s.retry_stats_provider_sync();
    });
    assert!(
        cmd_rx.try_recv().is_err(),
        "duplicate usage sync triggers must be suppressed while syncing"
    );

    ev_tx
        .send(BackendEvent::Toast(ToastNotice::new(
            ToastLevel::Info,
            "规则集已刷新",
            None,
            None,
        )))
        .expect("send unrelated toast");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    assert_eq!(
        rt.state.syncing_subscription(),
        Some("nebula"),
        "unrelated toast must not prematurely clear usage sync spinner"
    );

    ev_tx
        .send(BackendEvent::Toast(ToastNotice::new(
            ToastLevel::Error,
            "订阅用量同步失败，已转为本地估算",
            None,
            None,
        )))
        .expect("send sync error toast");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    let (request_id, subscription_id) = rt.state.usage_sync.clone().unwrap();
    ev_tx
        .send(BackendEvent::Subscriptions(
            rt.state.app.settings.subscriptions.clone(),
            Some("nebula".into()),
        ))
        .unwrap();
    for (req, id) in [(request_id + 1, "nebula"), (request_id, "another")] {
        ev_tx
            .send(BackendEvent::SubscriptionUsageSyncFinished {
                request_id: req,
                subscription_id: id.into(),
            })
            .unwrap();
    }
    rt.update(|s, _| {
        s.drain_backend_events();
    });
    assert_eq!(rt.state.syncing_subscription(), Some("nebula"));
    ev_tx
        .send(BackendEvent::SubscriptionUsageSyncFinished {
            request_id,
            subscription_id,
        })
        .unwrap();
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    assert!(rt.state.usage_sync.is_none());
}

#[test]
fn stats_usage_amount_limits_distinguish_zero_quota_from_zero_calibration() {
    let (mut rt, commands) = make_runtime(Page::Stats);
    let ui = &mut rt.state;
    ui.app.stats.selected_subscription_id = Some("backup-local".into());
    ui.open_stats_usage_modal();
    let before = ui.app.settings.clone();
    for raw in ["0", "-0", "NaN", "inf", "-0.1", "100000.01"] {
        ui.stats_modal_quota_edit.replace_text(raw);
        ui.save_stats_usage_modal();
        assert_eq!(
            ui.stats_modal_error.as_deref(),
            Some("套餐总额需大于 0 且不超过 100,000 GB")
        );
        assert!(ui.stats_config_modal_open && !ui.saving_usage());
    }
    ui.close_stats_usage_modal();
    for raw in ["", "GB", "NaN", "inf", "-0.1", "100000.01"] {
        ui.stats_calibrate_edit.replace_text(raw);
        ui.submit_stats_calibration();
        let error = if matches!(raw, "" | "GB") {
            "请输入有效的当前已用流量（数字，单位 GB）"
        } else {
            "已用流量需在 0 到 100,000 GB 之间"
        };
        assert_eq!(ui.stats_calibrate_error.as_deref(), Some(error));
        assert_eq!(ui.stats_calibrate_edit.text, raw);
    }
    assert!(commands.try_recv().is_err());
    for (raw, used_bytes) in [
        (" 0 ", 0),
        ("-0", 0),
        ("0.0000000005", 1),
        ("100000", 100_000u64 << 30),
    ] {
        ui.stats_calibrate_edit.replace_text(raw);
        ui.submit_stats_calibration();
        assert_eq!(
            commands.try_recv().unwrap(),
            UiCommand::CalibrateSubscriptionUsage {
                subscription_id: "backup-local".into(),
                used_bytes,
            }
        );
        assert!(ui.stats_calibrate_error.is_none() && ui.stats_calibrate_edit.text.is_empty());
        assert_eq!(ui.app.settings, before);
    }
    assert!(commands.try_recv().is_err());
}

#[test]
fn stats_clear_ignores_wrong_scope_and_late_save_after_modal_reopen() {
    let (mut rt, commands, events) = make_event_runtime(Page::Stats);
    let ui = &mut rt.state;
    ui.app.stats.selected_subscription_id = Some("backup-local".into());
    ui.open_stats_usage_modal();
    ui.stats_modal_quota_edit.replace_text("invalid");
    ui.clear_stats_usage_config();
    let UiCommand::SaveUsagePreferences {
        request_id,
        subscription_id,
        preferences: None,
    } = commands.try_recv().unwrap()
    else {
        panic!("expected a clear request")
    };
    assert_eq!(subscription_id, "backup-local");
    let reply = |target: &str| BackendEvent::UsagePreferencesSaved {
        request_id,
        subscription_id: target.into(),
        result: Ok(()),
    };
    let revision = ui.overview_data_rev();
    events.send(reply("nebula")).unwrap();
    assert!(!ui.drain_backend_events());
    assert!(ui.saving_usage() && ui.stats_config_modal_open);
    ui.clear_stats_usage_config();
    assert!(commands.try_recv().is_err());
    ui.close_stats_usage_modal();
    ui.open_stats_usage_modal();
    ui.stats_modal_quota_edit.replace_text("42");
    events.send(reply(&subscription_id)).unwrap();
    assert!(!ui.drain_backend_events());
    assert!(ui.stats_config_modal_open && !ui.saving_usage());
    assert_eq!(ui.stats_modal_quota_edit.text, "42");
    assert_eq!(ui.overview_data_rev(), revision);
}
