//! End-to-end boundary, property, and traffic-conservation tests for the pure traffic attribution
//! and subscription usage estimation engine in `meowoo-model`.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::BTreeMap;

use meowoo_model::traffic_stats::TRAFFIC_RETENTION_HOURS;
use meowoo_model::{
    BillingCycle, BillingCycleRule, CalibrationSource, CivilDate, ConnectionEntry,
    ConnectionsSnapshot, FORECAST_WINDOW_DAYS, HourlyTrafficLedger, MAX_CALIBRATION_RECORDS,
    NodeMultiplier, SubscriptionHeaderUsage, SubscriptionMeta, SubscriptionUsageProfile,
    TrafficAttributionTracker, TrafficBreakdown, TrafficBytes, TrafficCategory, TrafficTickDelta,
    UsageSource, classify_chains, effective_node_multiplier, forecast_usage, local_date_and_hour,
    local_hour_from_unix, parse_node_multiplier, resolve_subscription_usage,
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

/// Deterministic xorshift64* PRNG so property tests require zero external crates.
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn range(&mut self, bound: u64) -> u64 {
        self.next_u64() % bound
    }
}

#[test]
fn traffic_conservation_holds_across_5000_adversarial_ticks_and_ledger_aggregation() {
    let mut rng = Rng(0x5EED_CAFE_1234_5678);
    let mut tracker = TrafficAttributionTracker::new();
    let mut ledger = HourlyTrafficLedger::new();

    let node_pool: &[&[&str]] = &[
        &["香港 01 2x", "自动选择", "节点选择"],
        &["日本 02 1.5倍", "节点选择"],
        &["美国 免费 0x", "节点选择"],
        &["新加坡 01 [0.5×]", "GLOBAL"],
        &["香港 X01", "节点选择"], // 1.0x (X01 must not trigger multiplier)
        &["DIRECT", "国内直连"],
        &["PASS", "直连组"],
        &["REJECT", "广告拦截"],
        &["REJECT-DROP", "广告拦截"],
        &["BLOCK", "拦截"],
        &["DNS"],
        &[],
    ];

    let mut global_up = 0u64;
    let mut global_down = 0u64;
    let mut expected_total_up = 0u64;
    let mut expected_total_down = 0u64;
    let mut active: BTreeMap<usize, (u64, u64, usize)> = BTreeMap::new();

    let base_ts = local_ts(d(2026, 12, 1), 0, 0, UTC8);

    for tick in 0..5_000u64 {
        let mode = rng.range(100);
        let mut connections = Vec::new();

        if mode < 4 {
            // Core restart: counters drop to 0 or a small initial burst after restart.
            global_up = rng.range(500);
            global_down = rng.range(2_000);
            active.clear();
            let count = rng.range(4) as usize;
            for slot in 0..count {
                let up = rng.range(400);
                let down = rng.range(1_200);
                let chain_idx = rng.range(node_pool.len() as u64) as usize;
                active.insert(slot, (up, down, chain_idx));
            }
        } else {
            // Randomly close some active connections.
            active.retain(|_, _| rng.range(10) > 2);

            // Advance existing connections and spawn new ones (some reusing IDs with smaller counters).
            let mut sum_conn_up_delta = 0u64;
            let mut sum_conn_down_delta = 0u64;
            for slot in 0..8usize {
                if let Some((up, down, _chain)) = active.get_mut(&slot) {
                    if rng.range(20) == 0 {
                        // ID reuse with smaller counter.
                        *up = rng.range((*up).max(1));
                        *down = rng.range((*down).max(1));
                        sum_conn_up_delta = sum_conn_up_delta.saturating_add(*up);
                        sum_conn_down_delta = sum_conn_down_delta.saturating_add(*down);
                    } else {
                        let du = rng.range(2_000);
                        let dd = rng.range(8_000);
                        *up = up.saturating_add(du);
                        *down = down.saturating_add(dd);
                        sum_conn_up_delta = sum_conn_up_delta.saturating_add(du);
                        sum_conn_down_delta = sum_conn_down_delta.saturating_add(dd);
                    }
                } else if rng.range(3) == 0 {
                    let up = rng.range(1_000);
                    let down = rng.range(4_000);
                    let chain_idx = rng.range(node_pool.len() as u64) as usize;
                    active.insert(slot, (up, down, chain_idx));
                    sum_conn_up_delta = sum_conn_up_delta.saturating_add(up);
                    sum_conn_down_delta = sum_conn_down_delta.saturating_add(down);
                }
            }

            // Inject normal gaps (short-lived closed connections), exact matches, zero deltas, and
            // concurrent snapshot skew (global delta < sum of active connection deltas).
            let (du_global, dd_global) = match rng.range(5) {
                0 => (0, 0),
                1 => (
                    sum_conn_up_delta.saturating_add(rng.range(3_000)),
                    sum_conn_down_delta.saturating_add(rng.range(9_000)),
                ),
                2 => (
                    sum_conn_up_delta / 2,
                    sum_conn_down_delta / 3 + rng.range(7),
                ),
                _ => (sum_conn_up_delta, sum_conn_down_delta),
            };
            global_up = global_up.saturating_add(du_global);
            global_down = global_down.saturating_add(dd_global);
        }

        for (&slot, &(up, down, chain_idx)) in &active {
            let id = if slot == 7 && rng.range(10) == 0 {
                String::new() // Empty ID edge case
            } else {
                format!("conn-{slot}")
            };
            connections.push(conn(&id, up, down, node_pool[chain_idx]));
            // Occasionally inject duplicate ID in the same snapshot.
            if slot == 0 && rng.range(15) == 0 {
                connections.push(conn(&id, up.saturating_sub(1), down, node_pool[chain_idx]));
            }
        }

        let snapshot = ConnectionsSnapshot {
            upload_total: global_up,
            download_total: global_down,
            memory: 0,
            connections,
        };

        let delta = tracker.ingest(&snapshot, None);
        assert!(
            delta.conserves_traffic(),
            "tick {tick} broke conservation: {delta:?}"
        );
        assert_eq!(
            delta.breakdown.proxy.upload
                + delta.breakdown.direct.upload
                + delta.breakdown.reject.upload
                + delta.breakdown.unattributed.upload,
            delta.global_delta.upload,
            "upload conservation failed at tick {tick}"
        );
        assert_eq!(
            delta.breakdown.proxy.download
                + delta.breakdown.direct.download
                + delta.breakdown.reject.download
                + delta.breakdown.unattributed.download,
            delta.global_delta.download,
            "download conservation failed at tick {tick}"
        );

        expected_total_up = expected_total_up.saturating_add(delta.global_delta.upload);
        expected_total_down = expected_total_down.saturating_add(delta.global_delta.download);

        // Spread ticks across 48 hours (well inside 90-day retention).
        let ts = base_ts + (tick as i64) * 30;
        ledger.record(ts, UTC8, &delta);
    }

    let sum = ledger.sum_date_range(d(2026, 12, 1), d(2026, 12, 5));
    assert_eq!(
        sum.total(),
        TrafficBytes::new(expected_total_up, expected_total_down)
    );
}

