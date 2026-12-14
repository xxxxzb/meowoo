#![allow(clippy::expect_used, clippy::unwrap_used)]

use meowoo_model::{
    AppSettings, CivilDate, ConnectionEntry, ConnectionsSnapshot, LedgerCalibrationSource,
    NodeMultiplier, OutboundMode, StatsUsageConfig, SubscriptionKind, SubscriptionMeta,
    TrafficLedger, TrafficSampler, UsageSourceState, WeightedConnectionSampleOutcome,
    local_date_and_hour, local_hour_from_unix, parse_node_multiplier, resolve_node_multiplier,
    resolve_usage_view,
};

const GIB: u64 = 1_073_741_824;
const UTC8: i32 = 8 * 3_600;
const UTC_MINUS_5: i32 = -5 * 3_600;
const UTC_PLUS_530: i32 = 5 * 3_600 + 1_800;

fn d(year: i32, month: u8, day: u8) -> CivilDate {
    CivilDate::try_new(year, month, day).expect("valid calendar date")
}

fn local_ts(date: CivilDate, hour: u8, min: u8, tz_offset_secs: i32) -> i64 {
    date.start_local_secs() + i64::from(hour) * 3_600 + i64::from(min) * 60
        - i64::from(tz_offset_secs)
}

fn conn(id: &str, upload: u64, download: u64, chains: &[&str]) -> ConnectionEntry {
    ConnectionEntry {
        id: id.to_string(),
        upload,
        download,
        chains: chains.iter().map(|s| (*s).to_string()).collect(),
        ..ConnectionEntry::default()
    }
}

#[test]
fn local_hour_bucketing_handles_negative_and_half_hour_timezones() {
    let utc_ts = d(2026, 12, 4).start_local_secs() + 2 * 3_600 + 1_800;

    assert_eq!(
        local_date_and_hour(local_hour_from_unix(utc_ts, UTC8)),
        (d(2026, 12, 4), 10)
    );
    assert_eq!(
        local_date_and_hour(local_hour_from_unix(utc_ts, UTC_MINUS_5)),
        (d(2026, 12, 3), 21)
    );
    assert_eq!(
        local_date_and_hour(local_hour_from_unix(utc_ts, UTC_PLUS_530)),
        (d(2026, 12, 4), 8)
    );
}

#[test]
fn multiplier_parser_guards_chinese_speed_and_label_false_positives() {
    assert_eq!(
        parse_node_multiplier("香港 IPLC 1.5倍"),
        Some(NodeMultiplier::from_milli(1_500))
    );
    assert_eq!(
        parse_node_multiplier("香港 2 倍"),
        Some(NodeMultiplier::from_milli(2_000))
    );
    assert_eq!(
        parse_node_multiplier("香港 0.25倍率"),
        Some(NodeMultiplier::from_milli(250))
    );
    assert_eq!(
        parse_node_multiplier("香港 2 倍率:0.5"),
        Some(NodeMultiplier::from_milli(500))
    );
    assert_eq!(
        parse_node_multiplier("日本 0.125x"),
        Some(NodeMultiplier::from_milli(125))
    );
    assert_eq!(NodeMultiplier::from_milli(1_500).to_string(), "1.5x");
    assert_eq!(NodeMultiplier::from_milli(2_000).to_string(), "2x");
    assert_eq!(NodeMultiplier::from_milli(250).to_string(), "0.25x");
    assert_eq!(NodeMultiplier::from_milli(125).to_string(), "0.125x");

    let cfg = StatsUsageConfig::default();
    for tricky in [
        "香港 2 倍速",
        "香港 2倍速专线",
        "香港 2 倍率说明",
        "香港 01 倍率说明",
        "香港 00.5x",
        "香港 1.5x.hk",
        "香港 x1.",
        "香港 1.x",
        "香港 0x2",
        "香港 0.5x2",
        "Hysteria2 02",
        "VLESS-XTLS-Reality",
        "ShadowTLSv3",
        "TuicV5 01",
    ] {
        assert_eq!(
            parse_node_multiplier(tricky),
            None,
            "unexpected multiplier match for '{tricky}'"
        );
        assert_eq!(resolve_node_multiplier(tricky, &cfg).0, NodeMultiplier::ONE);
    }
}

