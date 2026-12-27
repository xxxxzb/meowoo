//! Pure domain types, state machines, lenient API schemas, and formatters for Meowoo.
//!
//! This crate has zero network, filesystem, async runtime, or UI dependencies.

pub mod api;
pub mod app_state;
pub mod app_update_machine;
pub mod core_machine;
pub mod diagnosis;
pub mod format;
pub mod proxy_chain;
pub mod rule_overlay;
pub mod settings;
pub mod stats;
pub mod subscription_usage;
pub mod system_hosts;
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
    UpdateRestore,
};
pub use app_update_machine::{
    AppUpdateEffect, AppUpdateEvent, AppUpdateFailureStage, AppUpdateMachine, AppUpdateOffer,
    AppUpdateStatus, AppVersion, ManualUpdateReason, UpdateCapability,
};
pub use core_machine::{
    CoreEffect, CoreEvent, CoreMachine, CoreSession, CoreStatus, PreUpgradeCore, UpgradeStage,
};
pub use rule_overlay::{
    BOOTSTRAP_RULE_SCOPE, LiveRuleSlot, ResolvedRule, ResolvedRules, RuleMove, RuleOverlay,
    RulePlacement, RuleRef, apply_rule_overlay,
};
pub use settings::{
    AppSettings, DEFAULT_DNS_UPSTREAM, DEFAULT_SYSTEM_PROXY_BYPASS, DnsConfigStrategy,
    HelperServiceState, MAX_SYSTEM_PROXY_BYPASS_ENTRIES, MAX_SYSTEM_PROXY_BYPASS_ENTRY_LEN,
    PAC_AUTO_CONFIG_ENDPOINT, PROXY_URI_SCHEMES, SubscriptionKind, SubscriptionMeta,
    SubscriptionPreview, SubscriptionSourceInputKind, SubscriptionState, SystemProxyBypassError,
    SystemProxyConflictKind, SystemProxyState, SystemProxyTakeoverPrompt, TunStatus,
    classify_subscription_source, default_system_proxy_bypass,
    format_system_proxy_bypass_for_editor, parse_system_proxy_bypass_input,
    summarize_system_proxy_bypass, validate_subscription_input,
    validate_system_proxy_bypass_entries, validate_system_proxy_bypass_entry,
};
pub use stats::{
    MultiplierSource, ResolvedUsageView, STATS_RETENTION_DAYS, SplitBucket, SplitPeriodData,
    SplitRankItem, StatsRange, StatsRankDimension, StatsState, StatsTab, StatsUsageConfig,
    USAGE_ALERT_THRESHOLDS, UsageAlertLevel, UsageAnchorSource, UsageCalibration, UsageCurveSeries,
    UsageCycleTelemetry, UsageNodeBreakdownRow, UsageNodeBreakdownScope, UsagePreferences,
    UsageSourceState, build_split_period_from_accounting, evaluate_usage_alert,
    resolve_node_multiplier, resolve_usage_view,
};
pub use subscription_usage::{BillingCycle, BillingCycleRule, BillingOffset};
pub use system_hosts::{
    MAX_SYSTEM_HOSTS_IPS_PER_HOST, MAX_SYSTEM_HOSTS_PARSED_ENTRIES,
    MAX_SYSTEM_HOSTS_ROUTING_DOMAINS, SystemHostsSnapshot, hosts_pattern_matches_domain,
    is_system_default_host, merge_effective_system_proxy_bypass, parse_system_hosts,
};
pub use traffic_ledger::{
    ConnectionSampleOutcome, DailyTrafficBucket, DailyWeightedBytes, LedgerCalibrationSource,
    PendingStatisticsFallback, SECS_PER_DAY, SECS_PER_HOUR, SampledTrafficDelta,
    SubscriptionUsageCalibration, SubscriptionUsageConfig, SubscriptionUsageRecord,
    SubscriptionUsageSummary, TRAFFIC_LEDGER_SCHEMA_VERSION, TRAFFIC_RETENTION_DAYS,
    TRAFFIC_RETENTION_HOURS, TrafficAccountingSummary, TrafficLedger, TrafficRoute, TrafficSampler,
    TrafficSplitBytes, WeightedConnectionSampleOutcome, WeightedPendingStatisticsFallback,
    billing_cycle_key_utc, classify_connection_route, classify_proxy_name,
};
pub use traffic_stats::{
    CivilDate, MAX_PARSED_MULTIPLIER_MILLI, MULTIPLIER_SCALE, NodeMultiplier, TrafficCategory,
    classify_chains, days_in_month, is_leap_year, local_date_and_hour, local_date_from_hour,
    local_hour_from_unix, parse_node_multiplier,
};
pub use types::{
    CompatibilityStatus, ConnectionFilter, CoreVersion, DnsMode, LogLevel, OutboundMode, Page,
    Port, ProxySort, RegionCode, RegionFilter, ThemePreference, TrafficWindow, UpdateChannel,
    WindowMaterial,
};