#[test]
fn skew_downscale_keeps_zero_categories_at_zero_and_preserves_exact_total() {
    let mut tracker = TrafficAttributionTracker::new();
    // Global delta = 7 bytes; raw proxy = 10, direct = 10, reject = 10, unattributed = 0 (sum = 30 > 7).
    let snapshot = ConnectionsSnapshot {
        upload_total: 7,
        download_total: 1,
        memory: 0,
        connections: vec![
            conn("p", 10, 10, &["香港 01 2x", "节点选择"]),
            conn("d", 10, 10, &["DIRECT"]),
            conn("r", 10, 10, &["REJECT"]),
        ],
    };
    let delta = tracker.ingest(&snapshot, None);
    assert!(delta.conserves_traffic());
    assert_eq!(delta.breakdown.unattributed, TrafficBytes::ZERO);
    assert_eq!(delta.breakdown.total(), TrafficBytes::new(7, 1));
    // Every non-zero category got 2 or 3 bytes on upload (Hamilton remainder apportionment).
    assert!((2..=3).contains(&delta.breakdown.proxy.upload));
    assert!((2..=3).contains(&delta.breakdown.direct.upload));
    assert!((2..=3).contains(&delta.breakdown.reject.upload));
    // Weighted proxy scaled proportionally to scaled proxy (2x).
    assert_eq!(
        delta.proxy_weighted.upload,
        delta.breakdown.proxy.upload * 2
    );
}