#[test]
fn multiplier_parser_handles_modified_beilv_labels_and_spaced_times_signs() {
    assert_eq!(
        parse_node_multiplier("香港 低倍率 2 [0.2x]"),
        Some(NodeMultiplier::from_milli(200))
    );
    assert_eq!(
        parse_node_multiplier("香港 0.5x 低倍率 3"),
        Some(NodeMultiplier::from_milli(500))
    );
    assert_eq!(
        parse_node_multiplier("香港 低倍率:0.2"),
        Some(NodeMultiplier::from_milli(200))
    );
    assert_eq!(
        parse_node_multiplier("香港 高倍率：3"),
        Some(NodeMultiplier::from_milli(3_000))
    );
    for no_mult in [
        "香港 低倍率 2",
        "香港 低倍率-2",
        "高倍率_3",
        "免倍率 01",
        "香港 4 × 4",
        "香港 2 × 0.5",
        "香港 3 × 0.2",
    ] {
        assert_eq!(
            parse_node_multiplier(no_mult),
            None,
            "unexpected multiplier on '{no_mult}'"
        );
    }

    assert_eq!(
        parse_node_multiplier("香港 2 ×0.5"),
        Some(NodeMultiplier::from_milli(500))
    );
    assert_eq!(
        parse_node_multiplier("香港 0.5 ×"),
        Some(NodeMultiplier::from_milli(500))
    );
    assert_eq!(
        parse_node_multiplier("香港 × 0.5"),
        Some(NodeMultiplier::from_milli(500))
    );
    assert_eq!(
        parse_node_multiplier("香港 2× 节点"),
        Some(NodeMultiplier::from_milli(2_000))
    );
}

