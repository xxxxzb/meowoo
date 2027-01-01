//! Permanent protocol regression suite for `meowoo-ipc`:
//! - Exhaustive `UiCommand`, `BackendEvent`, `AppState`, and `IpcMessage` serde + frame roundtrips
//! - Partial reads (half-frames), coalesced frames (sticky packets), oversized/empty/malformed frames
//! - Protocol version handshake validation and mismatch rejection
//! - Default `ui.sock` resolution and macOS 104-byte `sun_path` hash fallback under long `MEOWOO_DATA_DIR`

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::{BTreeMap, VecDeque};
use std::io::Cursor;
use std::path::{Path, PathBuf};

use meowoo_ipc::{
    ClientRole, DEFAULT_MAX_FRAME_BYTES, FRAME_HEADER_LEN, FrameDecoder, IpcError, IpcMessage,
    MACOS_SUN_PATH_LIMIT, MAX_UNIX_SOCKET_PATH_BYTES, PROTOCOL_VERSION, UI_SOCKET_FILENAME,
    WindowTarget, decode_frame, decode_frame_with_limit, encode_frame, encode_frame_with_limit,
    encoded_path_len, into_welcome_state, read_frame, read_frame_with_limit,
    resolve_ui_socket_path, resolve_ui_socket_path_with_fallback_dir, validate_hello,
    validate_welcome, write_frame,
};
use meowoo_model::{
    AppSettings, AppState, AppUpdateFailureStage, AppUpdateStatus, BackendEvent,
    CompatibilityStatus, ConnectionEntry, ConnectionMetadata, ConnectionsSnapshot,
    CoreCapabilities, CoreConfigSnapshot, CoreStatus, CoreUpdateInfo, DailyTrafficBucket,
    DailyWeightedBytes, DelayHistoryEntry, DnsCacheStats, DnsConfigStrategy, DnsMode,
    DnsQueryAnswer, DnsResultEntry, ExitInfo, HelperServiceState, HostTrafficSummary,
    LedgerCalibrationSource, LogEntry, LogLevel, ManualUpdateReason, OutboundMode, Page, Port,
    ProcessMemorySnapshot, ProxiesSnapshot, ProxyNode, ProxyTrafficTotals, QuickSwitchNode,
    RuleEntry, RuleExtra, RuleHitSummary, RuleProviderEntry, RuleProvidersSnapshot, RulesSnapshot,
    StatisticsSnapshot, SubscriptionKind, SubscriptionMeta, SubscriptionUsageCalibration,
    SubscriptionUsageConfig, SubscriptionUsageSummary, SystemProxyConflictKind, SystemProxyState,
    SystemProxyTakeoverPrompt, ThemePreference, ToastLevel, ToastNotice, TodayHostItem,
    TodayRuleHitItem, TrafficAccountingSummary, TrafficRoute, TrafficSample, TrafficSplitBytes,
    TunStatus, UiCommand, UpdateChannel, UpdateRestore, UpgradeStage,
};

// Derive the exhaustive match from the very constructors sent through the codec.
macro_rules! roundtrip_variants {
    (
        $wrap:ident,
        $( $ty:ident::$variant:ident $( ( $($args:tt)* ) )? $( { $($fields:tt)* } )? ),+ $(,)?
    ) => {{
        let samples = [
            $( $ty::$variant $( ( $($args)* ) )? $( { $($fields)* } )? ),+
        ];
        for sample in samples {
            #[deny(unreachable_patterns)]
            let tag = match &sample {
                $( $ty::$variant { .. } => stringify!($ty::$variant), )+
            };
            let msg = IpcMessage::$wrap(sample);
            assert_eq!(roundtrip_message(&msg), msg, "roundtrip failed for {tag}");
        }
    }};
}

fn roundtrip_message(msg: &IpcMessage) -> IpcMessage {
    let encoded = encode_frame(msg).expect("encode ipc frame");
    let direct = decode_frame(&encoded).expect("decode single ipc frame");
    assert_eq!(
        &direct,
        msg,
        "direct decode mismatch for {}",
        msg.kind_name()
    );

    let mut decoder = FrameDecoder::new();
    decoder.push(&encoded);
    let streamed = decoder
        .next_frame()
        .expect("stream decode")
        .expect("expected one frame");
    assert!(decoder.is_empty(), "decoder must consume entire frame");
    streamed
}

#[test]
fn fresh_settings_match_the_empty_legacy_document_and_omit_empty_scope_maps() {
    let fresh = AppSettings::default();
    let legacy: AppSettings = serde_json::from_str("{}").unwrap();
    assert_eq!(fresh, legacy);
    assert_eq!(
        serde_json::to_vec(&fresh).unwrap(),
        serde_json::to_vec(&legacy).unwrap()
    );
    let json = serde_json::to_value(fresh).unwrap();
    for key in [
        "rule_overlays",
        "usage_estimates",
        "proxy_group_orders",
        "node_favorites",
        "node_recents",
        "dialer_overrides",
    ] {
        assert!(json.get(key).is_none(), "{key}");
    }
}

#[test]
fn menu_bar_rates_default_on_and_stay_off_after_reload() {
    assert!(AppSettings::default().show_menu_bar_rates);
    let mut settings: AppSettings = serde_json::from_str("{}").unwrap();
    assert!(settings.show_menu_bar_rates);

    settings.show_menu_bar_rates = false;
    let saved = serde_json::to_value(settings).unwrap();
    assert_eq!(saved["show_menu_bar_rates"], false);
    let reloaded: AppSettings = serde_json::from_value(saved).unwrap();
    assert!(!reloaded.show_menu_bar_rates);
}

#[test]
fn settings_keep_the_six_legacy_maps_sparse_in_both_directions() {
    let legacy = serde_json::json!({
        "rule_overlays": {"__default__": {"added_rules": ["MATCH,DIRECT"]}, "a": {}},
        "usage_estimates": {"b": meowoo_model::StatsUsageConfig::default()},
        "proxy_group_orders": {"a": ["group"]},
        "node_favorites": {"__default__": ["boot"], "a": []},
        "node_recents": {"b": ["recent"]},
        "dialer_overrides": {"a": {"exit": "front"}, "b": {}}
    });
    let settings: AppSettings = serde_json::from_value(legacy.clone()).unwrap();
    assert_eq!(settings.favorite_nodes(), ["boot"]);
    assert_eq!(
        settings.active_rule_overlay().unwrap().added_rules,
        ["MATCH,DIRECT"]
    );
    assert!(settings.usage_estimate("a").is_none());
    assert!(settings.usage_estimate("b").is_some());
    assert_eq!(settings.dialer_overrides("a").unwrap()["exit"], "front");

    let mut expected = serde_json::to_value(AppSettings::default()).unwrap();
    assert!(expected.get("subscription_states").is_none());
    for (name, map) in legacy.as_object().unwrap() {
        assert!(expected.get(name).is_none());
        expected[name] = map.clone();
    }
    assert_eq!(serde_json::to_value(&settings).unwrap(), expected);
}

