//! Run with `cargo run --release -p meowoo-model --example hot_paths`.
use std::{fmt::Debug, hint::black_box, time::Instant};

use meowoo_model::{
    AppState, ConnectionEntry, ConnectionMetadata, ConnectionsSnapshot, DailyTrafficBucket,
    DailyWeightedBytes, LedgerCalibrationSource, OutboundMode, ProxiesSnapshot, ProxyNode,
    RuleEntry, StatsUsageConfig, SubscriptionMeta, SubscriptionUsageCalibration,
    SubscriptionUsageSummary, TrafficLedger, TrafficSampler, TrafficSplitBytes,
    UsageCycleTelemetry, apply_rule_overlay,
};

fn measure<T: Debug>(name: &str, iterations: u32, mut f: impl FnMut() -> T) {
    if std::env::args().any(|v| v == "--dump") {
        println!("{name} {:?}", f());
        return;
    }
    for _ in 0..3 {
        black_box(f());
    }
    let start = Instant::now();
    for _ in 0..iterations {
        black_box(f());
    }
    println!(
        "{name} {}",
        start.elapsed().as_nanos() / u128::from(iterations)
    );
}

fn connections() -> ConnectionsSnapshot {
    let mut snapshot = ConnectionsSnapshot::default();
    for i in 0..4096u64 {
        let upload = 327 * i + 1;
        let download = 986 * i + 2;
        snapshot.upload_total += upload;
        snapshot.download_total += download;
        let leaf = match i % 10 {
            0..=2 => "DIRECT".to_owned(),
            3 => "REJECT".to_owned(),
            _ => format!("香港 {:02} [1.5x]", i % 11),
        };
        snapshot.connections.push(ConnectionEntry {
            id: format!("{:016x}-client", i.wrapping_mul(0x9e3779b97f4a7c15)),
            metadata: ConnectionMetadata {
                host: format!("host-{}.example.org", i % 1021),
                process: format!("app-{}", i % 29),
                ..Default::default()
            },
            chains: vec![leaf, "Auto".into()],
            rule: "DomainSuffix".into(),
            rule_payload: format!("site-{}.example.org", i % 113),
            upload,
            download,
            ..Default::default()
        });
    }
    snapshot
}

fn billing_state(calibrated: bool, nodes: bool) -> AppState {
    let mut app = AppState::default();
    let scope = "monthly";
    app.settings.active_subscription_id = Some(scope.into());
    app.settings.subscriptions.push(SubscriptionMeta {
        id: scope.into(),
        name: "Monthly".into(),
        ..Default::default()
    });
    let cfg = app.settings.usage_estimate_mut(Some(scope));
    cfg.quota_bytes = Some(100 * 1024 * 1024 * 1024);
    let start = 1_767_225_600_u64 / 86400; // 2026-01-01 UTC
    let days = (start..start + 31)
        .map(|day_epoch| DailyWeightedBytes {
            day_epoch,
            weighted_bytes: (day_epoch - start + 1) * 1_500_000,
        })
        .collect::<Vec<_>>();
    let acc = &mut app.traffic_accounting;
    acc.as_of_unix = (start + 31) * 86400 - 1;
    acc.daily_history = days
        .iter()
        .map(|d| DailyTrafficBucket {
            day_epoch: d.day_epoch,
            split: TrafficSplitBytes {
                proxy_down: d.weighted_bytes,
                ..Default::default()
            },
            ..Default::default()
        })
        .collect();
    if calibrated {
        let since = days[7..].to_vec();
        acc.subscription_usages.insert(
            scope.into(),
            SubscriptionUsageSummary {
                subscription_id: scope.into(),
                calibration_in_current_cycle: true,
                cycle_weighted_proxy_bytes: days.iter().map(|d| d.weighted_bytes).sum(),
                cycle_daily_weighted_bytes: days,
                calibration: SubscriptionUsageCalibration {
                    source: LedgerCalibrationSource::ProviderHeader,
                    calibrated_at_unix: (start + 7) * 86400,
                    baseline_used_bytes: 1_071_391_232,
                    delta_since_calibration_bytes: since.iter().map(|d| d.weighted_bytes).sum(),
                    post_calibration_daily_weighted: since,
                    ..Default::default()
                },
                ..Default::default()
            },
        );
    }
    if nodes {
        let node_raw_bytes = (0..100)
            .map(|i| {
                (
                    format!("香港 {i:03} [1.5x]").into(),
                    2_187_100 * (73 * i % 100),
                )
            })
            .collect();
        app.stats.usage_telemetry_by_sub.insert(
            scope.into(),
            UsageCycleTelemetry {
                node_raw_bytes,
                ..Default::default()
            },
        );
    }
    app
}