#[test]
fn provider_baseline_plus_post_anchor_weighted_delta_timeline_valid_failed_rollover_no_double_count_and_no_direct()
 {
    let ts_jan18 = local_ts(d(2026, 1, 18), 10, 0, 0) as u64;
    let ts_jan20 = local_ts(d(2026, 1, 20), 12, 0, 0) as u64;
    let ts_jan21 = local_ts(d(2026, 1, 21), 14, 0, 0) as u64;
    let ts_jan22 = local_ts(d(2026, 1, 22), 16, 0, 0) as u64;
    let ts_jan23 = local_ts(d(2026, 1, 23), 18, 0, 0) as u64;
    let ts_feb16 = local_ts(d(2026, 2, 16), 10, 0, 0) as u64;

    let mut settings = AppSettings {
        active_subscription_id: Some("sub-main".into()),
        subscriptions: vec![SubscriptionMeta {
            id: "sub-main".into(),
            name: "主订阅".into(),
            kind: SubscriptionKind::Remote,
            used_bytes: Some(40 * GIB),
            total_bytes: Some(200 * GIB),
            userinfo_synced_at_unix: Some(ts_jan20),
            usage_sync_error: None,
            ..SubscriptionMeta::default()
        }],
        ..AppSettings::default()
    };
    settings.usage_estimates.insert(
        "sub-main".into(),
        StatsUsageConfig {
            quota_bytes: None,
            reset_day: 15,
            auto_parse_multiplier: true,
            ..StatsUsageConfig::default()
        },
    );

    let usage_cfg = settings.usage_estimate_for(Some("sub-main"));
    let mut sampler = TrafficSampler::new();
    let mut ledger = TrafficLedger::default();

    let snap_hist = ConnectionsSnapshot {
        upload_total: 10 * GIB,
        download_total: 60 * GIB,
        memory: 0,
        connections: vec![
            conn("hist-p", 5 * GIB, 15 * GIB, &["东京 01", "节点选择"]),
            conn("hist-d", 5 * GIB, 45 * GIB, &["DIRECT", "国内直连"]),
        ],
    };
    let WeightedConnectionSampleOutcome::Complete(d_hist) =
        sampler.sample_connections_weighted(&snap_hist, OutboundMode::Rule, Some(&usage_cfg))
    else {
        panic!("expected complete weighted sample");
    };
    assert_eq!(d_hist.split.proxy_total(), 20 * GIB);
    assert_eq!(d_hist.split.direct_total(), 50 * GIB);
    assert_eq!(d_hist.proxy_weighted_bytes, 20 * GIB);
    ledger.record_delta_weighted(
        ts_jan18,
        d_hist.split,
        d_hist.proxy_weighted_bytes,
        Some("sub-main"),
        usage_cfg.reset_day,
    );

    ledger.anchor_provider_subscription("sub-main", 40 * GIB, usage_cfg.reset_day, ts_jan20);
    let summary_t0 = ledger.summarize_with_settings(ts_jan20, &settings);
    let view_t0 = resolve_usage_view(
        settings.subscriptions.first(),
        &usage_cfg,
        None,
        Some(&summary_t0),
        None,
    );
    assert_eq!(view_t0.source_state, UsageSourceState::ProviderData);
    assert_eq!(view_t0.used_bytes, 40 * GIB);
    assert_eq!(view_t0.post_anchor_delta_bytes, 0);
    assert_eq!(view_t0.remaining_bytes, Some(160 * GIB));

    let snap_t1 = ConnectionsSnapshot {
        upload_total: 10 * GIB + 3 * GIB,
        download_total: 60 * GIB + 10 * GIB,
        memory: 0,
        connections: vec![
            conn("hist-p", 5 * GIB, 15 * GIB, &["东京 01", "节点选择"]),
            conn("hist-d", 5 * GIB, 45 * GIB, &["DIRECT", "国内直连"]),
            conn("post-p", GIB, GIB, &["香港 01 2x", "节点选择"]),
            conn("post-d", GIB, 9 * GIB, &["DIRECT", "国内直连"]),
            conn("post-r", GIB, 0, &["REJECT", "广告拦截"]),
        ],
    };
    let WeightedConnectionSampleOutcome::Complete(d_t1) =
        sampler.sample_connections_weighted(&snap_t1, OutboundMode::Rule, Some(&usage_cfg))
    else {
        panic!("expected complete weighted sample at T1");
    };
    assert_eq!(d_t1.split.proxy_total(), 2 * GIB);
    assert_eq!(d_t1.split.direct_total(), 10 * GIB);
    assert_eq!(d_t1.proxy_weighted_bytes, 4 * GIB);
    ledger.record_delta_weighted(
        ts_jan21,
        d_t1.split,
        d_t1.proxy_weighted_bytes,
        Some("sub-main"),
        usage_cfg.reset_day,
    );

    let summary_t1 = ledger.summarize_with_settings(ts_jan21, &settings);
    let view_t1 = resolve_usage_view(
        settings.subscriptions.first(),
        &usage_cfg,
        None,
        Some(&summary_t1),
        None,
    );
    assert_eq!(view_t1.source_state, UsageSourceState::ProviderData);
    assert_eq!(view_t1.used_bytes, 44 * GIB);
    assert_eq!(view_t1.post_anchor_delta_bytes, 4 * GIB);
    assert_eq!(view_t1.remaining_bytes, Some(156 * GIB));

    settings.subscriptions[0].used_bytes = Some(46 * GIB);
    settings.subscriptions[0].userinfo_synced_at_unix = Some(ts_jan22);
    ledger.anchor_provider_subscription("sub-main", 46 * GIB, usage_cfg.reset_day, ts_jan22);
    let summary_t2 = ledger.summarize_with_settings(ts_jan22, &settings);
    let view_t2 = resolve_usage_view(
        settings.subscriptions.first(),
        &usage_cfg,
        None,
        Some(&summary_t2),
        None,
    );
    assert_eq!(view_t2.source_state, UsageSourceState::ProviderData);
    assert_eq!(view_t2.used_bytes, 46 * GIB);
    assert_eq!(view_t2.post_anchor_delta_bytes, 0);

    settings.subscriptions[0].usage_sync_error = Some("订阅链接返回 HTTP 404".into());
    let snap_t3 = ConnectionsSnapshot {
        upload_total: 10 * GIB + 3 * GIB + 3 * GIB,
        download_total: 60 * GIB + 10 * GIB + 9 * GIB,
        memory: 0,
        connections: vec![
            conn("hist-p", 5 * GIB, 15 * GIB, &["东京 01", "节点选择"]),
            conn("hist-d", 5 * GIB, 45 * GIB, &["DIRECT", "国内直连"]),
            conn("post-p", GIB, GIB, &["香港 01 2x", "节点选择"]),
            conn("post-d", GIB, 9 * GIB, &["DIRECT", "国内直连"]),
            conn("post-r", GIB, 0, &["REJECT", "广告拦截"]),
            conn("fail-p", GIB, GIB, &["日本 02 1.5x", "节点选择"]),
            conn("fail-d", 2 * GIB, 8 * GIB, &["DIRECT", "国内直连"]),
        ],
    };
    let WeightedConnectionSampleOutcome::Complete(d_t3) =
        sampler.sample_connections_weighted(&snap_t3, OutboundMode::Rule, Some(&usage_cfg))
    else {
        panic!("expected complete weighted sample at T3");
    };
    assert_eq!(d_t3.proxy_weighted_bytes, 3 * GIB);
    ledger.record_delta_weighted(
        ts_jan23,
        d_t3.split,
        d_t3.proxy_weighted_bytes,
        Some("sub-main"),
        usage_cfg.reset_day,
    );

    let summary_t3 = ledger.summarize_with_settings(ts_jan23, &settings);
    let view_t3 = resolve_usage_view(
        settings.subscriptions.first(),
        &settings.usage_estimate_for(Some("sub-main")),
        None,
        Some(&summary_t3),
        None,
    );
    assert_eq!(view_t3.source_state, UsageSourceState::LocalEstimate);
    assert!(view_t3.is_sync_degraded());
    assert_eq!(view_t3.source_badge_label(), "同步失败 · 本地估算");
    assert_eq!(view_t3.used_bytes, 49 * GIB);
    assert_eq!(view_t3.quota_bytes, Some(200 * GIB));
    assert_eq!(view_t3.remaining_bytes, Some(151 * GIB));
    assert_eq!(
        ledger.subscription_usage["sub-main"].calibration.source,
        LedgerCalibrationSource::ProviderHeader
    );

    let snap_t4 = ConnectionsSnapshot {
        upload_total: 10 * GIB + 3 * GIB + 3 * GIB + 3 * GIB,
        download_total: 60 * GIB + 10 * GIB + 9 * GIB + 8 * GIB,
        memory: 0,
        connections: vec![
            conn("hist-p", 5 * GIB, 15 * GIB, &["东京 01", "节点选择"]),
            conn("hist-d", 5 * GIB, 45 * GIB, &["DIRECT", "国内直连"]),
            conn("post-p", GIB, GIB, &["香港 01 2x", "节点选择"]),
            conn("post-d", GIB, 9 * GIB, &["DIRECT", "国内直连"]),
            conn("post-r", GIB, 0, &["REJECT", "广告拦截"]),
            conn("fail-p", GIB, GIB, &["日本 02 1.5x", "节点选择"]),
            conn("fail-d", 2 * GIB, 8 * GIB, &["DIRECT", "国内直连"]),
            conn("new-cycle-p", GIB, 2 * GIB, &["香港 01 2x", "节点选择"]),
            conn("new-cycle-d", 2 * GIB, 6 * GIB, &["DIRECT", "国内直连"]),
        ],
    };
    let WeightedConnectionSampleOutcome::Complete(d_t4) =
        sampler.sample_connections_weighted(&snap_t4, OutboundMode::Rule, Some(&usage_cfg))
    else {
        panic!("expected complete weighted sample at T4");
    };
    assert_eq!(d_t4.proxy_weighted_bytes, 6 * GIB);
    ledger.record_delta_weighted(
        ts_feb16,
        d_t4.split,
        d_t4.proxy_weighted_bytes,
        Some("sub-main"),
        usage_cfg.reset_day,
    );
    let summary_t4 = ledger.summarize_with_settings(ts_feb16, &settings);
    let view_t4 = resolve_usage_view(
        settings.subscriptions.first(),
        &usage_cfg,
        None,
        Some(&summary_t4),
        None,
    );
    assert_eq!(view_t4.source_state, UsageSourceState::LocalEstimate);
    assert_eq!(view_t4.cycle_key, "2026-02-15");
    assert_eq!(view_t4.used_bytes, 6 * GIB);
    assert_eq!(view_t4.quota_bytes, Some(200 * GIB));
}