#[test]
fn all_ui_command_variants_roundtrip_through_ipc_framing() {
    let preferences = meowoo_model::UsagePreferences {
        quota_bytes: 200 << 30,
        reset_day: 15,
        reset_offset: meowoo_model::BillingOffset::from_minutes(345).expect("Nepal offset"),
        auto_parse_multiplier: true,
        alerts_enabled: true,
        system_notifications_enabled: true,
        alert_thresholds_pct: vec![80, 90],
    };

    roundtrip_variants!(
        command,
        UiCommand::SetMode(OutboundMode::Global),
        UiCommand::ToggleSystemProxy,
        UiCommand::ForceTakeoverSystemProxy,
        UiCommand::ToggleTun,
        UiCommand::InstallHelper,
        UiCommand::UninstallHelper,
        UiCommand::SelectProxy {
            subscription_id: Some("sub-1".into()),
            group: "节点选择".into(),
            node: "香港 01".into(),
        },
        UiCommand::SetDialerProxy {
            subscription_id: "sub".into(),
            exit: "住宅".into(),
            front: Some("香港".into()),
        },
        UiCommand::TestChainDelay {
            subscription_id: Some("sub".into()),
            exit: "住宅".into(),
        },
        UiCommand::TestGroupDelay {
            subscription_id: Some("sub".into()),
            group: "节点选择".into(),
        },
        UiCommand::CloseConnection("conn-42".into()),
        UiCommand::SetPrivacyMode(true),
        UiCommand::RefreshExit,
        UiCommand::SetDomainHistory(true),
        UiCommand::CloseConnections(vec!["test-id".into()]),
        UiCommand::DiagnoseSite {
            request: 2,
            domain: "example.test".into(),
        },
        UiCommand::CloseAllConnections,
        UiCommand::ToggleRule {
            revision: 42,
            index: 3,
            disabled: true,
        },
        UiCommand::ReorderRule {
            revision: 42,
            from: 4,
            to: 1,
        },
        UiCommand::AppendRule {
            request_id: 78,
            subscription_id: Some("sub-a".into()),
            rule: "DOMAIN-SUFFIX,example.org,DIRECT".into(),
        },
        UiCommand::RefreshRuleProvider("reject-list".into()),
        UiCommand::RefreshAllRuleProviders,
        UiCommand::QueryDns("chatgpt.com".into()),
        UiCommand::FlushDnsCache,
        UiCommand::FlushFakeIp,
        UiCommand::SetMixedPort(Port::try_new(17891).unwrap()),
        UiCommand::SetAllowLan(true),
        UiCommand::SetSystemProxyBypass(vec!["127.0.0.1".into(), "corp.local".into()]),
        UiCommand::SetDnsStrategy(DnsConfigStrategy::Override),
        UiCommand::SetIpv6(true),
        UiCommand::SetDnsMode(DnsMode::RedirHost),
        UiCommand::SetDnsUpstream("https://223.5.5.5/dns-query".into()),
        UiCommand::SetLogLevel(LogLevel::Warning),
        UiCommand::SetShowMenuBarRates(false),
        UiCommand::SetLaunchAtLogin(true),
        UiCommand::SetAutoCheckAppUpdate(false),
        UiCommand::SetUpdateChannel(UpdateChannel::Alpha),
        UiCommand::CheckAppUpdate,
        UiCommand::RestartToApplyAppUpdate,
        UiCommand::OpenAppReleasePage("https://github.com/xxxxzb/meowoo/releases".into()),
        UiCommand::CheckCoreUpdate,
        UiCommand::StartCoreUpgrade {
            version: "0.31.0".into(),
            channel: UpdateChannel::Stable,
        },
        UiCommand::ReloadConfig,
        UiCommand::PreviewSubscription {
            request_id: 42,
            source: "proxies: []".into(),
        },
        UiCommand::ConfirmSubscription {
            request_id: 42,
            name: "demo".into(),
            activate: false,
        },
        UiCommand::DiscardSubscriptionPreview(42),
        UiCommand::AddRemoteSubscription {
            name: "主订阅".into(),
            url: "https://example.invalid/feed.yaml".into(),
        },
        UiCommand::AddLocalProfile {
            name: "本地配置".into(),
            path: "/tmp/example-profile.yaml".into(),
        },
        UiCommand::AddProxyLinks {
            name: "手工节点".into(),
            content: "ss://example".into(),
        },
        UiCommand::SwitchSubscription("sub-1".into()),
        UiCommand::RefreshSubscription("sub-1".into()),
        UiCommand::LoadSubscriptionSource("sub-1".into()),
        UiCommand::EditSubscription {
            id: "sub-1".into(),
            name: "新名称".into(),
            source: Some("https://example.invalid/updated.yaml".into()),
        },
        UiCommand::DeleteSubscription("sub-1".into()),
        UiCommand::SaveUsagePreferences {
            request_id: 42,
            subscription_id: "sub-1".into(),
            preferences: Some(preferences),
        },
        UiCommand::CalibrateSubscriptionUsage {
            subscription_id: "sub-1".into(),
            used_bytes: 55_555_555,
        },
        UiCommand::SyncSubscriptionUsage {
            request_id: 3,
            subscription_id: "sub-1".into()
        },
        UiCommand::RetryCore,
        UiCommand::OpenLogFolder,
        UiCommand::RevealConfigFile,
        UiCommand::SetTheme(ThemePreference::Light),
        UiCommand::SetWindowMaterial(meowoo_model::WindowMaterial::Glass),
        UiCommand::SetManualExitCheck(true),
        UiCommand::SetProxyGroupOrder {
            subscription_id: Some("a".into()),
            order: vec!["组".into()]
        },
        UiCommand::ToggleFavoriteNode {
            subscription_id: None,
            node: "test".into()
        },
        UiCommand::WindowPage(Page::Settings),
        UiCommand::SetUiVisibility {
            main_visible: true,
            popover_visible: false,
        },
        UiCommand::Quit,
    );
}