#[test]
fn local_hour_bucketing_handles_negative_half_hour_timezones_and_stale_pruning() {
    // 2026-12-04T02:30:00Z:
    // - UTC+8    -> 2026-12-04 10:30
    // - UTC-5    -> 2026-12-03 21:30 (previous local calendar day!)
    // - UTC+5:30 -> 2026-12-04 08:00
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

    let tick = TrafficTickDelta {
        global_delta: TrafficBytes::new(50, 150),
        breakdown: TrafficBreakdown {
            direct: TrafficBytes::new(50, 150),
            ..TrafficBreakdown::ZERO
        },
        proxy_weighted: TrafficBytes::ZERO,
        core_restarted: false,
    };

    let mut ledger = HourlyTrafficLedger::new();
    let now_hour = local_hour_from_unix(utc_ts, UTC8);
    ledger.record_at_local_hour(now_hour, &tick);

    // Inserting a stale bucket older than 90 days when newer buckets exist must prune it immediately.
    ledger.record_at_local_hour(now_hour - TRAFFIC_RETENTION_HOURS - 1, &tick);
    assert_eq!(ledger.len(), 1);
    assert!(ledger.buckets.contains_key(&now_hour));

    // Inserting a bucket right at the 90-day boundary is retained.
    let boundary_hour = now_hour - TRAFFIC_RETENTION_HOURS;
    ledger.record_at_local_hour(boundary_hour, &tick);
    assert_eq!(ledger.len(), 2);
    assert!(ledger.buckets.contains_key(&boundary_hour));

    // Daily summaries group buckets strictly by local calendar day.
    let summaries = ledger.daily_summaries(d(2026, 12, 4), d(2026, 12, 5));
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].date, d(2026, 12, 4));
    assert_eq!(summaries[0].total(), TrafficBytes::new(50, 150));
}

#[test]
fn multiplier_parser_guards_chinese_speed_and_label_false_positives() {
    // True positives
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

    // False positives that must NOT be misparsed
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
        assert_eq!(effective_node_multiplier(tricky, None), NodeMultiplier::ONE);
    }
}