#[test]
fn bootstrap_zero_x_free_node_is_scoped_and_preserves_zero_weighted_bytes() {
    use meowoo_model::BOOTSTRAP_RULE_SCOPE;

    let ts = local_ts(d(2026, 12, 18), 12, 0, 0) as u64;
    let mut settings = AppSettings::default();
    settings.usage_estimates.insert(
        BOOTSTRAP_RULE_SCOPE.into(),
        StatsUsageConfig {
            quota_bytes: Some(100 * GIB),
            reset_day: 1,
            auto_parse_multiplier: true,
            ..Default::default()
        },
    );
    let usage_cfg = settings.usage_estimate_for(None);
    let mut sampler = TrafficSampler::new();
    let mut ledger = TrafficLedger::default();

    let snap = ConnectionsSnapshot {
        upload_total: 2 * GIB,
        download_total: 8 * GIB,
        memory: 0,
        connections: vec![conn(
            "free-1",
            2 * GIB,
            8 * GIB,
            &["下载专用 0x", "节点选择"],
        )],
    };
    let WeightedConnectionSampleOutcome::Complete(sampled) =
        sampler.sample_connections_weighted(&snap, OutboundMode::Rule, Some(&usage_cfg))
    else {
        panic!("expected complete sample");
    };
    assert_eq!(sampled.split.proxy_total(), 10 * GIB);
    assert_eq!(sampled.proxy_weighted_bytes, 0);

    ledger.record_delta_weighted(
        ts,
        sampled.split,
        sampled.proxy_weighted_bytes,
        Some(BOOTSTRAP_RULE_SCOPE),
        usage_cfg.reset_day,
    );
    let summary = ledger.summarize_with_settings(ts, &settings);
    let view = resolve_usage_view(None, &usage_cfg, None, Some(&summary), Some(&snap));
    assert_eq!(view.raw_proxy_bytes, 10 * GIB);
    assert_eq!(view.weighted_proxy_bytes, 0);
    assert_eq!(view.used_bytes, 0);
}