#[test]
fn all_backend_event_variants_and_nested_enums_roundtrip_through_ipc_framing() {
    let mut custom_settings = AppSettings {
        theme: ThemePreference::Light,
        mixed_port: Port::try_new(17890).unwrap(),
        allow_lan: true,
        dns_strategy: DnsConfigStrategy::Override,
        ipv6: true,
        dns_mode: DnsMode::RedirHost,
        dns_upstream: "https://dns.alidns.com/dns-query".into(),
        log_level: LogLevel::Debug,
        show_menu_bar_rates: false,
        launch_at_login: true,
        auto_check_app_update: false,
        update_channel: UpdateChannel::Alpha,
        active_subscription_id: Some("sub-1".into()),
        subscriptions: vec![SubscriptionMeta {
            id: "sub-1".into(),
            name: "示例订阅".into(),
            kind: SubscriptionKind::Remote,
            source_label: "example.invalid".into(),
            has_local_source: false,
            node_count: 12,
            used_bytes: Some(5_120),
            total_bytes: Some(100_000),
            expire_date: Some("2027-01-01".into()),
            updated_label: Some("刚刚".into()),
            updated_at_unix: None,
            userinfo_synced_at_unix: Some(1_765_000_000),
            usage_sync_error: None,
            display_number: Some(2),
        }],
        ..AppSettings::default()
    };

    custom_settings.toggle_favorite_node("香港 01");
    custom_settings.record_recent_node("日本 02");
    let usage = custom_settings.usage_estimate_mut(Some("sub-1"));
    usage.system_notifications_enabled = true;
    usage
        .fired_alerts_by_cycle
        .insert("2026-12-01".into(), vec![80]);
    let mut proxies_map = BTreeMap::new();
    proxies_map.insert(
        "节点选择".into(),
        ProxyNode {
            name: "节点选择".into(),
            proxy_type: "Selector".into(),
            alive: true,
            udp: true,
            delay: Some(38),
            now: Some("香港 01".into()),
            all: Some(vec!["香港 01".into(), "DIRECT".into()]),
            fixed: None,
            test_url: Some("https://www.gstatic.com/generate_204".into()),
            expected_status: Some("204".into()),
            provider_name: "default".into(),
            hidden: Some(false),
            icon: None,
            history: vec![DelayHistoryEntry {
                time: "2026-12-06T00:00:00Z".into(),
                delay: 38,
            }],
        },
    );

    let mut rule_providers = BTreeMap::new();
    rule_providers.insert(
        "reject".into(),
        RuleProviderEntry {
            name: "reject".into(),
            provider_type: "Rule".into(),
            behavior: "domain".into(),
            format: "yaml".into(),
            rule_count: 256,
            updated_at: "2026-12-06T00:00:00Z".into(),
            vehicle_type: "HTTP".into(),
        },
    );

    let mut stat_by_proxy = BTreeMap::new();
    stat_by_proxy.insert(
        "香港 01".into(),
        ProxyTrafficTotals {
            upload: 2048,
            download: 8192,
        },
    );

    let sub_summary = SubscriptionUsageSummary {
        subscription_id: "sub-1".into(),
        config: SubscriptionUsageConfig {
            enabled: true,
            quota_bytes: Some(100_000_000),
            reset_day: Some(1),
            reset_offset: meowoo_model::BillingOffset::from_minutes(345).expect("Nepal offset"),
        },
        calibration: SubscriptionUsageCalibration {
            baseline_used_bytes: 10_000_000,
            calibrated_at_unix: 1_765_000_000,
            delta_since_calibration_bytes: 2_345_678,
            cycle_key: Some("2025-12-01".into()),
            source: LedgerCalibrationSource::ProviderHeader,
            post_calibration_daily_weighted: vec![DailyWeightedBytes {
                day_epoch: 20_427,
                weighted_bytes: 2_345_678,
            }],
        },
        effective_quota_bytes: Some(100_000_000),
        estimated_used_bytes: 12_345_678,
        remaining_bytes: Some(87_654_322),
        usage_ratio: Some(0.123_456_78),
        avg_daily_proxy_bytes: 1_500_000,
        estimated_days_remaining: Some(58),
        current_cycle_key: Some("2025-12-01".into()),
        cycle_weighted_proxy_bytes: 2_345_678,
        cycle_daily_weighted_bytes: vec![DailyWeightedBytes {
            day_epoch: 20_427,
            weighted_bytes: 2_345_678,
        }],
        calibration_in_current_cycle: true,
    };
    let mut sub_usages = BTreeMap::new();
    sub_usages.insert("sub-1".into(), sub_summary.clone());

    let accounting = TrafficAccountingSummary {
        as_of_unix: 1_765_000_100,
        today: TrafficSplitBytes {
            proxy_up: 100,
            proxy_down: 200,
            direct_up: 30,
            direct_down: 40,
        },
        last_7d: TrafficSplitBytes {
            proxy_up: 1_000,
            proxy_down: 2_000,
            direct_up: 300,
            direct_down: 400,
        },
        last_30d: TrafficSplitBytes {
            proxy_up: 10_000,
            proxy_down: 20_000,
            direct_up: 3_000,
            direct_down: 4_000,
        },
        last_90d: TrafficSplitBytes {
            proxy_up: 30_000,
            proxy_down: 60_000,
            direct_up: 9_000,
            direct_down: 12_000,
        },
        hourly_bucket_count: 24,
        local_offset_seconds: 28_800,
        unclassified_by_day: vec![(20_427, 55)],
        domain_history_enabled: true,
        sampled_rankings: BTreeMap::from([(
            meowoo_model::StatsRange::Days30,
            meowoo_model::traffic_ledger::PeriodRankings {
                apps: meowoo_model::traffic_ledger::SampledRanking {
                    days: 1,
                    sampled_bytes: 200,
                    items: vec![meowoo_model::SplitRankItem {
                        name: "Browser".into(),
                        bytes: 200,
                        ..Default::default()
                    }],
                },
                ..Default::default()
            },
        )]),
        daily_history: vec![DailyTrafficBucket {
            day_epoch: 20_427,
            date: "2026-12-06".into(),
            split: TrafficSplitBytes {
                proxy_up: 100,
                proxy_down: 200,
                direct_up: 30,
                direct_down: 40,
            },
        }],
        active_subscription_usage: Some(sub_summary),
        subscription_usages: sub_usages,
        subscription_daily_history: BTreeMap::from([(
            "sub-1".into(),
            vec![DailyTrafficBucket::default()],
        )]),
    };

    roundtrip_variants!(
        event,
        BackendEvent::UpdateRestore(UpdateRestore::Restoring),
        BackendEvent::CoreStatus(CoreStatus::Running {
            version: "0.30.0".into(),
            pid: Some(12345),
            started_at_unix: 1_765_000_000,
            under_helper: true,
        }),
        BackendEvent::Capabilities {
            capabilities: CoreCapabilities {
                statistics: true,
                rules_disable: true,
                rules_reorder: true,
                rules_append: true,
                dns_results: true,
                dns_cache_stats: true,
                dns_fakeip_pool_stats: true,
            },
            dns_stats: Some(DnsCacheStats {
                entries: 512,
                hit_rate_pct: 94.12,
                fakeip_used: 128,
                fakeip_capacity: 65_534,
                fakeip_cidr: "198.18.0.0/16".into(),
            }),
        },
        BackendEvent::Traffic(TrafficSample {
            up: 12_345,
            down: 987_654,
            up_total: 1_000_000,
            down_total: 9_000_000,
        }),
        BackendEvent::TrafficAccounting(Box::new(accounting)),
        BackendEvent::ProcessMemory(ProcessMemorySnapshot {
            client_bytes: Some(32 * 1024 * 1024),
            core_bytes: Some(18 * 1024 * 1024),
        }),
        BackendEvent::Statistics(StatisticsSnapshot {
            upload_total: 2048,
            download_total: 8192,
            proxies: stat_by_proxy,
        }),
        BackendEvent::ProxyDialers([("住宅".into(), "香港".into())].into()),
        BackendEvent::Proxies(ProxiesSnapshot {
            proxies: proxies_map,
        }),
        BackendEvent::GroupDelayTesting {
            group: "节点选择".into(),
            testing: true,
        },
        BackendEvent::Connections(ConnectionsSnapshot {
            rates_sampled: false,
            upload_total: 2048,
            download_total: 8192,
            memory: 14_000_000,
            connections: vec![ConnectionEntry {
                id: "conn-1".into(),
                metadata: ConnectionMetadata {
                    network: "tcp".into(),
                    conn_type: "Https".into(),
                    source_ip: "127.0.0.1".into(),
                    destination_ip: "104.18.32.47".into(),
                    source_port: 54321,
                    destination_port: 443,
                    host: "chatgpt.com".into(),
                    dns_mode: "fake-ip".into(),
                    process: "Safari".into(),
                    process_path: "/Applications/Safari.app".into(),
                    sniff_host: "chatgpt.com".into(),
                    inbound_name: "mixed-in".into(),
                    inbound_port: 7890,
                },
                upload: 1024,
                download: 4096,
                start: "2026-12-06T00:00:00Z".into(),
                chains: vec!["香港 01".into(), "节点选择".into()],
                rule: "DOMAIN-SUFFIX".into(),
                rule_payload: "chatgpt.com".into(),
                down_speed: 512_000,
                up_speed: 64_000,
            }],
        }),
        BackendEvent::Rules(RulesSnapshot {
            rules: vec![RuleEntry {
                index: 0,
                rule_type: "DOMAIN-SUFFIX".into(),
                payload: "chatgpt.com".into(),
                proxy: "节点选择".into(),
                size: 1,
                extra: RuleExtra {
                    disabled: false,
                    hit_count: 19,
                    hit_at: "2026-12-06T00:00:00Z".into(),
                    miss_count: 2,
                    miss_at: String::new(),
                },
            }],
        }),
        BackendEvent::RuleProviders(RuleProvidersSnapshot {
            providers: rule_providers,
        }),
        BackendEvent::DnsResults(vec![DnsResultEntry {
            name: "chatgpt.com".into(),
            ips: vec!["104.18.32.47".into()],
            from_server: Some("https://223.5.5.5/dns-query".into()),
            ttl: 60,
        }]),
        BackendEvent::DnsQueryAnswer(DnsQueryAnswer {
            name: "chatgpt.com".into(),
            answer: Some("104.18.32.47".into()),
            is_fake_ip: false,
            source: "DoH".into(),
            elapsed_ms: 14.5,
            ttl: Some(60),
        }),
        BackendEvent::LogsBatch(vec![LogEntry {
            id: 42,
            timestamp: "12:00:00".into(),
            level: LogLevel::Info,
            module: "meow::tunnel".into(),
            message: "connected via 香港 01".into(),
        }]),
        BackendEvent::Config(CoreConfigSnapshot {
            mode: "rule".into(),
            log_level: "info".into(),
            mixed_port: 7890,
            socks_port: 0,
            http_port: 0,
            allow_lan: false,
            bind_address: "127.0.0.1".into(),
            ipv6: true,
            tun_enable: true,
        }),
        BackendEvent::Settings(Box::new(custom_settings)),
        BackendEvent::ActivePort(Port::try_new(7890).unwrap()),
        BackendEvent::SystemProxy(SystemProxyState::Ours { port: 7890 }),
        BackendEvent::SystemProxyTakeoverRequired(SystemProxyTakeoverPrompt {
            endpoint: "127.0.0.1:6152".into(),
            our_port: 7890,
            kind: SystemProxyConflictKind::ActiveLocalProxy,
        }),
        BackendEvent::Tun(TunStatus::Running),
        BackendEvent::HelperService(HelperServiceState::Installed),
        BackendEvent::SiteDiagnosis(Default::default()),
        BackendEvent::RuleSaved {
            request_id: 78,
            index: Some(1),
        },
        BackendEvent::PrivacyMode {
            enabled: true,
            persisted: false,
        },
        BackendEvent::RouteChanged {
            selection_complete: true,
        },
        BackendEvent::ExitChecking(1),
        BackendEvent::ExitIp {
            request: 1,
            checked_at: 42,
            country: None,
            ip: Some("203.0.113.10".into()),
            location: Some("Hong Kong".into()),
        },
        BackendEvent::CoreUpdateChecked(CoreUpdateInfo {
            latest_version: "0.31.0".into(),
            channel: UpdateChannel::Stable,
            compatibility: CompatibilityStatus::Supported,
            is_newer: true,
        }),
        BackendEvent::CoreUpdateChecking(true),
        BackendEvent::CoreUpgradeProgress {
            received_bytes: 8_400_000,
            total_bytes: 24_500_000,
        },
        BackendEvent::CoreUpgradeStage(UpgradeStage::Validating),
        BackendEvent::AppUpdateStatus(AppUpdateStatus::ReadyToRestart {
            version: "0.6.0".into(),
            release_url: "https://github.com/xxxxzb/meowoo/releases/tag/v0.6.0".into(),
            notes: Some("Release notes".into()),
        }),
        BackendEvent::RequestAppQuitForUpdate,
        BackendEvent::Subscriptions(
            vec![SubscriptionMeta {
                id: "sub-1".into(),
                name: "主订阅".into(),
                kind: SubscriptionKind::LocalFile,
                source_label: "sub.yaml".into(),
                has_local_source: true,
                node_count: 8,
                used_bytes: None,
                total_bytes: None,
                expire_date: None,
                updated_label: Some("刚刚".into()),
                updated_at_unix: None,
                userinfo_synced_at_unix: None,
                usage_sync_error: None,
                display_number: None,
            }],
            Some("sub-1".into()),
        ),
        BackendEvent::UsagePreferencesSaved {
            request_id: 42,
            subscription_id: "a".into(),
            result: Err("保存失败".into())
        },
        BackendEvent::SubscriptionUsageSyncFinished {
            request_id: 3,
            subscription_id: "a".into()
        },
        BackendEvent::SubscriptionPreview {
            request_id: 42,
            result: Ok(meowoo_model::SubscriptionPreview {
                kind: meowoo_model::SubscriptionSourceInputKind::Yaml,
                source_label: "YAML".into(),
                suggested_name: "demo".into(),
                node_count: 3,
            }),
        },
        BackendEvent::SubscriptionImportResult {
            request_id: 42,
            result: Ok("sub-2".into()),
        },
        BackendEvent::SubscriptionImportFinished {
            ok: false,
            error: Some("订阅下载超时".into()),
        },
        BackendEvent::SubscriptionSourceLoaded {
            id: "sub-1".into(),
            source: Some("https://example.invalid/feed.yaml".into()),
        },
        BackendEvent::SubscriptionEditFinished {
            id: "sub-1".into(),
            ok: true,
            error: None,
        },
        BackendEvent::ConfigPath("~/Library/Application Support/Meowoo/config.yaml".into()),
        BackendEvent::SystemHostsRuleCount(2),
        BackendEvent::Toast(ToastNotice::new(
            ToastLevel::Warning,
            "系统代理冲突",
            Some("检测到其他代理软件正在接管系统代理".into()),
            Some("endpoint=127.0.0.1:6152".into()),
        )),
    );

    let extra_events = vec![
        BackendEvent::SubscriptionPreview {
            request_id: 42,
            result: Err("读取失败".into()),
        },
        BackendEvent::SubscriptionImportResult {
            request_id: 42,
            result: Err("保存失败".into()),
        },
        BackendEvent::UpdateRestore(UpdateRestore::WaitingForPort),
        BackendEvent::UpdateRestore(UpdateRestore::Reconnecting),
        BackendEvent::UpdateRestore(UpdateRestore::Idle),
        BackendEvent::CoreUpdateChecking(false),
        BackendEvent::CoreStatus(CoreStatus::Stopped),
        BackendEvent::CoreStatus(CoreStatus::Starting { attempt: 2 }),
        BackendEvent::CoreStatus(CoreStatus::Backoff {
            attempt: 3,
            wait_secs: 4,
            reason: "exit 1".into(),
        }),
        BackendEvent::CoreStatus(CoreStatus::GaveUp {
            reason: "5 consecutive crashes".into(),
        }),
        BackendEvent::CoreStatus(CoreStatus::Upgrading {
            previous: meowoo_model::PreUpgradeCore::Alive(Default::default()),
            from_version: "0.30.0".into(),
            to_version: "0.31.0".into(),
            stage: UpgradeStage::HealthChecking,
        }),
        BackendEvent::CoreStatus(CoreStatus::RollingBack {
            to_version: "0.30.0".into(),
            reason: "health check timeout".into(),
        }),
        BackendEvent::CoreUpgradeProgress {
            received_bytes: 8_400_000,
            total_bytes: 0,
        },
        BackendEvent::AppUpdateStatus(AppUpdateStatus::Idle),
        BackendEvent::AppUpdateStatus(AppUpdateStatus::Checking { manual: true }),
        BackendEvent::AppUpdateStatus(AppUpdateStatus::UpToDate {
            checked_at_unix: 1_765_000_000,
        }),
        BackendEvent::AppUpdateStatus(AppUpdateStatus::Downloading {
            version: "0.6.0".into(),
            received_bytes: 1_024,
            total_bytes: 4_096,
        }),
        BackendEvent::AppUpdateStatus(AppUpdateStatus::Verifying {
            version: "0.6.0".into(),
        }),
        BackendEvent::AppUpdateStatus(AppUpdateStatus::ManualDownloadRequired {
            version: "0.6.0".into(),
            release_url: "https://example.invalid/release".into(),
            reason: ManualUpdateReason::AppTranslocation,
            notes: None,
        }),
        BackendEvent::AppUpdateStatus(AppUpdateStatus::Installing {
            version: "0.6.0".into(),
        }),
        BackendEvent::AppUpdateStatus(AppUpdateStatus::Failed {
            stage: AppUpdateFailureStage::Verify,
            reason: "signature mismatch".into(),
            retryable: true,
        }),
        BackendEvent::Tun(TunStatus::Off),
        BackendEvent::Tun(TunStatus::InstallingHelper),
        BackendEvent::Tun(TunStatus::BlockedByOther {
            reason: "utun busy".into(),
        }),
        BackendEvent::Tun(TunStatus::HelperVersionMismatch {
            installed: 1,
            expected: 2,
        }),
        BackendEvent::SystemProxy(SystemProxyState::Off),
        BackendEvent::SystemProxy(SystemProxyState::OtherApp {
            endpoint: "127.0.0.1:6152".into(),
        }),
        BackendEvent::HelperService(HelperServiceState::VersionMismatch {
            installed: 1,
            expected: 2,
        }),
    ];
    for kind in [
        meowoo_model::SubscriptionSourceInputKind::RemoteUrl,
        meowoo_model::SubscriptionSourceInputKind::LocalPath,
        meowoo_model::SubscriptionSourceInputKind::ProxyLinks,
    ] {
        let msg = IpcMessage::event(BackendEvent::SubscriptionPreview {
            request_id: u64::MAX,
            result: Ok(meowoo_model::SubscriptionPreview {
                kind,
                source_label: "demo".into(),
                suggested_name: "测试订阅".into(),
                node_count: 1,
            }),
        });
        assert_eq!(roundtrip_message(&msg), msg);
    }
    for ev in extra_events {
        let msg = IpcMessage::event(ev);
        assert_eq!(roundtrip_message(&msg), msg);
    }
}