#[test]
fn forecast_obeys_exact_consistency_invariant_across_edge_cases() {
    let mut ledger = HourlyTrafficLedger::new();
    let tick_gb = |gb: u64| TrafficTickDelta {
        global_delta: TrafficBytes::new(0, gb * GIB),
        breakdown: TrafficBreakdown {
            proxy: TrafficBytes::new(0, gb * GIB),
            ..TrafficBreakdown::ZERO
        },
        proxy_weighted: TrafficBytes::new(0, gb * GIB),
        core_restarted: false,
    };

    // Only 3 days of history: Dec 8, Dec 9, Dec 10 with 6 GiB each -> 18 GiB / 3 days = 6 GiB/day.
    for day in 8..=10 {
        ledger.record_at_local_hour(d(2026, 12, day).start_local_hour() + 10, &tick_gb(6));
    }
    let cycle = BillingCycleRule::Monthly { reset_day: 1 }.cycle_for_date(d(2026, 12, 10));
    let now = local_ts(d(2026, 12, 10), 12, 0, UTC8);

    let f = forecast_usage(18 * GIB, Some(100 * GIB), cycle, &ledger, now, UTC8);
    assert_eq!(f.window_days, 3);
    assert_eq!(f.avg_daily_bytes, 6 * GIB);
    assert!(f.will_exhaust_in_cycle);
    assert_eq!(
        f.estimated_exhaustion_date.is_some(),
        f.will_exhaust_in_cycle
    );
    // 82 GiB / 6 GiB/day = 13.67 days from Dec 10 12:00 -> Dec 24 04:00 -> Dec 24.
    assert_eq!(f.estimated_exhaustion_date, Some(d(2026, 12, 24)));
    assert_eq!(f.days_until_exhaustion, Some(14));

    // FixedWindow with invalid end <= start normalizes to 1-day window without panicking.
    let normalized = BillingCycleRule::FixedWindow {
        start: d(2026, 12, 10),
        end: d(2026, 12, 5),
    }
    .cycle_for_date(d(2026, 12, 10));
    assert_eq!(normalized.start, d(2026, 12, 10));
    assert_eq!(normalized.end, d(2026, 12, 11));
    assert_eq!(normalized.total_days(), 1);

    // Exhaustion invariant check over a grid of quotas and times.
    for quota_gb in [0u64, 10, 18, 19, 50, 100, 140, 147, 148, 200, 500] {
        let total = if quota_gb == 0 {
            None
        } else {
            Some(quota_gb * GIB)
        };
        let fc = forecast_usage(18 * GIB, total, cycle, &ledger, now, UTC8);
        assert_eq!(
            fc.will_exhaust_in_cycle,
            fc.estimated_exhaustion_date.is_some(),
            "exhaustion date presence mismatch for quota_gb={quota_gb}"
        );
        assert_eq!(
            fc.will_exhaust_in_cycle,
            fc.days_until_exhaustion.is_some(),
            "days_until presence mismatch for quota_gb={quota_gb}"
        );
        if let Some(t) = total {
            assert_eq!(
                fc.will_exhaust_in_cycle,
                fc.projected_cycle_end_bytes >= t,
                "projected_cycle_end vs will_exhaust mismatch for quota_gb={quota_gb}: {fc:?}"
            );
        } else {
            assert!(!fc.will_exhaust_in_cycle);
        }
        if let Some(ex_date) = fc.estimated_exhaustion_date {
            assert!(ex_date >= d(2026, 12, 10));
            assert!(ex_date < cycle.end);
        }
    }

    // History older than 7 days with zero recent traffic -> window_days = 7, avg_daily = 0.
    let later = local_ts(d(2026, 12, 25), 12, 0, UTC8);
    let f_idle = forecast_usage(18 * GIB, Some(100 * GIB), cycle, &ledger, later, UTC8);
    assert_eq!(f_idle.window_days, FORECAST_WINDOW_DAYS);
    assert_eq!(f_idle.window_bytes, 0);
    assert_eq!(f_idle.avg_daily_bytes, 0);
    assert!(!f_idle.will_exhaust_in_cycle);
    assert_eq!(f_idle.estimated_exhaustion_date, None);
}