fn main() {
    let case = std::env::args().nth(1).unwrap_or_default();
    let run = |name: &str| case.is_empty() || case == "--dump" || name == case;
    if run("overview") || run("split") || run("sample") || run("hosts") {
        let mut state = AppState::default();
        state.connections = connections();
        if run("hosts") {
            measure("hosts", 160, || state.top_hosts());
        }
        if run("overview") {
            measure("overview", 50, || {
                (state.resolved_today_split(), state.today_top_rule_hits())
            });
        }
        if run("split") {
            measure("split", 60, || state.resolved_split_period());
        }
        if run("sample") {
            let cfg = StatsUsageConfig::default();
            let mut baseline = TrafficSampler::new();
            let snap = &mut state.connections;
            baseline.sample_connections_weighted(snap, OutboundMode::Rule, Some(&cfg));
            for conn in &mut snap.connections {
                conn.download += 1024;
                snap.download_total += 1024;
            }
            measure("sample", 80, || {
                baseline
                    .clone()
                    .sample_connections_weighted(snap, OutboundMode::Rule, Some(&cfg))
            });
        }
    }
    for (name, iters) in [
        ("cycle", 100_000),
        ("calibration", 80_000),
        ("nodes", 10_000),
    ] {
        if run(name) {
            let state = billing_state(name == "calibration", name == "nodes");
            measure(name, iters, || {
                black_box(&state).resolved_active_subscription_usage()
            });
        }
    }
    use meowoo_model::{StatsRange, StatsRankDimension::*};
    for (name, rank) in [
        ("history", None),
        ("domain", Some(Domain)),
        ("app", Some(App)),
        ("rule", Some(Rule)),
        ("node", Some(Node)),
    ] {
        if run(name) {
            let mut state = AppState::default();
            state.connections = connections();
            measure(name, 120, || {
                let mut period = state.split_for_display(StatsRange::Today, rank);
                if rank != Some(App) {
                    period.top_apps.clear();
                }
                if rank != Some(Node) {
                    period.top_nodes.clear();
                }
                if rank != Some(Rule) {
                    period.top_rules.clear();
                }
                if rank != Some(Domain) {
                    period.top_domains.clear();
                }
                period
            });
        }
    }
    if run("names") {
        let settings = meowoo_model::AppSettings {
            subscriptions: (1..=1024)
                .map(|i| SubscriptionMeta {
                    name: if i == 1 {
                        "Provider".into()
                    } else {
                        format!("Provider ({i})")
                    },
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        measure("names", 100, || {
            settings.unique_subscription_name(black_box("Provider"))
        });
    }
    if run("rates") {
        use meowoo_model::BackendEvent;
        let mut state = AppState::default();
        state.apply_event(BackendEvent::Connections(connections()));
        measure("rates", 200, || {
            let mut snap = std::mem::take(&mut state.connections);
            snap.rates_sampled = false;
            for conn in &mut snap.connections {
                conn.upload += 5;
                conn.download += 16;
            }
            state.apply_event(black_box(BackendEvent::Connections(snap)));
            let current = black_box(&state.connections);
            current
                .connections
                .iter()
                .fold((0, 0), |(u, d), row| (u + row.up_speed, d + row.down_speed))
        });
    }
    if run("regions") {
        use meowoo_model::format::{classify_region, country_badge};
        let aliases = [
            "香港",
            "美国",
            "Tokyo",
            "东京",
            "HK-HKG",
            "US",
            "新加坡",
            "Frankfurt",
            "德国",
            "🇬🇧",
            "GB",
            "SHARE",
            "SIngapore",
            "tw",
            "台北",
            "EU",
            "首尔",
            "大阪",
            "JP2",
            "上海",
            "UK",
            "🇫🇷",
            "Taiwan",
            "🇩🇪",
            "GL",
            "HONG KONG",
        ];
        let names = (0..4096)
            .map(|i| {
                format!(
                    "{}-{:03} | A12 [{}x]",
                    aliases[i % aliases.len()],
                    i,
                    1 + i % 5
                )
            })
            .collect::<Vec<_>>();
        measure("regions", 40, || {
            black_box(&names)
                .iter()
                .map(|name| (classify_region(name), country_badge(name)))
                .collect::<Vec<_>>()
        });
    }
    if run("routing") {
        let mut state = AppState::default();
        let snapshot = ProxiesSnapshot {
            proxies: (0..4096)
                .map(|i| {
                    let name = format!("亚太 {i:04}");
                    let now = (i % 64 == 0).then(|| format!("亚太 {:04}", i + 1));
                    (
                        name.clone(),
                        ProxyNode {
                            name,
                            now,
                            ..Default::default()
                        },
                    )
                })
                .collect(),
        };
        state.proxies = snapshot.clone();
        measure("routing", 160, || {
            state.apply_event(meowoo_model::BackendEvent::Proxies(
                black_box(&snapshot).clone(),
            ));
            (state.route_revision, state.proxies.proxies.len())
        });
    }
    if run("quick") {
        let mut app = AppState::default();
        let mut nodes = Vec::new();
        for i in 0..4096 {
            let name = format!("东京-{i} 专线");
            nodes.push(name.clone());
            app.proxies.proxies.insert(
                name.clone(),
                ProxyNode {
                    name,
                    proxy_type: "VLESS".into(),
                    delay: Some(((i * 137) % 577 + 1) as u16),
                    ..Default::default()
                },
            );
        }
        app.proxies.proxies.insert(
            "PROXY".into(),
            ProxyNode {
                name: "PROXY".into(),
                proxy_type: "Selector".into(),
                all: Some(nodes),
                ..Default::default()
            },
        );
        measure("quick", 120, || app.quick_switch_nodes());
    }
    if run("groups") {
        let mut proxies = ProxiesSnapshot::default();
        let mut order = Vec::new();
        for i in 0..256 {
            let name = format!("策略组-{:03}", (i * 131) % 256);
            order.push(name.clone());
            proxies.proxies.insert(
                name.clone(),
                ProxyNode {
                    name,
                    proxy_type: "Selector".into(),
                    all: Some(vec!["DIRECT".into()]),
                    ..Default::default()
                },
            );
        }
        measure("groups", 300, || {
            proxies.visible_groups_in(black_box(&order))
        });
    }
    if run("rules") {
        let mut raw = Vec::new();
        let mut live = Vec::new();
        for index in 0..4096 {
            let payload = format!("host-{index}.example.org");
            raw.push(format!("DOMAIN-SUFFIX,{payload},DIRECT"));
            live.push(RuleEntry {
                index,
                rule_type: "DomainSuffix".into(),
                proxy: "DIRECT".into(),
                payload,
                ..Default::default()
            });
        }
        let rules = apply_rule_overlay(&raw, None);
        measure("rules", 150, || {
            rules.align_slots_with_live(black_box(&live))
        });
    }
    if run("ledger") {
        let mut ledger = TrafficLedger::default();
        let start = 20_000 * 86400;
        for i in 0..90 * 96 {
            ledger.record_delta(
                start + i * 900,
                TrafficSplitBytes {
                    proxy_down: i + 1,
                    direct_up: 2 * i,
                    ..Default::default()
                },
                Some("active"),
            );
        }
        let now = start + 90 * 86400 - 1;
        measure("ledger", 300, || {
            ledger.summarize(black_box(now), &[], Some("active"))
        });
    }
}