#[test]
fn shared_usage_names_remain_legacy_string_pairs_in_both_directions() {
    let nodes = serde_json::json!([["东京 01 · 1.5x", 234], ["香港 01", u64::MAX], ["", 0]]);
    let cycle = serde_json::json!({
        "cycle_key":"2026-12-01",
        "cycle_days":31,
        "elapsed_days":2,
        "daily_cumulative_raw_bytes":[1, 2],
        "node_raw_bytes":nodes,
    });
    let mut wire = serde_json::to_value(IpcMessage::welcome(AppState::default())).unwrap();
    wire["state"]["stats"]["usage_telemetry_by_sub"]["plan"] = cycle.clone();
    wire["state"]["popover_node_raw_bytes"] = nodes.clone();
    let decoded: IpcMessage = serde_json::from_value(wire).unwrap();
    let app = into_welcome_state(roundtrip_message(&decoded)).unwrap();
    let telemetry = &app.stats.usage_telemetry_by_sub["plan"];
    assert_eq!(&*telemetry.node_raw_bytes[0].0, "东京 01 · 1.5x");
    let cloned = telemetry.clone();
    assert!(std::sync::Arc::ptr_eq(
        &cloned.node_raw_bytes[0].0,
        &telemetry.node_raw_bytes[0].0
    ));
    let legacy = serde_json::to_value(app).unwrap();
    assert_eq!(legacy["stats"]["usage_telemetry_by_sub"]["plan"], cycle);
    assert_eq!(legacy["popover_node_raw_bytes"], nodes);
    let old: Vec<(String, u64)> =
        serde_json::from_value(legacy["popover_node_raw_bytes"].clone()).unwrap();
    assert_eq!(old[1], ("香港 01".into(), u64::MAX));
}