#[test]
fn unanchored_record_never_accumulates_delta_or_double_counts_provider_metadata() {
    let ts_dec = local_ts(d(2026, 12, 10), 12, 0, 0) as u64;
    let ts_jan = local_ts(d(2027, 1, 10), 12, 0, 0) as u64;
    let mut ledger = TrafficLedger::default();

    let raw = meowoo_model::TrafficSplitBytes {
        proxy_down: 10 * GIB,
        ..Default::default()
    };
    ledger.record_delta_weighted(ts_dec, raw, 10 * GIB, Some("sub-a"), 1);
    ledger.record_delta_weighted(ts_jan, raw, 10 * GIB, Some("sub-a"), 1);
    assert_eq!(
        ledger.subscription_usage["sub-a"]
            .calibration
            .delta_since_calibration_bytes,
        0,
        "unanchored records (calibrated_at_unix == 0) must never accumulate delta_since_calibration_bytes"
    );

    ledger
        .subscription_usage
        .get_mut("sub-a")
        .expect("sub-a record")
        .calibration
        .delta_since_calibration_bytes = 50 * GIB;
    let meta = SubscriptionMeta {
        id: "sub-a".into(),
        name: "Sub A".into(),
        kind: SubscriptionKind::Remote,
        used_bytes: Some(40 * GIB),
        total_bytes: Some(200 * GIB),
        userinfo_synced_at_unix: Some(ts_jan),
        ..Default::default()
    };
    let summary = ledger.summarize(ts_jan, std::slice::from_ref(&meta), Some("sub-a"));
    let sub_sum = &summary.subscription_usages["sub-a"];
    assert_eq!(sub_sum.calibration.delta_since_calibration_bytes, 0);
    assert_eq!(
        sub_sum.estimated_used_bytes,
        40 * GIB,
        "stale unanchored delta must never be double-added onto meta.used_bytes"
    );

    ledger.record_delta_weighted(ts_jan + 60, raw, 10 * GIB, Some("sub-a"), 1);
    assert_eq!(
        ledger.subscription_usage["sub-a"]
            .calibration
            .delta_since_calibration_bytes,
        0
    );
}

