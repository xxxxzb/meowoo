//! Pure domain types, state machines, lenient API schemas, and formatters for Meowoo.
//!
//! This crate has zero network, filesystem, async runtime, or UI dependencies.

pub mod api;
pub mod app_state;
pub mod app_update_machine;
pub mod core_machine;
pub mod format;
pub mod rule_overlay;
pub mod settings;
pub mod stats;
pub mod subscription_usage;
pub mod traffic_ledger;
pub mod traffic_stats;
pub mod types;

pub use api::{
    ConnectionEntry, ConnectionMetadata, ConnectionsSnapshot, CoreCapabilities, CoreConfigSnapshot,
    DelayHistoryEntry, DnsCacheStats, DnsQueryAnswer, DnsResultEntry, LogEntry, MemorySample,
    ProcessMemorySnapshot, ProxiesSnapshot, ProxyNode, ProxyTrafficTotals, RuleEntry, RuleExtra,
    RuleProviderEntry, RuleProvidersSnapshot, RulesSnapshot, StatisticsSnapshot, TrafficSample,
    VersionInfo,
};
pub use app_state::{
    AppState, BackendEvent, CoreUpdateInfo, ExitInfo, HostTrafficSummary, QuickSwitchNode,
    RuleHitSummary, ToastLevel, ToastNotice, TodayHostItem, TodayRuleHitItem, UiCommand,
};
pub use app_update_machine::{
    AppUpdateEffect, AppUpdateEvent, AppUpdateFailureStage, AppUpdateMachine, AppUpdateOffer,
    AppUpdateStatus, AppVersion, ManualUpdateReason, UpdateCapability,
};
pub use core_machine::{CoreEffect, CoreEvent, CoreMachine, CoreStatus, UpgradeStage};
pub use rule_overlay::{
    BOOTSTRAP_RULE_SCOPE, ResolvedRule, ResolvedRules, RuleMove, RuleOverlay, RulePlacement,
    RuleRef, apply_rule_overlay,
};
pub use settings::{
    AppSettings, DEFAULT_DNS_UPSTREAM, DnsConfigStrategy, HelperServiceState,
    PAC_AUTO_CONFIG_ENDPOINT, SubscriptionKind, SubscriptionMeta, SystemProxyConflictKind,
    SystemProxyState, SystemProxyTakeoverPrompt, TunStatus,
};
pub use stats::{
    MultiplierSource, ResolvedUsageView, STATS_RETENTION_DAYS, SplitBucket, SplitPeriodData,
    SplitRankItem, StatsRange, StatsRankDimension, StatsState, StatsTab, StatsUsageConfig,
    USAGE_ALERT_THRESHOLDS, UsageAlertLevel, UsageCalibration, UsageCycleTelemetry,
    UsageNodeBreakdownRow, UsageSourceState, build_split_period_from_accounting,
    evaluate_usage_alert, resolve_node_multiplier, resolve_usage_view,
};
pub use subscription_usage::{
    BillingCycle, BillingCycleRule, CalibrationAnchor, CalibrationRecord, CalibrationSource,
    FORECAST_WINDOW_DAYS, LocalUsageEstimate, MAX_CALIBRATION_RECORDS, ResolvedSubscriptionUsage,
    SubscriptionHeaderUsage, SubscriptionUsageProfile, UsageForecast, UsageSource, forecast_usage,
    resolve_subscription_usage,
};
pub use traffic_ledger::{
    ConnectionSampleOutcome, DailyTrafficBucket, LedgerCalibrationSource,
    PendingStatisticsFallback, SECS_PER_DAY, SECS_PER_HOUR, SampledTrafficDelta,
    SubscriptionUsageCalibration, SubscriptionUsageConfig, SubscriptionUsageRecord,
    SubscriptionUsageSummary, TRAFFIC_LEDGER_SCHEMA_VERSION, TRAFFIC_RETENTION_DAYS,
    TRAFFIC_RETENTION_HOURS, TrafficAccountingSummary, TrafficLedger, TrafficRoute, TrafficSampler,
    TrafficSplitBytes, WeightedConnectionSampleOutcome, WeightedPendingStatisticsFallback,
    billing_cycle_key_utc, classify_connection_route, classify_proxy_name,
};
pub use traffic_stats::{
    CivilDate, DailyTrafficSummary, HourlyTrafficBucket, HourlyTrafficLedger,
    MAX_PARSED_MULTIPLIER_MILLI, MULTIPLIER_SCALE, NodeMultiplier, TrafficAttributionTracker,
    TrafficBreakdown, TrafficBytes, TrafficCategory, TrafficTickDelta, classify_chains,
    days_in_month, effective_node_multiplier, is_leap_year, local_date_and_hour,
    local_date_from_hour, local_hour_from_unix, parse_node_multiplier,
};
pub use types::{
    CompatibilityStatus, ConnectionFilter, CoreVersion, DnsMode, LogLevel, OutboundMode, Page,
    Port, ProxySort, RegionCode, RegionFilter, ThemePreference, TrafficWindow, UpdateChannel,
    WindowMaterial,
};