#[test]
fn welcome_preserves_resident_data_and_ignores_legacy_window_controls() {
    let mut app = AppState::demo_fixture(ThemePreference::Dark, true);
    app.page = Page::Settings;
    app.focus_app_update = true;
    app.app_update_confirmed = true;
    app.testing_group = Some("OpenAI".into());
    app.toast = Some(ToastNotice::new(
        ToastLevel::Error,
        "失败",
        None,
        Some("详情".into()),
    ));
    let mut wire = serde_json::to_value(IpcMessage::welcome(app.clone())).unwrap();
    let state = wire["state"].as_object_mut().unwrap();
    for key in [
        "selected_group",
        "proxy_region",
        "proxy_sort",
        "proxy_search",
        "conn_filter",
        "conn_search",
        "conn_paused",
        "selected_conn_id",
        "rule_policy_filter",
        "rule_search",
        "add_rule_open",
        "add_rule_draft",
        "dns_query_draft",
        "dns_search",
        "log_level_filter",
        "log_search",
        "log_paused",
        "add_sub_open",
        "add_sub_name",
        "add_sub_source",
        "sub_importing",
        "empty_sub_error",
        "port_draft",
        "toast_details_open",
        "traffic_window",
    ] {
        assert!(!state.contains_key(key), "unexpected window field {key}");
    }
    for key in [
        "tab",
        "range",
        "rank_dim",
        "rank_live",
        "selected_subscription_id",
    ] {
        assert!(
            state["stats"].get(key).is_none(),
            "unexpected stats selection {key}"
        );
    }
    state.insert("conn_paused".into(), true.into());
    state.insert("selected_group".into(), "stale".into());
    state.insert("toast_details_open".into(), true.into());
    state.get_mut("stats").unwrap()["selected_subscription_id"] = "stale".into();
    let decoded = into_welcome_state(serde_json::from_value(wire).unwrap()).unwrap();
    app.stats.selected_subscription_id = None;
    assert_eq!(decoded, app);
}

