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
    *settings.usage_estimate_mut(Some("sub-main")) = StatsUsageConfig {
        quota_bytes: None,
        reset_day: 15,
        auto_parse_multiplier: true,
        ..StatsUsageConfig::default()
    };

    let usage_cfg = settings.usage_estimate_for(Some("sub-main"));
    let mut sampler = TrafficSampler::new();
    let mut ledger = TrafficLedger::default();

    let snap_hist = ConnectionsSnapshot {
        rates_sampled: false,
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
        rates_sampled: false,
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
        rates_sampled: false,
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
        rates_sampled: false,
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
    *settings.usage_estimate_mut(None) = StatsUsageConfig {
        quota_bytes: Some(100 * GIB),
        reset_day: 1,
        auto_parse_multiplier: true,
        ..Default::default()
    };
    let usage_cfg = settings.usage_estimate_for(None);
    let mut sampler = TrafficSampler::new();
    let mut ledger = TrafficLedger::default();

    let snap = ConnectionsSnapshot {
        rates_sampled: false,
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
    *settings.usage_estimate_mut(Some("sub-r")) = StatsUsageConfig {
        reset_day: 15,
        ..Default::default()
    };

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
        rates_sampled: false,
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
        rates_sampled: false,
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
        rates_sampled: false,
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
        rates_sampled: false,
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
        rates_sampled: false,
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
        rates_sampled: false,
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
        rates_sampled: false,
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
    assert_eq!(sampled.unclassified_bytes, 600);
    ledger.record_sample(ts, sampled, Some("sub-1"), 1, Default::default(), 0);
    let summary = ledger.summarize(ts, &[], Some("sub-1"));
    let period = build_split_period_from_accounting(StatsRange::Today, &summary, &snap);
    assert_eq!(period.proxy_bytes, 1_000);
    assert_eq!(period.direct_bytes, 900);
    assert_eq!(period.unclassified_bytes, 600);
    let closed = build_split_period_from_accounting(
        StatsRange::Today,
        &summary,
        &ConnectionsSnapshot::default(),
    );
    assert_eq!(closed.total_bytes, period.total_bytes);
    assert_eq!(closed.unclassified_bytes, 600);
    assert_eq!(
        period.total_bytes, 2_500,
        "proxy(1000) + direct(900) + unclassified(600) must equal 2500 with zero double-counting"
    );
    let share_sum =
        period.proxy_share_pct() + period.direct_share_pct() + period.unclassified_share_pct();
    assert!((share_sum - 100.0).abs() < 1e-6);
}

#[test]
fn manual_calibration_scenarios_a_b_c_d_billing_curve_persistence_and_provider_takeover() {
    use meowoo_model::format::format_bytes;
    use meowoo_model::{UsageAnchorSource, UsageNodeBreakdownScope};

    const MIB: u64 = 1_048_576;
    const KIB: u64 = 1_024;

    let ts_dec15 = local_ts(d(2026, 12, 15), 10, 0, 0) as u64;
    let ts_dec16 = local_ts(d(2026, 12, 16), 14, 0, 0) as u64;
    let ts_dec17_pre = local_ts(d(2026, 12, 17), 9, 0, 0) as u64;
    let ts_dec17_cal = local_ts(d(2026, 12, 17), 12, 0, 0) as u64;
    let ts_dec17_post = local_ts(d(2026, 12, 17), 12, 15, 0) as u64;
    let ts_dec18 = local_ts(d(2026, 12, 18), 11, 0, 0) as u64;
    let ts_dec19 = local_ts(d(2026, 12, 19), 11, 0, 0) as u64;
    let ts_dec20 = local_ts(d(2026, 12, 20), 11, 0, 0) as u64;
    let ts_dec21 = local_ts(d(2026, 12, 21), 11, 0, 0) as u64;
    let ts_jan02 = local_ts(d(2027, 1, 2), 11, 0, 0) as u64;

    let quota_150g = 150 * GIB;
    let cal_78_8g = (78.8 * GIB as f64).round() as u64;
    let local_6_98g = (6.98 * GIB as f64).round() as u64;

    let mut settings = AppSettings {
        active_subscription_id: Some("sub-a".into()),
        subscriptions: vec![
            SubscriptionMeta {
                id: "sub-a".into(),
                name: "主力订阅".into(),
                kind: SubscriptionKind::Remote,
                used_bytes: None,
                total_bytes: Some(quota_150g),
                usage_sync_error: Some("订阅链接返回 HTTP 403".into()),
                ..SubscriptionMeta::default()
            },
            SubscriptionMeta {
                id: "sub-b".into(),
                name: "备用订阅".into(),
                kind: SubscriptionKind::LocalFile,
                ..SubscriptionMeta::default()
            },
        ],
        ..AppSettings::default()
    };
    *settings.usage_estimate_mut(Some("sub-a")) = StatsUsageConfig {
        quota_bytes: Some(quota_150g),
        reset_day: 1,
        auto_parse_multiplier: true,
        ..StatsUsageConfig::default()
    };
    *settings.usage_estimate_mut(Some("sub-b")) = StatsUsageConfig {
        quota_bytes: Some(100 * GIB),
        reset_day: 1,
        auto_parse_multiplier: true,
        ..StatsUsageConfig::default()
    };

    let cfg_a = settings.usage_estimate_for(Some("sub-a"));
    let mut sampler = TrafficSampler::new();
    let mut ledger = TrafficLedger::default();

    let part1 = 2 * GIB;
    let part2 = 3 * GIB;
    let part3 = local_6_98g - part1 - part2;
    for (ts, bytes) in [(ts_dec15, part1), (ts_dec16, part2), (ts_dec17_pre, part3)] {
        ledger.record_delta_weighted(
            ts,
            meowoo_model::TrafficSplitBytes {
                proxy_down: bytes,
                ..Default::default()
            },
            bytes,
            Some("sub-a"),
            1,
        );
    }

    ledger.calibrate_subscription("sub-a", cal_78_8g, ts_dec17_cal);
    let active_conns_182m = ConnectionsSnapshot {
        rates_sampled: false,
        upload_total: 22 * MIB,
        download_total: 160 * MIB,
        memory: 0,
        connections: vec![conn(
            "act-1",
            22 * MIB,
            160 * MIB,
            &["洛杉矶 01", "节点选择"],
        )],
    };

    let sum_a = ledger.summarize_with_settings(ts_dec17_cal, &settings);
    let view_a = resolve_usage_view(
        settings.subscriptions.first(),
        &cfg_a,
        None,
        Some(&sum_a),
        Some(&active_conns_182m),
    );
    assert_eq!(view_a.used_bytes, cal_78_8g);
    assert_eq!(format_bytes(view_a.used_bytes), "78.80 GB");
    assert_eq!(
        format_bytes(view_a.remaining_bytes.expect("remaining")),
        "71.20 GB"
    );
    assert_eq!(format!("{:.1}%", view_a.usage_pct.expect("pct")), "52.5%");
    assert_eq!(view_a.post_anchor_delta_bytes, 0);
    assert_eq!(view_a.anchor_baseline_bytes, Some(cal_78_8g));
    assert_eq!(view_a.anchor_source, UsageAnchorSource::ManualCalibration);
    assert!(view_a.is_manual_calibrated());
    assert!(!view_a.is_sync_degraded());
    assert_eq!(view_a.source_badge_label(), "手动校准");
    assert_eq!(view_a.sync_error.as_deref(), Some("订阅链接返回 HTTP 403"));
    assert!(
        view_a
            .calibration_label
            .as_deref()
            .is_some_and(|l| l.contains("手动校准已生效")),
        "unexpected label: {:?}",
        view_a.calibration_label
    );
    assert_eq!(view_a.raw_proxy_bytes, local_6_98g);
    assert_eq!(view_a.weighted_proxy_bytes, local_6_98g);
    assert_eq!(
        view_a.node_breakdown_scope,
        UsageNodeBreakdownScope::ActiveConnections
    );
    assert_eq!(view_a.node_breakdown.len(), 1);
    assert_eq!(view_a.node_breakdown[0].raw_bytes, 182 * MIB);

    let delta_988k = 988 * KIB;
    ledger.record_delta_weighted(
        ts_dec17_post,
        meowoo_model::TrafficSplitBytes {
            proxy_down: delta_988k,
            ..Default::default()
        },
        delta_988k,
        Some("sub-a"),
        1,
    );
    let sum_d = ledger.summarize_with_settings(ts_dec17_post, &settings);
    let view_d = resolve_usage_view(
        settings.subscriptions.first(),
        &cfg_a,
        None,
        Some(&sum_d),
        Some(&active_conns_182m),
    );
    assert_eq!(view_d.cycle_days, 31);
    assert_eq!(view_d.elapsed_days, 17);
    assert_eq!(view_d.post_anchor_delta_bytes, delta_988k);
    assert_eq!(format_bytes(view_d.projected_end_bytes), "143.70 GB");
    assert_eq!(view_d.curve.points.len(), 17);
    assert!(
        view_d.curve.points[..16].iter().all(Option::is_none),
        "pre-anchor days must stay blank instead of scaling 6.98 GB up to 78.8 GB: {:?}",
        view_d.curve.points
    );
    assert_eq!(view_d.curve.anchor_day_index, Some(16));
    assert_eq!(view_d.curve.anchor_baseline_bytes, Some(cal_78_8g));
    assert_eq!(view_d.curve.points[16], Some(cal_78_8g + delta_988k));
    assert!(view_d.curve.has_pre_anchor_gap());

    ledger.calibrate_subscription("sub-a", cal_78_8g, ts_dec17_post);
    fn feed_snap(
        sampler: &mut TrafficSampler,
        ledger: &mut TrafficLedger,
        cfg: &StatsUsageConfig,
        ts: u64,
        snap: ConnectionsSnapshot,
    ) {
        let WeightedConnectionSampleOutcome::Complete(sampled) =
            sampler.sample_connections_weighted(&snap, OutboundMode::Rule, Some(cfg))
        else {
            panic!("expected Complete weighted sample");
        };
        ledger.record_delta_weighted(
            ts,
            sampled.split,
            sampled.proxy_weighted_bytes,
            Some("sub-a"),
            1,
        );
    }

    feed_snap(
        &mut sampler,
        &mut ledger,
        &cfg_a,
        ts_dec18,
        ConnectionsSnapshot {
            rates_sampled: false,
            upload_total: 0,
            download_total: GIB,
            memory: 0,
            connections: vec![conn("c1", 0, GIB, &["美国 01", "节点选择"])],
        },
    );
    let view_b1 = resolve_usage_view(
        settings.subscriptions.first(),
        &cfg_a,
        None,
        Some(&ledger.summarize_with_settings(ts_dec18, &settings)),
        None,
    );
    assert_eq!(view_b1.used_bytes, cal_78_8g + GIB);
    assert_eq!(format_bytes(view_b1.used_bytes), "79.80 GB");

    feed_snap(
        &mut sampler,
        &mut ledger,
        &cfg_a,
        ts_dec19,
        ConnectionsSnapshot {
            rates_sampled: false,
            upload_total: 0,
            download_total: 2 * GIB,
            memory: 0,
            connections: vec![
                conn("c1", 0, GIB, &["美国 01", "节点选择"]),
                conn("c2", 0, GIB, &["香港 01 · 2x", "节点选择"]),
            ],
        },
    );
    let view_b2 = resolve_usage_view(
        settings.subscriptions.first(),
        &cfg_a,
        None,
        Some(&ledger.summarize_with_settings(ts_dec19, &settings)),
        None,
    );
    assert_eq!(view_b2.used_bytes, cal_78_8g + 3 * GIB);
    assert_eq!(format_bytes(view_b2.used_bytes), "81.80 GB");

    feed_snap(
        &mut sampler,
        &mut ledger,
        &cfg_a,
        ts_dec20,
        ConnectionsSnapshot {
            rates_sampled: false,
            upload_total: 0,
            download_total: 3 * GIB,
            memory: 0,
            connections: vec![
                conn("c1", 0, GIB, &["美国 01", "节点选择"]),
                conn("c2", 0, GIB, &["香港 01 · 2x", "节点选择"]),
                conn("c3", 0, GIB, &["新加坡 01 · 0.5x", "节点选择"]),
            ],
        },
    );
    feed_snap(
        &mut sampler,
        &mut ledger,
        &cfg_a,
        ts_dec20 + 60,
        ConnectionsSnapshot {
            rates_sampled: false,
            upload_total: 0,
            download_total: 8 * GIB,
            memory: 0,
            connections: vec![
                conn("c1", 0, GIB, &["美国 01", "节点选择"]),
                conn("c2", 0, GIB, &["香港 01 · 2x", "节点选择"]),
                conn("c3", 0, GIB, &["新加坡 01 · 0.5x", "节点选择"]),
                conn("d1", 0, 5 * GIB, &["DIRECT", "国内直连"]),
            ],
        },
    );
    let view_b4 = resolve_usage_view(
        settings.subscriptions.first(),
        &cfg_a,
        None,
        Some(&ledger.summarize_with_settings(ts_dec20 + 60, &settings)),
        None,
    );
    let delta_3_5g = 3 * GIB + 512 * MIB;
    assert_eq!(view_b4.post_anchor_delta_bytes, delta_3_5g);
    assert_eq!(format_bytes(view_b4.post_anchor_delta_bytes), "3.50 GB");
    assert_eq!(view_b4.used_bytes, cal_78_8g + delta_3_5g);
    assert_eq!(format_bytes(view_b4.used_bytes), "82.30 GB");
    assert!(view_b4.curve.points[..16].iter().all(Option::is_none));
    assert_eq!(view_b4.curve.points[16], Some(cal_78_8g));
    assert_eq!(view_b4.curve.points[17], Some(cal_78_8g + GIB));
    assert_eq!(view_b4.curve.points[18], Some(cal_78_8g + 3 * GIB));
    assert_eq!(view_b4.curve.points[19], Some(cal_78_8g + delta_3_5g));

    ledger.calibrate_subscription("sub-a", 90 * GIB, ts_dec21);
    let sum_c1 = ledger.summarize_with_settings(ts_dec21, &settings);
    let view_c1 = resolve_usage_view(
        settings.subscriptions.first(),
        &cfg_a,
        None,
        Some(&sum_c1),
        None,
    );
    assert_eq!(view_c1.used_bytes, 90 * GIB);
    assert_eq!(view_c1.post_anchor_delta_bytes, 0);
    assert!(view_c1.raw_proxy_bytes > local_6_98g);

    let mut restored_ledger = ledger.clone();
    sampler.reset_for_core_restart();

    restored_ledger.record_delta_weighted(
        ts_dec21 + 60,
        meowoo_model::TrafficSplitBytes {
            proxy_down: 2 * GIB,
            ..Default::default()
        },
        2 * GIB,
        Some("sub-b"),
        1,
    );
    let WeightedConnectionSampleOutcome::Complete(post_restart) = sampler
        .sample_connections_weighted(
            &ConnectionsSnapshot {
                rates_sampled: false,
                upload_total: 0,
                download_total: GIB,
                memory: 0,
                connections: vec![conn("after-restart", 0, GIB, &["日本 01", "节点选择"])],
            },
            OutboundMode::Rule,
            Some(&cfg_a),
        )
    else {
        panic!("expected Complete after core restart");
    };
    restored_ledger.record_delta_weighted(
        ts_dec21 + 120,
        post_restart.split,
        post_restart.proxy_weighted_bytes,
        Some("sub-a"),
        1,
    );
    let sum_c2 = restored_ledger.summarize_with_settings(ts_dec21 + 120, &settings);
    let view_c_a = resolve_usage_view(
        settings.subscriptions.first(),
        &cfg_a,
        None,
        Some(&sum_c2),
        None,
    );
    let cfg_b = settings.usage_estimate_for(Some("sub-b"));
    let view_c_b = resolve_usage_view(
        settings.subscriptions.get(1),
        &cfg_b,
        None,
        Some(&sum_c2),
        None,
    );
    assert_eq!(view_c_a.used_bytes, 91 * GIB);
    assert_eq!(view_c_a.post_anchor_delta_bytes, GIB);
    assert_eq!(view_c_b.used_bytes, 2 * GIB);
    assert_eq!(view_c_b.anchor_baseline_bytes, None);

    restored_ledger.record_delta_weighted(
        ts_jan02,
        meowoo_model::TrafficSplitBytes {
            proxy_down: 4 * GIB,
            ..Default::default()
        },
        4 * GIB,
        Some("sub-a"),
        1,
    );
    let sum_next_cycle = restored_ledger.summarize_with_settings(ts_jan02, &settings);
    let view_next_cycle = resolve_usage_view(
        settings.subscriptions.first(),
        &cfg_a,
        None,
        Some(&sum_next_cycle),
        None,
    );
    assert_eq!(view_next_cycle.cycle_key, "2027-01-01");
    assert_eq!(view_next_cycle.anchor_source, UsageAnchorSource::None);
    assert_eq!(view_next_cycle.anchor_baseline_bytes, None);
    assert_eq!(view_next_cycle.post_anchor_delta_bytes, 0);
    assert_eq!(view_next_cycle.used_bytes, 4 * GIB);

    let ts_sync = ts_jan02 + 300;
    settings.subscriptions[0].usage_sync_error = None;
    settings.subscriptions[0].used_bytes = Some(12 * GIB);
    settings.subscriptions[0].userinfo_synced_at_unix = Some(ts_sync);
    restored_ledger.anchor_provider_subscription("sub-a", 12 * GIB, 1, ts_sync);
    let sum_recovered = restored_ledger.summarize_with_settings(ts_sync, &settings);
    let view_recovered = resolve_usage_view(
        settings.subscriptions.first(),
        &cfg_a,
        None,
        Some(&sum_recovered),
        None,
    );
    assert_eq!(view_recovered.source_state, UsageSourceState::ProviderData);
    assert_eq!(
        view_recovered.anchor_source,
        UsageAnchorSource::ProviderSync
    );
    assert_eq!(view_recovered.source_badge_label(), "机场数据");
    assert_eq!(view_recovered.used_bytes, 12 * GIB);
    assert_eq!(view_recovered.post_anchor_delta_bytes, 0);
}

#[test]
fn partial_and_settings_only_calibrations_recover_weighted_days_without_rebilling() {
    use meowoo_model::{TrafficSplitBytes, UsageCalibration};

    let start = d(2026, 12, 14).start_local_secs() as u64;
    let scope = AppSettings::rule_scope_key(None);
    let mut ledger = TrafficLedger::default();
    let mut settings = AppSettings::default();
    let cfg = settings.usage_estimate_mut(None);
    cfg.quota_bytes = Some(150 * GIB);
    cfg.reset_day = 1;
    let record = |ledger: &mut TrafficLedger, day: u64, weighted| {
        ledger.record_delta_weighted(
            start + day * 86_400,
            TrafficSplitBytes {
                proxy_down: GIB,
                ..Default::default()
            },
            weighted,
            Some(scope),
            1,
        );
    };
    record(&mut ledger, 0, 7 * GIB);
    ledger.calibrate_subscription(scope, 40 * GIB, start);
    record(&mut ledger, 0, GIB);
    record(&mut ledger, 1, 3 * GIB);
    record(&mut ledger, 2, 2 * GIB);
    ledger
        .subscription_usage
        .get_mut(scope)
        .expect("scope")
        .calibration
        .post_calibration_daily_weighted
        .clear();
    record(&mut ledger, 3, GIB);
    let now = start + 3 * 86_400;
    let expected = [41, 44, 46, 47].map(|gb| Some(gb * GIB));
    let summary = ledger.summarize_with_settings(now, &settings);
    let view = resolve_usage_view(
        None,
        &settings.usage_estimate_for(None),
        None,
        Some(&summary),
        None,
    );
    assert_eq!(&view.curve.points[13..], &expected);

    ledger.reset_subscription_calibration(scope, now);
    settings.usage_estimate_mut(None).calibration = Some(UsageCalibration {
        cycle_key: "2026-12-01".into(),
        calibrated_used_bytes: 40 * GIB,
        baseline_weighted_bytes: 7 * GIB,
        updated_label: "刚刚".into(),
        anchored_at_unix: start,
    });
    let summary = ledger.summarize_with_settings(now, &settings);
    let view = resolve_usage_view(
        None,
        &settings.usage_estimate_for(None),
        None,
        Some(&summary),
        None,
    );
    assert_eq!(&view.curve.points[13..], &expected);
    assert_ne!(view.anchor_updated_label.as_deref(), Some("刚刚"));
}

#[test]
fn unanchored_local_estimate_and_zero_traffic_curves_never_fabricate_history() {
    use meowoo_model::UsageAnchorSource;

    let ts_dec16 = local_ts(d(2026, 12, 16), 12, 0, 0) as u64;
    let ts_dec17 = local_ts(d(2026, 12, 17), 12, 0, 0) as u64;

    let settings = AppSettings {
        active_subscription_id: Some("local-only".into()),
        subscriptions: vec![SubscriptionMeta {
            id: "local-only".into(),
            name: "Local Only".into(),
            kind: SubscriptionKind::LocalFile,
            ..Default::default()
        }],
        ..Default::default()
    };
    let cfg = StatsUsageConfig {
        quota_bytes: Some(100 * GIB),
        reset_day: 1,
        auto_parse_multiplier: true,
        ..Default::default()
    };

    let empty_ledger = TrafficLedger::default();
    let zero_sum = empty_ledger.summarize_with_settings(ts_dec17, &settings);
    let zero_view = resolve_usage_view(
        settings.subscriptions.first(),
        &cfg,
        None,
        Some(&zero_sum),
        None,
    );
    assert_eq!(zero_view.anchor_source, UsageAnchorSource::None);
    assert_eq!(zero_view.anchor_baseline_bytes, None);
    assert_eq!(zero_view.post_anchor_delta_bytes, 0);
    assert_eq!(zero_view.projected_end_bytes, 0);
    assert_eq!(zero_view.curve.points, vec![Some(0); 17]);

    let mut ledger = TrafficLedger::default();
    ledger.record_delta_weighted(
        ts_dec16,
        meowoo_model::TrafficSplitBytes {
            proxy_down: GIB,
            ..Default::default()
        },
        2 * GIB,
        Some("local-only"),
        1,
    );
    ledger.record_delta_weighted(
        ts_dec17,
        meowoo_model::TrafficSplitBytes {
            proxy_down: 2 * GIB,
            ..Default::default()
        },
        3 * GIB,
        Some("local-only"),
        1,
    );
    let sum = ledger.summarize_with_settings(ts_dec17, &settings);
    let view = resolve_usage_view(settings.subscriptions.first(), &cfg, None, Some(&sum), None);
    assert_eq!(view.raw_proxy_bytes, 3 * GIB);
    assert_eq!(view.weighted_proxy_bytes, 5 * GIB);
    assert_eq!(view.used_bytes, 5 * GIB);
    assert_eq!(view.anchor_baseline_bytes, None);
    assert_eq!(view.post_anchor_delta_bytes, 0);
    assert!(view.curve.points[..15].iter().all(|&p| p == Some(0)));
    assert_eq!(view.curve.points[15], Some(2 * GIB));
    assert_eq!(view.curve.points[16], Some(5 * GIB));
}

#[test]
fn local_midnight_and_utc_midnight_roll_only_the_matching_calendars() {
    use meowoo_model::{StatsRange, TrafficSplitBytes, build_split_period_from_accounting};

    let before = local_ts(d(2026, 12, 31), 23, 59, UTC8) as u64;
    let after = before + 120;
    let midnight_utc = local_ts(d(2027, 1, 1), 0, 0, 0) as u64;
    let mut ledger = TrafficLedger::default();
    let mut settings = AppSettings::default();
    for id in ["east", "utc"] {
        let cfg = settings.usage_estimate_mut(Some(id));
        cfg.quota_bytes = Some(1000);
        if id == "east" {
            cfg.reset_offset = "+08:00".parse().unwrap();
        }
        ledger.configure_subscription(id, cfg.to_ledger_config(), before);
        for (ts, bytes) in [(before, 100), (after, 40)] {
            ledger.record_delta(
                ts,
                TrafficSplitBytes {
                    proxy_down: bytes,
                    ..Default::default()
                },
                Some(id),
            );
        }
    }
    let summary = ledger.summarize_with_local_time(after, &settings, |_| UTC8);
    assert_eq!(summary.today.proxy_total(), 80);
    assert_eq!(summary.last_7d.proxy_total(), 280);
    assert_eq!(summary.daily_history[0].date, "2026-12-31");
    assert_eq!(summary.daily_history[1].date, "2027-01-01");
    let period =
        build_split_period_from_accounting(StatsRange::Today, &summary, &Default::default());
    assert_eq!(period.buckets.len(), 1);
    assert_eq!(period.buckets[0].label, "01/01");
    assert_eq!(period.buckets[0].proxy_bytes, 80);
    assert_eq!(summary.subscription_usages["east"].estimated_used_bytes, 40);
    assert_eq!(summary.subscription_usages["utc"].estimated_used_bytes, 140);
    assert_eq!(summary.subscription_daily_history["east"].len(), 2);
    assert_eq!(summary.subscription_daily_history["utc"].len(), 1);

    let moved = ledger.summarize_with_local_time(after, &settings, |_| UTC_MINUS_5);
    assert_eq!(moved.today.proxy_total(), 280);
    assert_eq!(moved.last_90d, summary.last_90d);
    assert_eq!(moved.subscription_usages, summary.subscription_usages);

    let midnight = ledger.summarize_with_local_time(midnight_utc, &settings, |_| UTC8);
    assert_eq!(midnight.today, summary.today);
    assert_eq!(
        midnight.subscription_usages["east"].estimated_used_bytes,
        40
    );
    assert_eq!(midnight.subscription_usages["utc"].estimated_used_bytes, 0);
}

#[test]
fn fractional_offsets_split_a_single_utc_hour_and_clamp_the_month_end_reset() {
    use meowoo_model::{BillingOffset, TrafficSplitBytes};

    for bad in [
        "", "14:15", "+25", "+-1:00", "0:60", "-12:15", "8:20", "1:2", "5:30:00",
    ] {
        assert!(bad.parse::<BillingOffset>().is_err(), "{bad}");
    }
    assert_eq!(
        "−0:30".parse::<BillingOffset>().unwrap().to_string(),
        "UTC-00:30"
    );
    let offset = 5 * 3600 + 45 * 60;
    let before = local_ts(d(2026, 2, 27), 23, 59, offset) as u64;
    let after = before + 120;
    let mut settings = AppSettings::default();
    let scope = AppSettings::rule_scope_key(None);
    let cfg = settings.usage_estimate_mut(None);
    cfg.reset_day = 31;
    cfg.reset_offset = "UTC+05:45".parse().unwrap();
    cfg.quota_bytes = Some(999);
    let mut ledger = TrafficLedger::default();
    ledger.configure_subscription(scope, cfg.to_ledger_config(), before);
    ledger.calibrate_subscription(scope, 75, before);
    ledger.record_delta(
        before,
        TrafficSplitBytes {
            proxy_up: 10,
            ..Default::default()
        },
        Some(scope),
    );
    ledger.record_delta(
        after,
        TrafficSplitBytes {
            proxy_up: 20,
            ..Default::default()
        },
        Some(scope),
    );
    let summary = ledger.summarize_with_local_time(after, &settings, |_| offset);
    assert_eq!(summary.today.proxy_total(), 20);
    assert_eq!(summary.last_30d.proxy_total(), 30);
    assert_eq!(summary.hourly_bucket_count, 1);
    let view = resolve_usage_view(
        None,
        &settings.usage_estimate_for(None),
        None,
        Some(&summary),
        None,
    );
    assert_eq!(view.cycle_key, "2026-02-28");
    assert_eq!(view.curve.cycle_end_label, "03/31");
    assert_eq!(view.curve.points, [Some(20)]);
    assert_eq!(view.raw_proxy_bytes, 20);
    assert_eq!(view.used_bytes, 20);
    assert!(!view.is_manual_calibrated());
}

#[test]
fn switching_reset_zone_recovers_anchor_and_only_the_true_post_anchor_delta() {
    use meowoo_model::{BillingOffset, TrafficSplitBytes};
    let before = local_ts(d(2026, 12, 31), 23, 59, UTC8) as u64;
    let after = before + 120;
    let scope = AppSettings::rule_scope_key(None);
    let mut settings = AppSettings::default();
    let mut ledger = TrafficLedger::default();
    let cfg = settings.usage_estimate_mut(None);
    cfg.quota_bytes = Some(1000);
    cfg.reset_offset = BillingOffset::from(480);
    ledger.configure_subscription(scope, cfg.to_ledger_config(), before);
    let record = |ledger: &mut TrafficLedger, ts, amount| {
        ledger.record_delta_weighted(
            ts,
            TrafficSplitBytes {
                proxy_down: amount,
                ..Default::default()
            },
            amount * 2,
            Some(scope),
            1,
        );
    };
    record(&mut ledger, before - 15, 200);
    ledger.calibrate_subscription(scope, 700, before);
    record(&mut ledger, before + 10, 5);
    record(&mut ledger, after, 10);
    for (zone, expected, delta) in [(480, 20, 0), (0, 730, 30), (480, 20, 0), (-300, 730, 30)] {
        let cfg = settings.usage_estimate_mut(None);
        cfg.reset_offset = BillingOffset::from(zone);
        ledger.configure_subscription(scope, cfg.to_ledger_config(), after);
        let summary = ledger.summarize_with_local_time(after, &settings, |_| UTC8);
        let view = resolve_usage_view(
            None,
            &settings.usage_estimate_for(None),
            None,
            Some(&summary),
            None,
        );
        assert_eq!(view.used_bytes, expected);
        assert_eq!(view.post_anchor_delta_bytes, delta);
        assert_eq!(view.curve.points.last(), Some(&Some(expected)));
        assert_eq!(
            summary.subscription_usages[scope].estimated_used_bytes,
            expected
        );
        assert_eq!(summary.today.proxy_total(), 10);
        assert_eq!(summary.last_7d.proxy_total(), 215);
    }
}

#[test]
fn reset_zone_controls_provider_staleness_anchor_date_and_once_per_cycle_alerts() {
    use meowoo_model::stats::evaluate_usage_alert_at;
    use meowoo_model::{BillingOffset, TrafficSplitBytes};

    let before = local_ts(d(2026, 12, 31), 23, 59, UTC8) as u64;
    let after = before + 120;
    let sub = SubscriptionMeta {
        id: "remote".into(),
        kind: SubscriptionKind::Remote,
        used_bytes: Some(85),
        total_bytes: Some(100),
        userinfo_synced_at_unix: Some(before),
        ..Default::default()
    };
    let mut ledger = TrafficLedger::default();
    let mut settings = AppSettings {
        subscriptions: vec![sub.clone()],
        ..Default::default()
    };
    ledger.anchor_provider_subscription(&sub.id, 85, 1, before);
    ledger.record_delta(
        after,
        TrafficSplitBytes {
            proxy_down: 81,
            ..Default::default()
        },
        Some(&sub.id),
    );
    for (offset, used, should_alert) in [
        (480, 81, true),
        (0, 166, true),
        (480, 81, false),
        (0, 166, false),
    ] {
        settings.usage_estimate_mut(Some(&sub.id)).reset_offset = BillingOffset::from(offset);
        let summary = ledger.summarize_with_settings(after, &settings);
        let cfg = settings.usage_estimate_mut(Some(&sub.id));
        let view = resolve_usage_view(Some(&sub), cfg, None, Some(&summary), None);
        assert_eq!(view.used_bytes, used);
        assert_eq!(
            view.curve.anchor_date_label.as_deref(),
            (offset == 0).then_some("12/31")
        );
        assert_eq!(
            view.source_state == UsageSourceState::ProviderData,
            offset == 0
        );
        let alert = evaluate_usage_alert_at(
            "Remote",
            &view.cycle_key,
            used,
            view.quota_bytes,
            cfg,
            after,
        );
        assert_eq!(alert.is_some(), should_alert);
    }
    let cfg = settings.usage_estimate_mut(Some(&sub.id));
    assert!(
        evaluate_usage_alert_at(
            "Remote",
            "2027-01-01",
            81,
            Some(100),
            cfg,
            after + 2 * 86400
        )
        .is_none()
    );
    assert_eq!(cfg.fired_alerts_by_cycle.len(), 1);
}

#[test]
fn rollups_use_each_samples_system_offset_and_exactly_ninety_civil_days() {
    use meowoo_model::{SECS_PER_DAY, TrafficSplitBytes};
    let mut ledger = TrafficLedger::default();
    let now = local_ts(d(2026, 4, 1), 9, 0, -4 * 3600) as u64;
    let first = now - 90 * SECS_PER_DAY;
    let last_winter_evening = local_ts(d(2026, 3, 7), 23, 59, UTC_MINUS_5) as u64;
    for (ts, bytes) in [
        (first, 100),
        (first + SECS_PER_DAY, 20),
        (last_winter_evening, 5),
        (now, 1),
    ] {
        ledger.record_delta(
            ts,
            TrafficSplitBytes {
                direct_down: bytes,
                ..Default::default()
            },
            None,
        );
    }
    let summary = ledger.summarize_with_local_time(now, &AppSettings::default(), |ts| {
        if ts <= last_winter_evening {
            UTC_MINUS_5
        } else {
            -4 * 3600
        }
    });
    assert_eq!(summary.last_90d.direct_total(), 26);
    assert_eq!(summary.last_30d.direct_total(), 6);
    assert_eq!(summary.daily_history[1].date, "2026-03-07");
}

#[test]
fn imported_settings_anchor_excludes_traffic_that_moves_into_the_cycle_before_calibration() {
    use meowoo_model::{BillingOffset, TrafficSplitBytes, UsageCalibration};

    let scope = AppSettings::rule_scope_key(None);
    let anchor = local_ts(d(2027, 1, 1), 1, 32, 0) as u64;
    let now = anchor + 86400;
    let mut ledger = TrafficLedger::default();
    for (ts, bytes) in [
        (anchor - 5 * 3600, 80),
        (anchor - 60, 15),
        (anchor + 60, 3),
        (now, 7),
    ] {
        ledger.record_delta(
            ts,
            TrafficSplitBytes {
                proxy_down: bytes,
                ..Default::default()
            },
            Some(scope),
        );
    }
    let mut settings = AppSettings::default();
    let cfg = settings.usage_estimate_mut(None);
    cfg.quota_bytes = Some(500);
    cfg.calibration = Some(UsageCalibration {
        cycle_key: "2027-01-01".into(),
        calibrated_used_bytes: 50,
        baseline_weighted_bytes: 15,
        anchored_at_unix: anchor,
        ..Default::default()
    });
    assert!(ledger.sync_subscription_clocks(&settings, now));
    assert!(!ledger.sync_subscription_clocks(&settings, now));
    for minutes in [480, 0, 345] {
        let cfg = settings.usage_estimate_mut(None);
        cfg.reset_offset = BillingOffset::from(minutes);
        ledger.configure_subscription(scope, cfg.to_ledger_config(), now);
        let summary = ledger.summarize_with_settings(now, &settings);
        let view = resolve_usage_view(
            None,
            &settings.usage_estimate_for(None),
            None,
            Some(&summary),
            None,
        );
        assert_eq!(view.post_anchor_delta_bytes, 10);
        assert_eq!(view.curve.points, [Some(53), Some(60)]);
    }
}

#[test]
fn only_explicit_usage_configs_add_plans_and_sync_clocks() {
    let mut settings = AppSettings::default();
    settings.toggle_favorite_node("boot");
    settings.active_subscription_id = Some("rules-only".into());
    settings
        .active_rule_overlay_mut()
        .record_append("MATCH,DIRECT");
    let now = 1_796_131_200;
    let mut ledger = TrafficLedger::default();
    assert!(!ledger.sync_subscription_clocks(&settings, now));
    assert!(
        ledger
            .summarize_plans_with_settings(now, &settings)
            .subscription_usages
            .is_empty()
    );

    settings.usage_estimate_mut(Some("plan")).reset_day = 17;
    assert!(ledger.sync_subscription_clocks(&settings, now));
    settings.prune_default_usage_estimate(Some("rules-only"));
    let summary = ledger.summarize_plans_with_settings(now, &settings);
    assert_eq!(summary.subscription_usages.len(), 1);
    assert_eq!(ledger.effective_reset_day("plan", &settings), 17);
    assert!(summary.subscription_usages.contains_key("plan"));
}