#[test]
fn calibration_history_is_bounded_and_end_to_end_pipeline_resolves_usage() {
    let mut tracker = TrafficAttributionTracker::new();
    let mut ledger = HourlyTrafficLedger::new();
    let mut profile = SubscriptionUsageProfile {
        billing_rule: BillingCycleRule::Monthly { reset_day: 31 },
        quota_bytes: Some(100 * GIB),
        ..SubscriptionUsageProfile::default()
    };

    // Feb 2026 (28 days, non-leap): on Feb 20, cycle is [2026-01-31, 2026-02-28).
    let ts_feb20 = local_ts(d(2026, 2, 20), 15, 0, UTC8);
    let s1 = ConnectionsSnapshot {
        upload_total: 2 * GIB,
        download_total: 8 * GIB,
        memory: 0,
        connections: vec![
            conn("c1", GIB, 5 * GIB, &["香港 01 2x", "节点选择"]), // 6 GiB raw -> 12 GiB weighted
            conn("c2", GIB, 3 * GIB, &["DIRECT", "国内直连"]),     // 4 GiB direct -> 0 weighted
        ],
    };
    let d1 = tracker.ingest(&s1, Some(&profile.node_multiplier_overrides));
    assert!(d1.conserves_traffic());
    assert_eq!(
        classify_chains(&s1.connections[0].chains),
        (TrafficCategory::Proxy, Some("香港 01 2x"))
    );
    assert_eq!(d1.proxy_weighted.total(), 12 * GIB);
    ledger.record(ts_feb20, UTC8, &d1);

    // Without header: local estimate sees 12 GiB weighted proxy (direct excluded!).
    let r1 = resolve_subscription_usage(None, &profile, &ledger, ts_feb20, UTC8);
    assert_eq!(r1.source, UsageSource::LocalEstimated);
    assert_eq!(r1.used_bytes, 12 * GIB);
    assert_eq!(
        r1.cycle,
        BillingCycle {
            start: d(2026, 1, 31),
            end: d(2026, 2, 28)
        }
    );
    assert_eq!(r1.remaining_days_in_cycle, 8);
    assert!(r1.forecast.will_exhaust_in_cycle); // 12 GiB/day * 8 days + 12 = 108 GiB >= 100 GiB

    // Calibrate > MAX_CALIBRATION_RECORDS times to verify bounded history cap.
    for i in 0..(MAX_CALIBRATION_RECORDS + 10) {
        let actual = (15 + i as u64) * GIB;
        let _ = profile.calibrate(
            actual,
            CalibrationSource::Manual,
            &ledger,
            ts_feb20 + i as i64 * 60,
            UTC8,
        );
    }
    assert_eq!(profile.calibration_history.len(), MAX_CALIBRATION_RECORDS);
    let latest = profile.latest_calibration().expect("latest calibration");
    assert_eq!(
        latest.actual_bytes,
        (15 + (MAX_CALIBRATION_RECORDS + 9) as u64) * GIB
    );

    // Bridge from SubscriptionMeta with header values -> Header priority wins over calibrated local!
    let meta = SubscriptionMeta {
        used_bytes: Some(30 * GIB),
        total_bytes: Some(200 * GIB),
        ..SubscriptionMeta::default()
    };
    let hdr = SubscriptionHeaderUsage::from_meta(&meta);
    let r2 = resolve_subscription_usage(Some(&hdr), &profile, &ledger, ts_feb20, UTC8);
    assert_eq!(r2.source, UsageSource::Header);
    assert_eq!(r2.used_bytes, 30 * GIB);
    assert_eq!(r2.total_bytes, Some(200 * GIB));
    assert_eq!(r2.remaining_bytes, Some(170 * GIB));
    assert!((r2.usage_ratio.unwrap() - 0.15).abs() < 1e-9);
    assert!(!r2.is_over_quota);
    assert_eq!(r2.latest_calibration, Some(*latest));
}