#[test]
fn app_state_and_auxiliary_app_state_types_roundtrip_losslessly() {
    let welcome_default = IpcMessage::welcome(AppState::default());
    assert_eq!(roundtrip_message(&welcome_default), welcome_default);

    let mut rich = AppState::demo_fixture(ThemePreference::Dark, true);
    rich.page = Page::Stats;
    rich.stats.selected_subscription_id = None;
    rich.sysproxy_takeover = Some(SystemProxyTakeoverPrompt {
        endpoint: "PAC Auto-Config".into(),
        our_port: 7890,
        kind: SystemProxyConflictKind::PacAutoConfig,
    });
    rich.core_update = Some(CoreUpdateInfo {
        latest_version: "0.31.0".into(),
        channel: UpdateChannel::Alpha,
        compatibility: CompatibilityStatus::UnverifiedHigher,
        is_newer: true,
    });
    rich.toast = Some(ToastNotice::new(
        ToastLevel::Error,
        "内核异常",
        Some("启动失败".into()),
        Some("stderr: bind failed".into()),
    ));
    // Populate private `prev_conn_bytes` via `apply_event(BackendEvent::Connections(_))`.
    let conn_snap = rich.connections.clone();
    rich.apply_event(BackendEvent::Connections(conn_snap));
    if let Some(first) = rich.connections.connections.first_mut() {
        first.down_speed = 1_234_567;
        first.up_speed = 89_101;
    }

    let welcome_rich = IpcMessage::welcome(rich.clone());
    let decoded_rich = roundtrip_message(&welcome_rich);
    assert_eq!(decoded_rich, welcome_rich);
    let owned_state = into_welcome_state(decoded_rich).expect("valid welcome");
    assert_eq!(owned_state, rich);

    // Popover snapshot (populates private `popover_node_raw_bytes`)
    let welcome_popover = IpcMessage::welcome(rich.popover_snapshot());
    assert_eq!(roundtrip_message(&welcome_popover), welcome_popover);

    let exit_info = ExitInfo {
        name: "香港 01".into(),
        badge: "HK".into(),
        subtitle: "VLESS".into(),
        delay_ms: Some(29),
        route_hops: vec!["节点选择".into(), "香港 01".into()],
        exit_ip: Some("203.0.113.7".into()),
        location: Some("Hong Kong".into()),
        stability: Some("99.8%".into()),
    };
    assert_eq!(
        serde_json::from_str::<ExitInfo>(&serde_json::to_string(&exit_info).unwrap()).unwrap(),
        exit_info
    );

    let rule_hit = RuleHitSummary {
        rule_text: "DOMAIN-SUFFIX,chatgpt.com".into(),
        policy: "节点选择".into(),
        pct: 42,
        muted: false,
    };
    assert_eq!(
        serde_json::from_str::<RuleHitSummary>(&serde_json::to_string(&rule_hit).unwrap()).unwrap(),
        rule_hit
    );

    let host_summary = HostTrafficSummary {
        host: "chatgpt.com".into(),
        app: "Safari".into(),
        badge_char: "S".into(),
        total_bytes: 99_999,
    };
    assert_eq!(
        serde_json::from_str::<HostTrafficSummary>(&serde_json::to_string(&host_summary).unwrap())
            .unwrap(),
        host_summary
    );

    let today_host = TodayHostItem {
        host: "github.com".into(),
        subtitle: "git · 3 连接".into(),
        badge: "G".into(),
        total_bytes: 8_192,
        route: TrafficRoute::Proxy,
    };
    assert_eq!(
        serde_json::from_str::<TodayHostItem>(&serde_json::to_string(&today_host).unwrap())
            .unwrap(),
        today_host
    );

    let today_rule = TodayRuleHitItem {
        rule_text: "MATCH".into(),
        policy: "DIRECT".into(),
        connections: 12,
        pct: 33,
        route: TrafficRoute::Direct,
    };
    assert_eq!(
        serde_json::from_str::<TodayRuleHitItem>(&serde_json::to_string(&today_rule).unwrap())
            .unwrap(),
        today_rule
    );

    let quick_node = QuickSwitchNode {
        name: "日本 01".into(),
        subtitle: Some("Tokyo".into()),
        badge: "JP".into(),
        delay_ms: Some(45),
        selected: true,
        is_group: false,
    };
    assert_eq!(
        serde_json::from_str::<QuickSwitchNode>(&serde_json::to_string(&quick_node).unwrap())
            .unwrap(),
        quick_node
    );
}

#[test]
fn all_ipc_message_variants_and_handshake_validation_work_and_reject_mismatches() {
    let messages = vec![
        IpcMessage::hello(ClientRole::UiWindow),
        IpcMessage::hello(ClientRole::Launcher),
        IpcMessage::welcome(AppState::default()),
        IpcMessage::command(UiCommand::ToggleSystemProxy),
        IpcMessage::event(BackendEvent::RequestAppQuitForUpdate),
        IpcMessage::ActivateWindow { target: None },
        IpcMessage::ActivateWindow {
            target: Some(WindowTarget::Main),
        },
        IpcMessage::ActivateWindow {
            target: Some(WindowTarget::Popover),
        },
        IpcMessage::OpenMainWindow { page: None },
        IpcMessage::OpenMainWindow {
            page: Some(Page::Settings),
        },
        IpcMessage::Shutdown { reason: None },
        IpcMessage::Shutdown {
            reason: Some("user_requested_quit".into()),
        },
    ];

    for msg in &messages {
        assert_eq!(&roundtrip_message(msg), msg);
    }

    assert_eq!(
        validate_hello(&IpcMessage::hello(ClientRole::UiWindow)).unwrap(),
        ClientRole::UiWindow
    );
    assert_eq!(
        validate_hello(&IpcMessage::hello(ClientRole::Launcher)).unwrap(),
        ClientRole::Launcher
    );
    let welcome = IpcMessage::welcome(AppState::default());
    assert_eq!(validate_welcome(&welcome).unwrap(), &AppState::default());
    assert_eq!(into_welcome_state(welcome).unwrap(), AppState::default());

    for bad_ver in [0, PROTOCOL_VERSION - 1, PROTOCOL_VERSION + 1, u32::MAX] {
        let bad_hello = IpcMessage::Hello {
            protocol_version: bad_ver,
            role: ClientRole::UiWindow,
        };
        let err = validate_hello(&bad_hello).unwrap_err();
        assert!(
            matches!(
                err,
                IpcError::VersionMismatch {
                    received,
                    expected: PROTOCOL_VERSION,
                } if received == bad_ver
            ),
            "expected VersionMismatch for Hello v{bad_ver}, got {err:?}"
        );

        let bad_welcome = IpcMessage::Welcome {
            protocol_version: bad_ver,
            state: Box::new(AppState::default()),
        };
        let err_ref = validate_welcome(&bad_welcome).unwrap_err();
        assert!(matches!(
            err_ref,
            IpcError::VersionMismatch {
                received,
                expected: PROTOCOL_VERSION,
            } if received == bad_ver
        ));
        let err_owned = into_welcome_state(bad_welcome).unwrap_err();
        assert!(matches!(
            err_owned,
            IpcError::VersionMismatch {
                received,
                expected: PROTOCOL_VERSION,
            } if received == bad_ver
        ));
    }

    let shutdown = IpcMessage::Shutdown { reason: None };
    assert!(matches!(
        validate_hello(&shutdown).unwrap_err(),
        IpcError::UnexpectedHandshake {
            expected: "hello",
            actual: "shutdown",
        }
    ));
    assert!(matches!(
        validate_welcome(&shutdown).unwrap_err(),
        IpcError::UnexpectedHandshake {
            expected: "welcome",
            actual: "shutdown",
        }
    ));
    assert!(matches!(
        into_welcome_state(shutdown).unwrap_err(),
        IpcError::UnexpectedHandshake {
            expected: "welcome",
            actual: "shutdown",
        }
    ));
}