#[test]
fn settings_reset_day_always_takes_precedence_across_anchor_record_and_summarize() {
    let ts_dec16 = local_ts(d(2026, 12, 16), 12, 0, 0) as u64;
    let ts_jan02 = local_ts(d(2027, 1, 2), 12, 0, 0) as u64;
    let ts_jan16 = local_ts(d(2027, 1, 16), 12, 0, 0) as u64;

    let mut ledger = TrafficLedger::default();
    ledger.anchor_provider_subscription("sub-r", 30 * GIB, 1, ts_dec16);
    assert_eq!(ledger.subscription_usage["sub-r"].config.reset_day, Some(1));
    assert_eq!(
        ledger.subscription_usage["sub-r"]
            .calibration
            .cycle_key
            .as_deref(),
        Some("2026-12-01")
    );

    let mut settings = AppSettings {
        active_subscription_id: Some("sub-r".into()),
        subscriptions: vec![SubscriptionMeta {
            id: "sub-r".into(),
            used_bytes: Some(30 * GIB),
            total_bytes: Some(200 * GIB),
            userinfo_synced_at_unix: Some(ts_dec16),
            ..Default::default()
        }],
        ..Default::default()
    };
    settings.usage_estimates.insert(
        "sub-r".into(),
        StatsUsageConfig {
            reset_day: 15,
            ..Default::default()
        },
    );

    let sum_jan02 = ledger.summarize_with_settings(ts_jan02, &settings);
    let sub_jan02 = &sum_jan02.subscription_usages["sub-r"];
    assert_eq!(sub_jan02.current_cycle_key.as_deref(), Some("2026-12-15"));
    assert!(
        sub_jan02.calibration_in_current_cycle,
        "settings reset_day=15 must treat Dec 16 anchor as in-cycle on Jan 2"
    );

    let delta = meowoo_model::TrafficSplitBytes {
        proxy_down: 5 * GIB,
        ..Default::default()
    };
    ledger.record_delta_weighted(ts_jan02, delta, 5 * GIB, Some("sub-r"), 15);
    assert_eq!(
        ledger.subscription_usage["sub-r"].config.reset_day,
        Some(15)
    );
    assert_eq!(
        ledger.subscription_usage["sub-r"]
            .calibration
            .cycle_key
            .as_deref(),
        Some("2026-12-15")
    );
    assert_eq!(
        ledger.subscription_usage["sub-r"]
            .calibration
            .delta_since_calibration_bytes,
        5 * GIB
    );

    ledger.record_delta_weighted(ts_jan16, delta, 5 * GIB, Some("sub-r"), 15);
    assert_eq!(
        ledger.subscription_usage["sub-r"]
            .calibration
            .delta_since_calibration_bytes,
        5 * GIB
    );

    ledger.anchor_provider_subscription("sub-r", 10 * GIB, 20, ts_jan16);
    assert_eq!(
        ledger.subscription_usage["sub-r"].config.reset_day,
        Some(20)
    );
    assert_eq!(
        ledger.subscription_usage["sub-r"]
            .calibration
            .cycle_key
            .as_deref(),
        Some("2026-12-20")
    );
}