#[test]
fn multiplier_parser_handles_modified_beilv_labels_and_spaced_times_signs() {
    // Descriptive Chinese modifiers (`低倍率`, `高倍率`, `免倍率`) must not hijack node indices
    // or override explicit multiplier tags unless followed by an explicit key-value separator.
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

    // Unambiguous `×` bindings still parse cleanly.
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
fn calibration_on_annual_fixed_window_survives_90_day_pruning_without_losing_traffic() {
    let mut ledger = HourlyTrafficLedger::new();
    let mut profile = SubscriptionUsageProfile {
        billing_rule: BillingCycleRule::FixedWindow {
            start: d(2026, 1, 1),
            end: d(2027, 1, 1),
        },
        quota_bytes: Some(500 * GIB),
        ..SubscriptionUsageProfile::default()
    };

    let make_tick = |gb: u64| TrafficTickDelta {
        global_delta: TrafficBytes::new(0, gb * GIB),
        breakdown: TrafficBreakdown {
            proxy: TrafficBytes::new(0, gb * GIB),
            ..TrafficBreakdown::ZERO
        },
        proxy_weighted: TrafficBytes::new(0, gb * GIB),
        core_restarted: false,
    };

    // Jan 1..=5: 50 GiB accumulated early in the annual pack.
    for day in 1..=5 {
        ledger.record(local_ts(d(2026, 1, day), 12, 0, UTC8), UTC8, &make_tick(10));
    }

    // Mar 25 (Day 84): calibrate to 60 GiB (same hour also gets +5 GiB after calibration).
    let t_cal = local_ts(d(2026, 3, 25), 14, 30, UTC8);
    let rec = profile.calibrate(60 * GIB, CalibrationSource::Manual, &ledger, t_cal, UTC8);
    assert_eq!(rec.predicted_bytes, 50 * GIB);
    assert_eq!(rec.drift_bytes, 10 * GIB as i64);

    // Same hour as calibration (+5 GiB) -> 65 GiB.
    ledger.record(local_ts(d(2026, 3, 25), 14, 45, UTC8), UTC8, &make_tick(5));
    assert_eq!(
        profile
            .estimate_local_cycle_used(&ledger, t_cal + 900, UTC8)
            .used_bytes,
        65 * GIB
    );

    // Apr 15 (Day 105): +35 GiB recorded. Jan 1..=5 buckets are now >90 days old and pruned!
    let t_apr15 = local_ts(d(2026, 4, 15), 10, 0, UTC8);
    ledger.record(t_apr15, UTC8, &make_tick(35));
    assert!(
        ledger.earliest_local_hour().unwrap() >= d(2026, 1, 15).start_local_hour(),
        "Jan 1..5 buckets should be pruned after 90 days"
    );

    // Total must be 60 GiB (baseline) + 5 GiB (same hour) + 35 GiB (later hours) = 100 GiB!
    let est = profile.estimate_local_cycle_used(&ledger, t_apr15, UTC8);
    assert!(est.is_calibrated);
    assert_eq!(est.used_bytes, 100 * GIB);
}

#[test]
fn connection_id_reuse_partial_drop_and_extreme_forecast_boundaries_behave_safely() {
    // 1. Per-connection ID reuse with partial counter drop (upload drops, download grows):
    //    both directions must treat it as a fresh connection.
    let mut tracker = TrafficAttributionTracker::new();
    let s1 = ConnectionsSnapshot {
        upload_total: 1_000,
        download_total: 2_000,
        memory: 0,
        connections: vec![conn("c1", 500, 1_000, &["香港 01", "节点选择"])],
    };
    let d1 = tracker.ingest(&s1, None);
    assert!(d1.conserves_traffic());

    // c1 is reused by a new connection with upload=200 (<500), download=1500 (>=1000).
    let s2 = ConnectionsSnapshot {
        upload_total: 1_200,   // +200
        download_total: 3_500, // +1500
        memory: 0,
        connections: vec![conn("c1", 200, 1_500, &["香港 01", "节点选择"])],
    };
    let d2 = tracker.ingest(&s2, None);
    assert!(!d2.core_restarted);
    assert!(d2.conserves_traffic());
    assert_eq!(d2.breakdown.proxy, TrafficBytes::new(200, 1_500));
    assert_eq!(d2.breakdown.unattributed, TrafficBytes::ZERO);

    // 2. Extreme earliest bucket key never overflows in forecast_usage, and expired FixedWindow
    //    clamps over-quota exhaustion date strictly inside `[cycle.start, cycle.end)`.
    let mut extreme_ledger = HourlyTrafficLedger::new();
    extreme_ledger.buckets.insert(
        i64::MIN / 2,
        meowoo_model::HourlyTrafficBucket {
            breakdown: TrafficBreakdown {
                proxy: TrafficBytes::new(0, GIB),
                ..TrafficBreakdown::ZERO
            },
            proxy_weighted: TrafficBytes::new(0, GIB),
        },
    );
    let expired_cycle = BillingCycle {
        start: d(2025, 1, 1),
        end: d(2026, 1, 1),
    };
    let now_after_end = local_ts(d(2026, 12, 4), 12, 0, UTC8);
    let fc = forecast_usage(
        200 * GIB,
        Some(100 * GIB),
        expired_cycle,
        &extreme_ledger,
        now_after_end,
        UTC8,
    );
    assert_eq!(fc.window_days, FORECAST_WINDOW_DAYS);
    assert!(fc.will_exhaust_in_cycle);
    assert_eq!(fc.estimated_exhaustion_date, Some(d(2025, 12, 31)));
    assert_eq!(fc.days_until_exhaustion, Some(0));
}

#[test]
fn provider_baseline_plus_post_anchor_weighted_delta_timeline_valid_failed_rollover_no_double_count_and_no_direct()
 {
    use meowoo_model::{
        AppSettings, LedgerCalibrationSource, OutboundMode, StatsUsageConfig, SubscriptionKind,
        TrafficLedger, TrafficSampler, UsageSourceState, WeightedConnectionSampleOutcome,
        resolve_usage_view,
    };

    // Billing cycle resets monthly on day 15 (UTC).
    // Cycle 1: [2026-01-15, 2026-02-15), Cycle 2: [2026-02-15, 2026-03-15).
    let ts_jan18 = local_ts(d(2026, 1, 18), 10, 0, 0) as u64; // pre-anchor historical traffic
    let ts_jan20 = local_ts(d(2026, 1, 20), 12, 0, 0) as u64; // initial provider sync T0
    let ts_jan21 = local_ts(d(2026, 1, 21), 14, 0, 0) as u64; // post-anchor traffic T1
    let ts_jan22 = local_ts(d(2026, 1, 22), 16, 0, 0) as u64; // re-sync T2
    let ts_jan23 = local_ts(d(2026, 1, 23), 18, 0, 0) as u64; // sync failure T3 + post-failure traffic
    let ts_feb16 = local_ts(d(2026, 2, 16), 10, 0, 0) as u64; // next billing cycle T4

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

    // 1. Historical pre-anchor traffic (20 GiB raw @ 1x proxy + 50 GiB DIRECT) BEFORE T0.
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

    // 2. At T0, provider subscription-userinfo returns 40 GiB / 200 GiB -> anchor resets delta to 0.
    // Historical 20 GiB proxy must NOT be double-counted!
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

    // 3. At T1, 2 GiB raw through 2x proxy (= 4 GiB weighted) + 10 GiB DIRECT + 1 GiB REJECT.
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
    assert_eq!(
        d_t1.proxy_weighted_bytes,
        4 * GIB,
        "2x proxy only; direct & reject excluded"
    );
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
    assert_eq!(
        view_t1.used_bytes,
        44 * GIB,
        "40 GiB anchor + 4 GiB weighted proxy delta"
    );
    assert_eq!(view_t1.post_anchor_delta_bytes, 4 * GIB);
    assert_eq!(view_t1.remaining_bytes, Some(156 * GIB));

    // 4. At T2, successful provider re-sync returns 46 GiB / 200 GiB -> re-anchors without double-counting T1.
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

    // 5. At T3, remote sync FAILS (HTTP 404): degrades to LocalEstimate, preserves 46 GiB baseline
    // & 200 GiB quota, and continues accumulating weighted proxy delta (2 GiB @ 1.5x = 3 GiB).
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
    assert_eq!(
        view_t3.used_bytes,
        49 * GIB,
        "46 GiB preserved baseline + 3 GiB weighted delta"
    );
    assert_eq!(view_t3.quota_bytes, Some(200 * GIB));
    assert_eq!(view_t3.remaining_bytes, Some(151 * GIB));
    assert_eq!(
        ledger.subscription_usage["sub-main"].calibration.source,
        LedgerCalibrationSource::ProviderHeader
    );

    // 6. At T4 (2026-02-16, crossed reset_day=15 into new billing cycle [2026-02-15, 2026-03-15)):
    // Old cycle's 46/49 GiB baseline must NOT carry over; only new cycle's 6 GiB weighted proxy counts!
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
            conn("new-cycle-p", GIB, 2 * GIB, &["香港 01 2x", "节点选择"]), // 3 GiB * 2x = 6 GiB
            conn("new-cycle-d", 2 * GIB, 6 * GIB, &["DIRECT", "国内直连"]), // 8 GiB direct -> 0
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
    assert_eq!(
        view_t4.used_bytes,
        6 * GIB,
        "new cycle must drop expired cycle baseline and count only new-cycle weighted proxy bytes"
    );
    assert_eq!(view_t4.quota_bytes, Some(200 * GIB));

    // Also verify `SubscriptionUsageProfile` + `resolve_subscription_usage` timeline parity.
    let mut hourly = HourlyTrafficLedger::new();
    let mut profile = SubscriptionUsageProfile {
        billing_rule: BillingCycleRule::Monthly { reset_day: 15 },
        quota_bytes: None,
        ..SubscriptionUsageProfile::default()
    };
    let mk_tick = |proxy_raw: u64, proxy_weighted: u64, direct: u64| TrafficTickDelta {
        global_delta: TrafficBytes::new(0, proxy_raw + direct),
        breakdown: TrafficBreakdown {
            proxy: TrafficBytes::new(0, proxy_raw),
            direct: TrafficBytes::new(0, direct),
            ..TrafficBreakdown::ZERO
        },
        proxy_weighted: TrafficBytes::new(0, proxy_weighted),
        core_restarted: false,
    };
    // Pre-anchor historical traffic + direct traffic
    hourly.record(ts_jan18 as i64, 0, &mk_tick(20 * GIB, 20 * GIB, 50 * GIB));
    // Sync header at T0 -> 40 GiB / 200 GiB
    let mut hdr = SubscriptionHeaderUsage {
        used_bytes: Some(40 * GIB),
        total_bytes: Some(200 * GIB),
        synced_at_unix_secs: Some(ts_jan20 as i64),
        sync_failed: false,
        ..SubscriptionHeaderUsage::default()
    };
    profile.sync_provider_header(&hdr, &hourly, ts_jan20 as i64, 0);
    let r0 = resolve_subscription_usage(Some(&hdr), &profile, &hourly, ts_jan20 as i64, 0);
    assert_eq!(r0.source, UsageSource::Header);
    assert_eq!(r0.used_bytes, 40 * GIB);
    // Post-anchor traffic at T1 (+4 GiB weighted proxy, +10 GiB direct)
    hourly.record(ts_jan21 as i64, 0, &mk_tick(2 * GIB, 4 * GIB, 10 * GIB));
    let r1 = resolve_subscription_usage(Some(&hdr), &profile, &hourly, ts_jan21 as i64, 0);
    assert_eq!(r1.source, UsageSource::Header);
    assert_eq!(r1.used_bytes, 44 * GIB);
    // Sync fails at T3 -> degrades to LocalCalibrated and keeps accumulating
    hdr.sync_failed = true;
    hourly.record(ts_jan23 as i64, 0, &mk_tick(2 * GIB, 3 * GIB, 10 * GIB));
    let r3 = resolve_subscription_usage(Some(&hdr), &profile, &hourly, ts_jan23 as i64, 0);
    assert_eq!(r3.source, UsageSource::LocalCalibrated);
    assert_eq!(r3.used_bytes, 47 * GIB);
    assert_eq!(r3.total_bytes, Some(200 * GIB));
    // Cross-cycle rollover at T4 -> ignores old 40 GiB anchor & header, uses new cycle's 6 GiB only
    hourly.record(ts_feb16 as i64, 0, &mk_tick(3 * GIB, 6 * GIB, 8 * GIB));
    let r4 = resolve_subscription_usage(Some(&hdr), &profile, &hourly, ts_feb16 as i64, 0);
    assert_eq!(r4.source, UsageSource::LocalEstimated);
    assert_eq!(r4.used_bytes, 6 * GIB);
    assert_eq!(r4.total_bytes, Some(200 * GIB));
}