#[test]
fn framing_handles_partial_reads_and_coalesced_sticky_packets() {
    // 1. Byte-by-byte partial delivery (header split across 1..4 bytes + payload split across 1-byte chunks)
    let target = IpcMessage::OpenMainWindow {
        page: Some(Page::Connections),
    };
    let wire = encode_frame(&target).unwrap();
    let mut decoder = FrameDecoder::new();
    for (idx, byte) in wire.iter().enumerate() {
        decoder.push(&[*byte]);
        if idx + 1 < wire.len() {
            assert_eq!(
                decoder.next_frame().unwrap(),
                None,
                "partial frame after {} / {} bytes must yield None",
                idx + 1,
                wire.len()
            );
            assert_eq!(decoder.buffered_len(), idx + 1);
        } else {
            assert_eq!(decoder.next_frame().unwrap(), Some(target.clone()));
            assert!(decoder.is_empty());
        }
    }

    // 2. Coalesced multi-frame packet + trailing half-frame split in the middle of its payload
    let batch = vec![
        IpcMessage::hello(ClientRole::UiWindow),
        IpcMessage::command(UiCommand::SetMode(OutboundMode::Direct)),
        IpcMessage::ActivateWindow {
            target: Some(WindowTarget::Popover),
        },
        IpcMessage::OpenMainWindow {
            page: Some(Page::Rules),
        },
        IpcMessage::Shutdown {
            reason: Some("restart".into()),
        },
    ];
    let trailing_msg = IpcMessage::command(UiCommand::AppendRule {
        request_id: 78,
        subscription_id: Some("sub-a".into()),
        rule: "DOMAIN,example.com,DIRECT".into(),
    });
    let trailing_wire = encode_frame(&trailing_msg).unwrap();
    let split_at = FRAME_HEADER_LEN + 7;

    let mut sticky = Vec::new();
    for msg in &batch {
        sticky.extend_from_slice(&encode_frame(msg).unwrap());
    }
    sticky.extend_from_slice(&trailing_wire[..split_at]);

    let mut decoder = FrameDecoder::new();
    decoder.push(&sticky);
    let decoded_batch = decoder.decode_all().unwrap();
    assert_eq!(decoded_batch, batch);
    assert_eq!(decoder.buffered_len(), split_at);
    assert_eq!(decoder.next_frame().unwrap(), None);

    decoder.push(&trailing_wire[split_at..]);
    assert_eq!(decoder.next_frame().unwrap(), Some(trailing_msg));
    assert!(decoder.is_empty());

    // 3. Synchronous Read/Write helpers: clean EOF at boundary vs mid-frame UnexpectedEof
    let mut stream = Vec::new();
    write_frame(&mut stream, &batch[0]).unwrap();
    write_frame(&mut stream, &batch[1]).unwrap();
    let mut cursor = Cursor::new(stream);
    assert_eq!(read_frame(&mut cursor).unwrap(), Some(batch[0].clone()));
    assert_eq!(read_frame(&mut cursor).unwrap(), Some(batch[1].clone()));
    assert_eq!(read_frame(&mut cursor).unwrap(), None);

    let truncated_header = &wire[..2];
    assert!(matches!(
        read_frame(&mut Cursor::new(truncated_header)).unwrap_err(),
        IpcError::UnexpectedEof
    ));
    let truncated_body = &wire[..wire.len() - 1];
    assert!(matches!(
        read_frame(&mut Cursor::new(truncated_body)).unwrap_err(),
        IpcError::UnexpectedEof
    ));
}

#[test]
fn framing_rejects_oversized_empty_truncated_trailing_and_malformed_frames() {
    let msg = IpcMessage::Shutdown {
        reason: Some("oversized-check".into()),
    };
    let wire = encode_frame(&msg).unwrap();
    let payload_len = wire.len() - FRAME_HEADER_LEN;

    assert!(matches!(
        encode_frame_with_limit(&msg, payload_len - 1).unwrap_err(),
        IpcError::FrameTooLarge { len, max } if len == payload_len && max == payload_len - 1
    ));

    // Stream decoder fail-fast on 4-byte oversized header BEFORE receiving any payload bytes
    let limit = 64usize;
    let oversized_len = (limit + 1) as u32;
    let mut decoder = FrameDecoder::with_max_frame_bytes(limit);
    decoder.push(&oversized_len.to_be_bytes());
    assert!(matches!(
        decoder.next_frame().unwrap_err(),
        IpcError::FrameTooLarge { len, max } if len == limit + 1 && max == limit
    ));
    decoder.clear();
    assert!(decoder.is_empty());

    let mut default_decoder = FrameDecoder::new();
    let huge = (DEFAULT_MAX_FRAME_BYTES as u32) + 1;
    default_decoder.push(&huge.to_be_bytes());
    assert!(matches!(
        default_decoder.next_frame().unwrap_err(),
        IpcError::FrameTooLarge { len, max }
            if len == DEFAULT_MAX_FRAME_BYTES + 1 && max == DEFAULT_MAX_FRAME_BYTES
    ));

    assert!(matches!(
        read_frame_with_limit(&mut Cursor::new(oversized_len.to_be_bytes()), limit).unwrap_err(),
        IpcError::FrameTooLarge { len, max } if len == limit + 1 && max == limit
    ));

    let zero_header = 0u32.to_be_bytes();
    assert!(matches!(
        decode_frame(&zero_header).unwrap_err(),
        IpcError::EmptyFrame
    ));
    let mut zero_dec = FrameDecoder::new();
    zero_dec.push(&zero_header);
    assert!(matches!(
        zero_dec.next_frame().unwrap_err(),
        IpcError::EmptyFrame
    ));

    assert!(matches!(
        decode_frame(&wire[..2]).unwrap_err(),
        IpcError::TruncatedFrame {
            expected: FRAME_HEADER_LEN,
            actual: 2
        }
    ));
    assert!(matches!(
        decode_frame(&wire[..wire.len() - 1]).unwrap_err(),
        IpcError::TruncatedFrame { expected, actual }
            if expected == wire.len() && actual == wire.len() - 1
    ));
    let mut with_extra = wire.clone();
    with_extra.extend_from_slice(&[1, 2, 3]);
    assert!(matches!(
        decode_frame(&with_extra).unwrap_err(),
        IpcError::TrailingBytes { extra: 3 }
    ));
    assert!(matches!(
        decode_frame_with_limit(&wire, payload_len - 1).unwrap_err(),
        IpcError::FrameTooLarge { len, max } if len == payload_len && max == payload_len - 1
    ));

    let bad_json = b"{not-valid-json";
    let mut bad_frame = (bad_json.len() as u32).to_be_bytes().to_vec();
    bad_frame.extend_from_slice(bad_json);
    assert!(matches!(
        decode_frame(&bad_frame).unwrap_err(),
        IpcError::Codec(_)
    ));
    let mut bad_dec = FrameDecoder::new();
    bad_dec.push(&bad_frame);
    assert!(matches!(
        bad_dec.next_frame().unwrap_err(),
        IpcError::Codec(_)
    ));
    // Malformed frame is drained so the decoder doesn't loop forever on the same bytes.
    assert!(bad_dec.is_empty());
}