#[test]
fn sampler_skew_debt_prevents_pure_direct_leakage_into_proxy_and_handles_dedup_and_id_reuse() {
    use std::collections::BTreeMap;

    use meowoo_model::{ProxyTrafficTotals, StatisticsSnapshot};

    let mut sampler = TrafficSampler::new();
    let cfg = StatsUsageConfig::default();

    let snap1 = ConnectionsSnapshot {
        upload_total: 0,
        download_total: 600,
        memory: 0,
        connections: vec![
            conn("d1", 0, 1_000, &["DIRECT", "国内直连"]),
            conn("d1", 0, 400, &["DIRECT", "国内直连"]),
        ],
    };
    let WeightedConnectionSampleOutcome::Complete(d1) =
        sampler.sample_connections_weighted(&snap1, OutboundMode::Rule, Some(&cfg))
    else {
        panic!("expected Complete on skewed tick 1");
    };
    assert_eq!(d1.split.direct_down, 1_000);
    assert_eq!(d1.split.proxy_down, 0);
    assert_eq!(d1.proxy_weighted_bytes, 0);

    let snap2 = ConnectionsSnapshot {
        upload_total: 0,
        download_total: 1_000,
        memory: 0,
        connections: vec![],
    };
    let WeightedConnectionSampleOutcome::Complete(d2) =
        sampler.sample_connections_weighted(&snap2, OutboundMode::Rule, Some(&cfg))
    else {
        panic!("skew catch-up must cancel debt cleanly without requesting fallback");
    };
    assert_eq!(d2.split.direct_down, 0);
    assert_eq!(d2.split.proxy_down, 0);
    assert_eq!(d2.proxy_weighted_bytes, 0);

    let snap3 = ConnectionsSnapshot {
        upload_total: 0,
        download_total: 1_600,
        memory: 0,
        connections: vec![conn("d2", 0, 1_000, &["PASS"])],
    };
    let WeightedConnectionSampleOutcome::Complete(d3) =
        sampler.sample_connections_weighted(&snap3, OutboundMode::Rule, Some(&cfg))
    else {
        panic!("expected Complete on skewed tick 3");
    };
    assert_eq!(d3.split.direct_down, 1_000);
    assert_eq!(d3.split.proxy_down, 0);

    let snap4 = ConnectionsSnapshot {
        upload_total: 0,
        download_total: 2_200,
        memory: 0,
        connections: vec![],
    };
    let WeightedConnectionSampleOutcome::NeedsStatisticsFallback(pending) =
        sampler.sample_connections_weighted(&snap4, OutboundMode::Rule, Some(&cfg))
    else {
        panic!("expected NeedsStatisticsFallback for the 200B short-lived proxy");
    };
    let mut proxies = BTreeMap::new();
    proxies.insert(
        "DIRECT".into(),
        ProxyTrafficTotals {
            upload: 0,
            download: 1_000,
        },
    );
    proxies.insert(
        "PASS".into(),
        ProxyTrafficTotals {
            upload: 0,
            download: 1_000,
        },
    );
    let stats = StatisticsSnapshot {
        upload_total: 0,
        download_total: 2_200,
        proxies,
    };
    let d4 = sampler.resolve_with_statistics_weighted(pending, Some(&stats));
    assert_eq!(d4.split.direct_down, 0);
    assert_eq!(d4.split.proxy_down, 200, "only real 200B short-lived proxy");
    assert_eq!(d4.proxy_weighted_bytes, 200);

    let snap5a = ConnectionsSnapshot {
        upload_total: 500,
        download_total: 3_200,
        memory: 0,
        connections: vec![conn("reused", 500, 1_000, &["香港 01 2x", "节点选择"])],
    };
    let WeightedConnectionSampleOutcome::Complete(d5a) =
        sampler.sample_connections_weighted(&snap5a, OutboundMode::Rule, Some(&cfg))
    else {
        panic!("expected Complete on tick 5a");
    };
    assert_eq!(d5a.split.proxy_up, 500);
    assert_eq!(d5a.split.proxy_down, 1_000);
    assert_eq!(d5a.proxy_weighted_bytes, 3_000);

    let snap5b = ConnectionsSnapshot {
        upload_total: 700,
        download_total: 4_700,
        memory: 0,
        connections: vec![conn("reused", 200, 1_500, &["香港 01 2x", "节点选择"])],
    };
    let WeightedConnectionSampleOutcome::Complete(d5b) =
        sampler.sample_connections_weighted(&snap5b, OutboundMode::Rule, Some(&cfg))
    else {
        panic!("expected Complete on tick 5b");
    };
    assert_eq!(d5b.split.proxy_up, 200);
    assert_eq!(d5b.split.proxy_down, 1_500);
    assert_eq!(d5b.proxy_weighted_bytes, 3_400);
}

#[test]
fn unified_routing_classification_excludes_dns_global_empty_and_never_double_counts_split_total() {
    use meowoo_model::{
        StatsRange, TrafficCategory, build_split_period_from_accounting, classify_connection_route,
        classify_proxy_name,
    };

    assert_eq!(classify_proxy_name("PASS"), TrafficCategory::Direct);
    assert_eq!(classify_proxy_name("PASS-RULE"), TrafficCategory::Direct);
    assert_eq!(classify_proxy_name("COMPATIBLE"), TrafficCategory::Direct);
    assert_eq!(classify_proxy_name("DNS"), TrafficCategory::Unattributed);
    assert_eq!(classify_proxy_name("GLOBAL"), TrafficCategory::Unattributed);
    assert_eq!(classify_proxy_name(""), TrafficCategory::Unattributed);

    let ts = local_ts(d(2026, 12, 18), 12, 0, 0) as u64;
    let snap = ConnectionsSnapshot {
        upload_total: 0,
        download_total: 2_600,
        memory: 0,
        connections: vec![
            conn("p1", 0, 1_000, &["香港 01 2x", "节点选择"]),
            conn("d1", 0, 400, &["DIRECT"]),
            conn("d2", 0, 300, &["PASS-RULE"]),
            conn("d3", 0, 200, &["COMPATIBLE"]),
            conn("r1", 0, 100, &["REJECT-DROP"]),
            conn("u1", 0, 250, &["DNS"]),
            conn("u2", 0, 200, &["GLOBAL"]),
            conn("u3", 0, 150, &[]),
        ],
    };
    assert_eq!(
        classify_connection_route(&snap.connections[2]),
        TrafficCategory::Direct
    );
    assert_eq!(
        classify_connection_route(&snap.connections[5]),
        TrafficCategory::Unattributed
    );
    assert_eq!(
        classify_connection_route(&snap.connections[7]),
        TrafficCategory::Unattributed
    );

    let cfg = StatsUsageConfig::default();
    let mut sampler = TrafficSampler::new();
    let WeightedConnectionSampleOutcome::Complete(sampled) =
        sampler.sample_connections_weighted(&snap, OutboundMode::Rule, Some(&cfg))
    else {
        panic!("expected Complete sample");
    };
    assert_eq!(sampled.split.proxy_down, 1_000);
    assert_eq!(sampled.split.direct_down, 900);
    assert_eq!(sampled.proxy_weighted_bytes, 2_000);

    let mut ledger = TrafficLedger::default();
    ledger.record_delta_weighted(
        ts,
        sampled.split,
        sampled.proxy_weighted_bytes,
        Some("sub-1"),
        1,
    );
    let summary = ledger.summarize(ts, &[], Some("sub-1"));
    let period = build_split_period_from_accounting(StatsRange::Today, &summary, &snap);
    assert_eq!(period.proxy_bytes, 1_000);
    assert_eq!(period.direct_bytes, 900);
    assert_eq!(period.unclassified_bytes, 600);
    assert_eq!(
        period.total_bytes, 2_500,
        "proxy(1000) + direct(900) + unclassified(600) must equal 2500 with zero double-counting"
    );
    let share_sum =
        period.proxy_share_pct() + period.direct_share_pct() + period.unclassified_share_pct();
    assert!((share_sum - 100.0).abs() < 1e-6);
}