#[test]
fn ui_socket_path_uses_default_when_within_limit_and_falls_back_with_hash_when_over_macos_sun_path()
{
    assert_eq!(MACOS_SUN_PATH_LIMIT, 104);
    assert_eq!(MAX_UNIX_SOCKET_PATH_BYTES, 103);

    // 1. Typical short data dir -> `<data_dir>/ui.sock`
    let short_dir = Path::new("/tmp/meowoo-dev");
    let short_sock = resolve_ui_socket_path_with_fallback_dir(short_dir, Path::new("/tmp"));
    assert_eq!(short_sock, short_dir.join(UI_SOCKET_FILENAME));
    assert!(encoded_path_len(&short_sock) <= MAX_UNIX_SOCKET_PATH_BYTES);

    // 2. Exact boundary: `<dir>/ui.sock` == 103 bytes must NOT fall back.
    // "/tmp/" (5) + pad + "/" (1) + "ui.sock" (7) == 103 => pad = 90.
    let exact_dir = PathBuf::from(format!("/tmp/{}", "a".repeat(90)));
    let exact_expected = exact_dir.join(UI_SOCKET_FILENAME);
    assert_eq!(
        encoded_path_len(&exact_expected),
        MAX_UNIX_SOCKET_PATH_BYTES
    );
    let exact_resolved = resolve_ui_socket_path_with_fallback_dir(&exact_dir, Path::new("/tmp"));
    assert_eq!(exact_resolved, exact_expected);

    // 3. One byte over limit: `<dir>/ui.sock` == 104 bytes MUST fall back and stay <= 103 bytes.
    let over_by_one_dir = PathBuf::from(format!("/tmp/{}", "a".repeat(91)));
    assert_eq!(
        encoded_path_len(&over_by_one_dir.join(UI_SOCKET_FILENAME)),
        MACOS_SUN_PATH_LIMIT
    );
    let over_resolved =
        resolve_ui_socket_path_with_fallback_dir(&over_by_one_dir, Path::new("/var/tmp"));
    assert_ne!(over_resolved, over_by_one_dir.join(UI_SOCKET_FILENAME));
    assert_eq!(over_resolved.parent(), Some(Path::new("/var/tmp")));
    assert!(encoded_path_len(&over_resolved) <= MAX_UNIX_SOCKET_PATH_BYTES);

    // 4. Very long MEOWOO_DATA_DIR (e.g. 240+ bytes) and multibyte UTF-8 directory
    let long_a = PathBuf::from(format!("/tmp/{}/sub/{}", "x".repeat(120), "y".repeat(100)));
    let long_a_slash = PathBuf::from(format!("{}/", long_a.display()));
    let long_b = PathBuf::from(format!("/tmp/{}/sub/{}", "x".repeat(120), "z".repeat(100)));

    let sock_a1 = resolve_ui_socket_path(&long_a);
    let sock_a2 = resolve_ui_socket_path(&long_a_slash);
    let sock_b = resolve_ui_socket_path(&long_b);
    assert_eq!(
        sock_a1, sock_a2,
        "trailing slash normalization must yield identical fallback socket path"
    );
    assert_ne!(
        sock_a1, sock_b,
        "distinct long data dirs must hash to distinct socket paths"
    );
    assert!(encoded_path_len(&sock_a1) <= MAX_UNIX_SOCKET_PATH_BYTES);
    assert!(encoded_path_len(&sock_b) <= MAX_UNIX_SOCKET_PATH_BYTES);

    // 35 Chinese chars = 105 UTF-8 bytes (> 103 bytes despite < 103 Unicode scalar values).
    let utf8_dir = PathBuf::from(format!("/tmp/{}", "测".repeat(35)));
    assert!(utf8_dir.to_string_lossy().chars().count() < MAX_UNIX_SOCKET_PATH_BYTES);
    assert!(encoded_path_len(&utf8_dir.join(UI_SOCKET_FILENAME)) > MAX_UNIX_SOCKET_PATH_BYTES);
    let utf8_sock = resolve_ui_socket_path_with_fallback_dir(&utf8_dir, Path::new("/tmp"));
    assert_eq!(utf8_sock.parent(), Some(Path::new("/tmp")));
    assert!(encoded_path_len(&utf8_sock) <= MAX_UNIX_SOCKET_PATH_BYTES);

    // 5. Fallback dir itself too long -> drops back to `/tmp/mw-<hash>.sock`.
    let huge_fallback = PathBuf::from(format!("/tmp/{}", "f".repeat(110)));
    let safe_tmp = resolve_ui_socket_path_with_fallback_dir(&long_a, &huge_fallback);
    assert_eq!(safe_tmp.parent(), Some(Path::new("/tmp")));
    assert!(encoded_path_len(&safe_tmp) <= MAX_UNIX_SOCKET_PATH_BYTES);

    // 6. Real Unix domain socket bind proof on Unix with an intentionally oversized temp data dir.
    #[cfg(unix)]
    {
        use std::os::unix::net::UnixListener;

        let tmp = tempfile::tempdir().expect("tempdir");
        let deep_data_dir = tmp
            .path()
            .join("a".repeat(60))
            .join("b".repeat(60))
            .join("c".repeat(40));
        std::fs::create_dir_all(&deep_data_dir).expect("create deep data dir");
        assert!(
            encoded_path_len(&deep_data_dir.join(UI_SOCKET_FILENAME)) > MAX_UNIX_SOCKET_PATH_BYTES
        );

        let sock = resolve_ui_socket_path(&deep_data_dir);
        assert!(encoded_path_len(&sock) <= MAX_UNIX_SOCKET_PATH_BYTES);
        let _ = std::fs::remove_file(&sock);
        let listener =
            UnixListener::bind(&sock).expect("fallback socket path must be bindable on macOS/Unix");
        drop(listener);
        let _ = std::fs::remove_file(&sock);
    }

    let mut s = AppState::default();
    s.down_history = VecDeque::from([1, 2, 3]);
    assert_eq!(
        roundtrip_message(&IpcMessage::welcome(s.clone())),
        IpcMessage::welcome(s)
    );
}
