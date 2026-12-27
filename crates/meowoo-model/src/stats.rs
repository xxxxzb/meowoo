//! Pure domain model for the Stats page: split-routing analytics (90-day local retention)
//! and subscription quota usage estimation, built directly on `traffic_stats`, `subscription_usage`,
//! and `traffic_ledger` (PR #35 + PR #36).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::api::ConnectionsSnapshot;
use crate::app_state::{ToastLevel, ToastNotice};
use crate::format::{country_badge, format_bytes, format_bytes_parts, format_relative_unix_opt};
use crate::settings::{AppSettings, SubscriptionKind, SubscriptionMeta};
use crate::subscription_usage::{BillingCycle, BillingCycleRule, BillingOffset};
use crate::traffic_ledger::{
    DailyTrafficBucket, DailyWeightedBytes, LedgerCalibrationSource, SubscriptionUsageConfig,
    SubscriptionUsageSummary, TrafficAccountingSummary,
};
use crate::traffic_stats::{
    CivilDate, NodeMultiplier, TrafficCategory, classify_chains, parse_node_multiplier,
};

/// Local split-routing history retention horizon in days.
pub const STATS_RETENTION_DAYS: u16 = 90;

/// Default quota warning / critical alert thresholds (percentage of cycle quota).
pub const USAGE_ALERT_THRESHOLDS: [u8; 3] = [80, 90, 100];

/// Top-level tab inside `Page::Stats`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StatsTab {
    #[default]
    Split,
    Usage,
}

impl StatsTab {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Split => "分流",
            Self::Usage => "订阅用量",
        }
    }
}

/// Time window for split-routing statistics (bounded to the 90-day local retention window).
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub enum StatsRange {
    Today,
    #[default]
    Days7,
    Days30,
    Days90,
}

impl StatsRange {
    pub const ALL: [Self; 4] = [Self::Today, Self::Days7, Self::Days30, Self::Days90];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Today => "今天",
            Self::Days7 => "7 天",
            Self::Days30 => "30 天",
            Self::Days90 => "90 天",
        }
    }

    #[must_use]
    pub const fn slug(self) -> &'static str {
        match self {
            Self::Today => "today",
            Self::Days7 => "7d",
            Self::Days30 => "30d",
            Self::Days90 => "90d",
        }
    }

    #[must_use]
    pub const fn day_span(self) -> u64 {
        match self {
            Self::Today => 1,
            Self::Days7 => 7,
            Self::Days30 => 30,
            Self::Days90 => 90,
        }
    }

    fn window(self, accounting: &TrafficAccountingSummary) -> std::ops::RangeInclusive<u64> {
        let end = if accounting.as_of_unix > 0 {
            accounting.local_day_epoch()
        } else {
            accounting.daily_history.last().map_or(0, |b| b.day_epoch)
        };
        end.saturating_sub(self.day_span() - 1)..=end
    }

    #[must_use]
    pub fn days_per_bar(self, accounting: &TrafficAccountingSummary) -> u64 {
        let window = self.window(accounting);
        if self.day_span() <= 8
            || accounting
                .daily_history
                .iter()
                .filter(|day| window.contains(&day.day_epoch))
                .nth(8)
                .is_none()
        {
            return 1;
        }
        self.day_span() / 6
    }
}

/// Ranking dimension inside the split-routing statistics tab.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StatsRankDimension {
    #[default]
    App,
    Domain,
    Rule,
    Node,
}

impl StatsRankDimension {
    pub const ALL: [Self; 4] = [Self::App, Self::Domain, Self::Rule, Self::Node];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::App => "应用",
            Self::Domain => "域名",
            Self::Rule => "规则",
            Self::Node => "节点",
        }
    }

    #[must_use]
    pub const fn slug(self) -> &'static str {
        match self {
            Self::App => "app",
            Self::Domain => "domain",
            Self::Rule => "rule",
            Self::Node => "node",
        }
    }
}

/// Single time bucket in the proxy vs. direct stacked bar chart.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SplitBucket {
    pub label: String,
    pub proxy_bytes: u64,
    pub direct_bytes: u64,
}

/// Single ranked entity (application, domain, rule, or node) in split-routing statistics.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SplitRankItem {
    pub name: String,
    pub subtitle: String,
    pub badge: String,
    pub bytes: u64,
    pub connections: u64,
    pub proxy_bytes: u64,
    pub direct_bytes: u64,
    pub blocked_count: u64,
}

/// Aggregated split-routing dataset for one [`StatsRange`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SplitPeriodData {
    pub total_bytes: u64,
    pub proxy_bytes: u64,
    pub direct_bytes: u64,
    pub unclassified_bytes: u64,
    /// Live snapshot size. Never a historical count.
    pub new_connections: u64,
    pub blocked_connections: u64,
    pub buckets: Vec<SplitBucket>,
    pub top_apps: Vec<SplitRankItem>,
    pub top_domains: Vec<SplitRankItem>,
    pub top_rules: Vec<SplitRankItem>,
    pub top_nodes: Vec<SplitRankItem>,
}

impl SplitPeriodData {
    /// Active connections do not establish that a historical window has data.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.total_bytes == 0
            && self.proxy_bytes == 0
            && self.direct_bytes == 0
            && self.unclassified_bytes == 0
            && self
                .buckets
                .iter()
                .all(|b| b.proxy_bytes == 0 && b.direct_bytes == 0)
    }

    /// Effective denominator for traffic share ratios so segments never exceed 100%.
    #[must_use]
    pub fn share_denominator(&self) -> u64 {
        let sum = self
            .proxy_bytes
            .saturating_add(self.direct_bytes)
            .saturating_add(self.unclassified_bytes);
        self.total_bytes.max(sum)
    }

    #[must_use]
    pub fn proxy_share_pct(&self) -> f64 {
        let denom = self.share_denominator();
        if denom == 0 {
            0.0
        } else {
            (self.proxy_bytes as f64 / denom as f64) * 100.0
        }
    }

    #[must_use]
    pub fn direct_share_pct(&self) -> f64 {
        let denom = self.share_denominator();
        if denom == 0 {
            0.0
        } else {
            (self.direct_bytes as f64 / denom as f64) * 100.0
        }
    }

    #[must_use]
    pub fn unclassified_share_pct(&self) -> f64 {
        let denom = self.share_denominator();
        if denom == 0 {
            0.0
        } else {
            (self.unclassified_bytes as f64 / denom as f64) * 100.0
        }
    }

    /// Percentage of the current snapshot with a reject route.
    #[must_use]
    pub fn blocked_ratio_pct(&self) -> f64 {
        if self.new_connections == 0 {
            0.0
        } else {
            (self.blocked_connections as f64 / self.new_connections as f64) * 100.0
        }
    }

    #[must_use]
    pub fn ranking(&self, dim: StatsRankDimension) -> &[SplitRankItem] {
        match dim {
            StatsRankDimension::App => &self.top_apps,
            StatsRankDimension::Domain => &self.top_domains,
            StatsRankDimension::Rule => &self.top_rules,
            StatsRankDimension::Node => &self.top_nodes,
        }
    }
}

/// Derives a live [`SplitPeriodData`] directly from the persisted 90-day [`TrafficAccountingSummary`]
/// and current [`ConnectionsSnapshot`], ensuring live runs reflect real backend traffic rather than
/// falling back to an empty state.
#[must_use]
pub fn build_split_period_from_accounting(
    range: StatsRange,
    accounting: &TrafficAccountingSummary,
    connections: &ConnectionsSnapshot,
) -> SplitPeriodData {
    let split = match range {
        StatsRange::Today => accounting.today,
        StatsRange::Days7 => accounting.last_7d,
        StatsRange::Days30 => accounting.last_30d,
        StatsRange::Days90 => accounting.last_90d,
    };

    let proxy_bytes = split.proxy_total();
    let direct_bytes = split.direct_total();
    let total_bytes = split.total_bytes();

    let buckets = build_buckets_from_daily_history(range, accounting, proxy_bytes, direct_bytes);

    let mut apps: BTreeMap<String, SplitRankItem> = BTreeMap::new();
    let mut domains: BTreeMap<String, SplitRankItem> = BTreeMap::new();
    let mut rules: BTreeMap<String, SplitRankItem> = BTreeMap::new();
    let mut nodes: BTreeMap<String, SplitRankItem> = BTreeMap::new();

    let mut new_connections = 0u64;
    let mut blocked_connections = 0u64;
    let window = range.window(accounting);
    let unclassified_bytes = accounting
        .unclassified_by_day
        .iter()
        .filter(|(day, _)| window.contains(day))
        .fold(0u64, |total, (_, bytes)| total.saturating_add(*bytes));

    for conn in &connections.connections {
        new_connections = new_connections.saturating_add(1);
        let bytes = conn.upload.saturating_add(conn.download);
        let (cat, leaf_node) = classify_chains(&conn.chains);
        let (p_b, d_b, blk) = match cat {
            TrafficCategory::Proxy => (bytes, 0, 0),
            TrafficCategory::Direct => (0, bytes, 0),
            TrafficCategory::Reject => {
                blocked_connections = blocked_connections.saturating_add(1);
                (0, 0, 1)
            }
            TrafficCategory::Unattributed => (0, 0, 0),
        };

        let app_name = conn.metadata.display_process().to_string();
        let app_badge = app_name
            .chars()
            .next()
            .map(|c| c.to_ascii_uppercase().to_string())
            .unwrap_or_else(|| "?".into());
        let app_sub = match cat {
            TrafficCategory::Direct => "直连".into(),
            TrafficCategory::Reject => "规则拦截".into(),
            TrafficCategory::Proxy => {
                leaf_node.map_or_else(|| "经代理".into(), |n| format!("经代理 · {n}"))
            }
            TrafficCategory::Unattributed => "未归类".into(),
        };
        accumulate_rank(
            &mut apps, app_name, app_sub, app_badge, bytes, p_b, d_b, blk,
        );

        let host = conn.metadata.display_host().to_string();
        let host_badge = match cat {
            TrafficCategory::Direct => "CN",
            TrafficCategory::Reject => "RJ",
            TrafficCategory::Proxy => "PX",
            TrafficCategory::Unattributed => "UN",
        };
        let rule_label = if conn.rule_payload.is_empty() {
            conn.rule.clone()
        } else {
            format!("{},{}", conn.rule, conn.rule_payload)
        };
        accumulate_rank(
            &mut domains,
            host,
            if rule_label.is_empty() {
                "实时连接".into()
            } else {
                format!("规则 · {rule_label}")
            },
            host_badge.into(),
            bytes,
            p_b,
            d_b,
            blk,
        );

        let rule_key = if rule_label.is_empty() {
            "MATCH".into()
        } else {
            rule_label
        };
        let rule_target = conn
            .chains
            .last()
            .cloned()
            .unwrap_or_else(|| "DIRECT".into());
        accumulate_rank(
            &mut rules,
            rule_key,
            rule_target,
            match cat {
                TrafficCategory::Direct => "CN",
                TrafficCategory::Reject => "RJ",
                _ => "RL",
            }
            .into(),
            bytes,
            p_b,
            d_b,
            blk,
        );

        let node_name = match cat {
            TrafficCategory::Direct => "DIRECT".to_string(),
            TrafficCategory::Reject => "REJECT".to_string(),
            TrafficCategory::Proxy => leaf_node.unwrap_or("代理出口").to_string(),
            TrafficCategory::Unattributed => "未归类".to_string(),
        };
        let node_badge = match cat {
            TrafficCategory::Direct => "CN".into(),
            TrafficCategory::Reject => "RJ".into(),
            TrafficCategory::Unattributed => "UN".into(),
            TrafficCategory::Proxy => country_badge(&node_name).into(),
        };
        let node_sub = match cat {
            TrafficCategory::Direct => "直连出口".into(),
            TrafficCategory::Reject => "规则拦截".into(),
            TrafficCategory::Unattributed => "未归类流量".into(),
            TrafficCategory::Proxy => "代理节点".into(),
        };
        accumulate_rank(
            &mut nodes, node_name, node_sub, node_badge, bytes, p_b, d_b, blk,
        );
    }

    let final_total = total_bytes.saturating_add(unclassified_bytes);

    SplitPeriodData {
        total_bytes: final_total,
        proxy_bytes,
        direct_bytes,
        unclassified_bytes,
        new_connections,
        blocked_connections,
        buckets,
        top_apps: finalize_ranks(apps),
        top_domains: finalize_ranks(domains),
        top_rules: finalize_ranks(rules),
        top_nodes: finalize_ranks(nodes),
    }
}

#[allow(clippy::too_many_arguments)]
fn accumulate_rank(
    map: &mut BTreeMap<String, SplitRankItem>,
    name: String,
    subtitle: String,
    badge: String,
    bytes: u64,
    proxy_bytes: u64,
    direct_bytes: u64,
    blocked_count: u64,
) {
    let entry = map.entry(name.clone()).or_insert_with(|| SplitRankItem {
        name,
        subtitle,
        badge,
        ..SplitRankItem::default()
    });
    entry.bytes = entry.bytes.saturating_add(bytes);
    entry.connections = entry.connections.saturating_add(1);
    entry.proxy_bytes = entry.proxy_bytes.saturating_add(proxy_bytes);
    entry.direct_bytes = entry.direct_bytes.saturating_add(direct_bytes);
    entry.blocked_count = entry.blocked_count.saturating_add(blocked_count);
}

fn finalize_ranks(map: BTreeMap<String, SplitRankItem>) -> Vec<SplitRankItem> {
    let mut rows: Vec<SplitRankItem> = map.into_values().collect();
    rows.sort_by(|a, b| {
        b.bytes
            .cmp(&a.bytes)
            .then_with(|| b.connections.cmp(&a.connections))
            .then_with(|| a.name.cmp(&b.name))
    });
    rows.truncate(6);
    rows
}

fn build_buckets_from_daily_history(
    range: StatsRange,
    accounting: &TrafficAccountingSummary,
    fallback_proxy: u64,
    fallback_direct: u64,
) -> Vec<SplitBucket> {
    let window = range.window(accounting);
    let mut filtered = accounting
        .daily_history
        .iter()
        .filter(|day| window.contains(&day.day_epoch))
        .peekable();
    if filtered.peek().is_none() {
        return (fallback_proxy > 0 || fallback_direct > 0)
            .then(|| SplitBucket {
                label: range.label().into(),
                proxy_bytes: fallback_proxy,
                direct_bytes: fallback_direct,
            })
            .into_iter()
            .collect();
    }

    let days = range.days_per_bar(accounting);
    if days == 1 {
        return filtered
            .map(|day| SplitBucket {
                label: short_mm_dd(&day.date),
                proxy_bytes: day.split.proxy_total(),
                direct_bytes: day.split.direct_total(),
            })
            .collect();
    }

    window
        .clone()
        .step_by(days as usize)
        .map(|start| {
            let mut bar = SplitBucket {
                label: format_civil_mm_dd(CivilDate::from_unix_days(start as i64)),
                ..Default::default()
            };
            while let Some(day) = filtered.next_if(|day| day.day_epoch.saturating_sub(start) < days)
            {
                bar.proxy_bytes = bar.proxy_bytes.saturating_add(day.split.proxy_total());
                bar.direct_bytes = bar.direct_bytes.saturating_add(day.split.direct_total());
            }
            bar
        })
        .collect()
}

fn short_mm_dd(yyyy_mm_dd: &str) -> String {
    yyyy_mm_dd
        .get(5..10)
        .map_or_else(|| yyyy_mm_dd.to_string(), |s| s.replace('-', "/"))
}

/// Provenance of a node's effective billing multiplier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MultiplierSource {
    /// Reserved per-node manual override entry in `StatsUsageConfig::node_multiplier_overrides`.
    ManualOverride,
    /// Automatically parsed from the node name via `traffic_stats::parse_node_multiplier`.
    AutoParsed,
    /// No explicit marker found in node name; defaulted to `1x`.
    Default,
    /// Automatic parsing master switch is off; forced to `1x`.
    Disabled,
}

impl MultiplierSource {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::ManualOverride => "覆写",
            Self::AutoParsed => "自动",
            Self::Default => "默认",
            Self::Disabled => "已关闭",
        }
    }
}

/// Resolves the effective multiplier for `node_name` under `cfg`.
///
/// Precedence:
/// 1. Reserved per-node manual override (`cfg.node_multiplier_overrides`), when present.
/// 2. Automatic name parsing via `traffic_stats::parse_node_multiplier` when `cfg.auto_parse_multiplier` is enabled.
/// 3. `1.0x` fallback.
#[must_use]
pub fn resolve_node_multiplier(
    node_name: &str,
    cfg: &StatsUsageConfig,
) -> (NodeMultiplier, MultiplierSource) {
    if let Some(&override_mult) = cfg.node_multiplier_overrides.get(node_name) {
        return (override_mult, MultiplierSource::ManualOverride);
    }
    if !cfg.auto_parse_multiplier {
        return (NodeMultiplier::ONE, MultiplierSource::Disabled);
    }
    match parse_node_multiplier(node_name) {
        Some(parsed) => (parsed, MultiplierSource::AutoParsed),
        None => (NodeMultiplier::ONE, MultiplierSource::Default),
    }
}

/// Manual calibration anchor pinning local usage estimation to a known value in a billing cycle.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UsageCalibration {
    pub cycle_key: String,
    pub calibrated_used_bytes: u64,
    pub baseline_weighted_bytes: u64,
    pub updated_label: String,
    /// Optional Unix timestamp when this UI calibration was recorded, used to arbitrate
    /// optimistic UI calibrations against backend ledger anchors.
    #[serde(default)]
    pub anchored_at_unix: u64,
}

fn default_reset_day() -> u8 {
    1
}

fn default_true() -> bool {
    true
}

fn default_alert_thresholds() -> Vec<u8> {
    USAGE_ALERT_THRESHOLDS.to_vec()
}

/// Persisted per-subscription local quota estimation, billing reset day, node multiplier,
/// calibration, and per-cycle threshold alert config.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StatsUsageConfig {
    /// Configured monthly/cycle quota in bytes (`None` means unconfigured).
    pub quota_bytes: Option<u64>,
    /// Billing reset day of month (`1..=31`).
    #[serde(default = "default_reset_day")]
    pub reset_day: u8,
    #[serde(rename = "reset_offset_minutes")]
    pub reset_offset: BillingOffset,
    /// Master switch enabling automatic node multiplier parsing from node names.
    #[serde(default = "default_true")]
    pub auto_parse_multiplier: bool,
    /// Reserved extension slot for future per-node manual multiplier overrides.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub node_multiplier_overrides: BTreeMap<String, NodeMultiplier>,
    /// Whether in-app Toast and card highlight alerts are enabled for quota thresholds.
    #[serde(default = "default_true")]
    pub alerts_enabled: bool,
    pub system_notifications_enabled: bool,
    /// Sorted unique alert thresholds in percent (default `[80, 90, 100]`).
    #[serde(default = "default_alert_thresholds")]
    pub alert_thresholds_pct: Vec<u8>,
    /// Optional one-click calibration anchor for the current billing cycle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calibration: Option<UsageCalibration>,
    /// Deduplication table mapping `cycle_key` -> thresholds already notified in that cycle.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub fired_alerts_by_cycle: BTreeMap<String, Vec<u8>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsagePreferences {
    pub quota_bytes: u64,
    pub reset_day: u8,
    pub reset_offset: BillingOffset,
    pub auto_parse_multiplier: bool,
    pub alerts_enabled: bool,
    pub system_notifications_enabled: bool,
    pub alert_thresholds_pct: Vec<u8>,
}

impl UsagePreferences {
    pub fn apply_to(&self, config: &mut StatsUsageConfig, as_of: u64) -> Result<(), &'static str> {
        if !(1..=100_000_u64 << 30).contains(&self.quota_bytes)
            || !(1..=31).contains(&self.reset_day)
        {
            return Err("套餐总额或重置日超出范围");
        }
        config.quota_bytes = Some(self.quota_bytes);
        config.reset_day = self.reset_day;
        config.reset_offset = self.reset_offset;
        config.auto_parse_multiplier = self.auto_parse_multiplier;
        config.alerts_enabled = self.alerts_enabled;
        config.system_notifications_enabled = self.system_notifications_enabled;
        config
            .alert_thresholds_pct
            .clone_from(&self.alert_thresholds_pct);
        config.normalize_thresholds();
        if as_of > 0
            && let Some(cal) = config
                .calibration
                .as_mut()
                .filter(|c| c.anchored_at_unix > 0)
        {
            cal.cycle_key = self
                .reset_offset
                .cycle_key(cal.anchored_at_unix.min(as_of), self.reset_day);
        }
        Ok(())
    }
}

impl Default for StatsUsageConfig {
    fn default() -> Self {
        Self {
            quota_bytes: None,
            reset_day: default_reset_day(),
            reset_offset: BillingOffset::default(),
            auto_parse_multiplier: true,
            node_multiplier_overrides: BTreeMap::new(),
            alerts_enabled: true,
            system_notifications_enabled: false,
            alert_thresholds_pct: default_alert_thresholds(),
            calibration: None,
            fired_alerts_by_cycle: BTreeMap::new(),
        }
    }
}

impl StatsUsageConfig {
    /// Returns true if the config contains only defaults and can be omitted from `settings.json`.
    #[must_use]
    pub fn is_default_empty(&self) -> bool {
        self.quota_bytes.is_none()
            && self.reset_day == default_reset_day()
            && self.reset_offset == BillingOffset::default()
            && self.auto_parse_multiplier
            && self.node_multiplier_overrides.is_empty()
            && self.alerts_enabled
            && !self.system_notifications_enabled
            && self.alert_thresholds_pct == USAGE_ALERT_THRESHOLDS
            && self.calibration.is_none()
            && self.fired_alerts_by_cycle.is_empty()
    }

    /// Normalizes thresholds (deduplicated, sorted ascending, clamped to `1..=100`).
    pub fn normalize_thresholds(&mut self) {
        self.alert_thresholds_pct
            .retain(|&t| (1..=100).contains(&t));
        self.alert_thresholds_pct.sort_unstable();
        self.alert_thresholds_pct.dedup();
    }

    /// Clamps `reset_day` to `1..=31`.
    pub fn clamp_reset_day(&mut self) {
        self.reset_day = self.reset_day.clamp(1, 31);
    }

    /// Converts quota and billing reset fields into the persistent [`SubscriptionUsageConfig`]
    /// used by the resident ledger.
    #[must_use]
    pub fn to_ledger_config(&self) -> SubscriptionUsageConfig {
        SubscriptionUsageConfig {
            enabled: self.quota_bytes.is_some(),
            quota_bytes: self.quota_bytes,
            reset_day: Some(self.reset_day.clamp(1, 31)),
            reset_offset: self.reset_offset,
        }
        .normalized()
    }
}

/// Three mutually exclusive source states for the Subscription Usage view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsageSourceState {
    /// Official provider `subscription-userinfo` headers (`used_bytes` + `total_bytes`).
    ProviderData,
    /// Local estimation configured with a user-provided cycle quota (`quota_bytes`).
    LocalEstimate,
    /// Neither provider quota data nor local estimation quota is configured.
    Unconfigured,
}

impl UsageSourceState {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::ProviderData => "机场数据",
            Self::LocalEstimate => "本地估算",
            Self::Unconfigured => "未设置",
        }
    }
}

/// Visual highlight severity for the subscription usage hero card.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UsageAlertLevel {
    #[default]
    None,
    Warning {
        threshold_pct: u8,
    },
    Critical {
        threshold_pct: u8,
    },
}

/// One node row inside the usage estimation breakdown table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsageNodeBreakdownRow {
    pub node_name: String,
    pub raw_bytes: u64,
    pub multiplier: NodeMultiplier,
    pub source: MultiplierSource,
    pub weighted_bytes: u64,
}

/// Local billing-cycle telemetry recorded for one subscription (used by demo fixtures or overrides).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageCycleTelemetry {
    pub cycle_key: String,
    pub cycle_days: u16,
    pub elapsed_days: u16,
    /// Daily cumulative raw proxy bytes from day 1 through `elapsed_days`.
    pub daily_cumulative_raw_bytes: Vec<u64>,
    /// Per-node raw proxy bytes accumulated in this billing cycle.
    pub node_raw_bytes: Vec<(String, u64)>,
}

/// Origin of the active baseline anchor in [`ResolvedUsageView`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UsageAnchorSource {
    /// No active baseline anchor in the current cycle; usage is purely local weighted proxy traffic.
    #[default]
    None,
    /// Anchored to an authoritative provider `subscription-userinfo` snapshot.
    ProviderSync,
    /// Anchored to a user-entered manual calibration in the current cycle.
    ManualCalibration,
}

/// Time/source scope of [`ResolvedUsageView::node_breakdown`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UsageNodeBreakdownScope {
    /// No per-node data source is available.
    #[default]
    None,
    /// Aggregated only from currently open `/connections` entries, not full cycle totals.
    ActiveConnections,
    /// Aggregated per-node proxy traffic across the current billing cycle.
    BillingCycle,
}

/// Resolved billing-cycle cumulative usage series for the projection chart.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UsageCurveSeries {
    /// Cumulative used bytes for each elapsed day (`0..elapsed_days`).
    /// `None` leaves pre-anchor days blank rather than fabricating unknown history.
    pub points: Vec<Option<u64>>,
    /// 0-based day index within the cycle where the active baseline anchor sits (`0..elapsed_days`).
    pub anchor_day_index: Option<usize>,
    /// Baseline bytes at `anchor_day_index` prior to same-day post-anchor usage.
    pub anchor_baseline_bytes: Option<u64>,
    /// Short `MM/DD` date labels aligned to the billing cycle; empty when clock-neutral.
    pub cycle_start_label: String,
    pub anchor_date_label: Option<String>,
    pub today_date_label: String,
    pub cycle_end_label: String,
}

impl UsageCurveSeries {
    /// Returns `true` when days strictly before the active anchor are intentionally left blank.
    #[must_use]
    pub fn has_pre_anchor_gap(&self) -> bool {
        self.anchor_day_index.is_some_and(|idx| {
            idx > 0
                && self
                    .points
                    .get(..idx)
                    .is_some_and(|prefix| prefix.iter().all(Option::is_none))
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsageOutlook {
    OverQuota,
    Exhausted,
    LastDay,
    ResetToday,
    InsufficientHistory,
    EnoughUntilReset,
    LessThanOneDay,
    JustShortOfReset,
    RunsOutIn(u16),
}

/// Fully resolved view model for the Subscription Usage tab.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedUsageView {
    pub source_state: UsageSourceState,
    pub subscription_id: String,
    pub subscription_name: String,
    pub expire_date: Option<String>,
    pub cycle_key: String,
    pub cycle_days: u16,
    pub elapsed_days: u16,
    pub days_remaining: u16,
    pub reset_day: u8,
    pub reset_offset: BillingOffset,
    pub used_bytes: u64,
    pub quota_bytes: Option<u64>,
    pub remaining_bytes: Option<u64>,
    pub usage_pct: Option<f64>,
    pub cycle_daily_avg_bytes: u64,
    pub has_usage_history: bool,
    pub projected_end_bytes: u64,
    pub projected_overage_bytes: u64,
    pub curve: UsageCurveSeries,
    pub raw_proxy_bytes: u64,
    pub weighted_proxy_bytes: u64,
    pub calibration_label: Option<String>,
    pub auto_parse_multiplier: bool,
    pub node_breakdown: Vec<UsageNodeBreakdownRow>,
    pub node_breakdown_scope: UsageNodeBreakdownScope,
    pub alert_level: UsageAlertLevel,
    /// Non-empty diagnostic summary when remote usage sync failed.
    pub sync_error: Option<String>,
    /// Whether this subscription supports remote HTTP usage sync (`SubscriptionKind::Remote`).
    pub can_remote_sync: bool,
    /// Active calibration baseline (provider snapshot or manual calibration) in the current cycle.
    pub anchor_baseline_bytes: Option<u64>,
    /// Origin of `anchor_baseline_bytes` (`ProviderSync`, `ManualCalibration`, or `None`).
    pub anchor_source: UsageAnchorSource,
    /// Unix timestamp (seconds) when the active baseline was calibrated or synced.
    pub anchor_updated_at_unix: Option<u64>,
    /// Human-readable relative/date label for `anchor_updated_at_unix` (e.g. `"刚刚"`, `"5 分钟前"`).
    pub anchor_updated_label: Option<String>,
    /// Multiplier-weighted local proxy bytes accumulated strictly after the active anchor.
    pub post_anchor_delta_bytes: u64,
}

impl ResolvedUsageView {
    pub fn take_usage_alert(&self, cfg: &mut StatsUsageConfig) -> Option<(u8, ToastNotice)> {
        self.take_usage_alert_at(cfg, 0)
    }

    pub fn take_usage_alert_at(
        &self,
        cfg: &mut StatsUsageConfig,
        as_of_unix: u64,
    ) -> Option<(u8, ToastNotice)> {
        take_usage_alert(
            "流量提醒",
            &self.cycle_key,
            self.used_bytes,
            self.quota_bytes,
            cfg,
            as_of_unix,
        )
    }

    #[must_use]
    pub fn budget_outlook(&self) -> Option<UsageOutlook> {
        let quota = self.quota_bytes.filter(|&q| q > 0)?;
        if self.used_bytes > quota {
            return Some(UsageOutlook::OverQuota);
        }
        if self.used_bytes == quota {
            return Some(UsageOutlook::Exhausted);
        }
        if self.elapsed_days == 0 || self.cycle_key.is_empty() {
            return None;
        }
        if self.days_remaining == 0 {
            return Some(UsageOutlook::LastDay);
        }
        if self.elapsed_days == 1 {
            return Some(UsageOutlook::ResetToday);
        }
        if !self.has_usage_history || self.used_bytes == 0 {
            return Some(UsageOutlook::InsufficientHistory);
        }
        let available = u128::from(quota - self.used_bytes) * u128::from(self.elapsed_days);
        let used = u128::from(self.used_bytes);
        if available >= used * u128::from(self.days_remaining) {
            return Some(UsageOutlook::EnoughUntilReset);
        }
        if available < used {
            return Some(UsageOutlook::LessThanOneDay);
        }
        let days = (available + used / 2) / used;
        if days == u128::from(self.days_remaining) {
            Some(UsageOutlook::JustShortOfReset)
        } else {
            Some(UsageOutlook::RunsOutIn(days as u16))
        }
    }

    #[must_use]
    pub fn daily_budget_label(&self) -> Option<String> {
        if self.elapsed_days == 0 || self.cycle_key.is_empty() {
            return None;
        }
        let remaining = self.remaining_bytes.filter(|&r| r > 0)?;
        let daily = remaining.checked_div(u64::from(self.days_remaining))?;
        if daily == 0 {
            return Some("不足 1 B".into());
        }
        let (value, unit) = format_bytes_parts(daily);
        let value = if value.contains('.') {
            value.trim_end_matches('0').trim_end_matches('.')
        } else {
            &value
        };
        Some(format!("{value} {unit}"))
    }

    #[must_use]
    pub fn budget_label(&self) -> Option<String> {
        let pace = match self.budget_outlook()? {
            UsageOutlook::OverQuota => return Some("已超额".into()),
            UsageOutlook::Exhausted => return Some("已用完".into()),
            UsageOutlook::LastDay => return Some("明日重置".into()),
            UsageOutlook::ResetToday => "今日重置".into(),
            UsageOutlook::InsufficientHistory => "样本不足".into(),
            UsageOutlook::EnoughUntilReset => "预计够用".into(),
            UsageOutlook::LessThanOneDay => "不足 1 天".into(),
            UsageOutlook::JustShortOfReset => "可能提前用完".into(),
            UsageOutlook::RunsOutIn(days) => format!("约 {days} 天用完"),
        };
        Some(format!("{pace} · {}/天", self.daily_budget_label()?))
    }

    /// Returns `true` when the active baseline in the current cycle came from manual calibration.
    #[must_use]
    pub fn is_manual_calibrated(&self) -> bool {
        self.anchor_source == UsageAnchorSource::ManualCalibration
            && self.anchor_baseline_bytes.is_some()
    }

    /// Returns `true` when remote usage sync failed and no manual calibration has taken over.
    #[must_use]
    pub fn is_sync_degraded(&self) -> bool {
        self.sync_error.is_some()
            && self.source_state == UsageSourceState::LocalEstimate
            && !self.is_manual_calibrated()
    }

    /// Canonical source badge label shared across Overview, Stats, Settings, and Menubar.
    #[must_use]
    pub fn source_badge_label(&self) -> &'static str {
        if self.source_state == UsageSourceState::Unconfigured {
            UsageSourceState::Unconfigured.label()
        } else if self.is_manual_calibrated() {
            "手动校准"
        } else if self.is_sync_degraded() {
            "同步失败 · 本地估算"
        } else {
            self.source_state.label()
        }
    }
}

/// Aggregates per-leaf-node raw proxy byte totals from an active [`ConnectionsSnapshot`].
#[must_use]
pub fn aggregate_connection_node_bytes(connections: &ConnectionsSnapshot) -> Vec<(String, u64)> {
    let mut by_node: BTreeMap<String, u64> = BTreeMap::new();
    for c in &connections.connections {
        let (cat, leaf) = classify_chains(&c.chains);
        if cat == TrafficCategory::Proxy
            && let Some(node) = leaf
        {
            let bytes = c.upload.saturating_add(c.download);
            let entry = by_node.entry(node.to_string()).or_insert(0);
            *entry = entry.saturating_add(bytes);
        }
    }
    by_node.into_iter().collect()
}

/// Resolves the subscription usage view model from subscription metadata, config, optional demo
/// telemetry, and live backend [`TrafficAccountingSummary`] / [`ConnectionsSnapshot`].
#[must_use]
pub fn resolve_usage_view(
    sub: Option<&SubscriptionMeta>,
    cfg: &StatsUsageConfig,
    telemetry: Option<&UsageCycleTelemetry>,
    accounting: Option<&TrafficAccountingSummary>,
    connections: Option<&ConnectionsSnapshot>,
) -> ResolvedUsageView {
    let conn_nodes = connections.map(aggregate_connection_node_bytes);
    resolve_usage_view_with_node_bytes(sub, cfg, telemetry, accounting, conn_nodes.as_deref())
}

struct ResolvedCycleWindow {
    cycle_key: String,
    cycle_days: u16,
    elapsed_days: u16,
    days_remaining: u16,
    daily_curve: Vec<u64>,
    cycle_proxy_bytes: u64,
    cycle: Option<BillingCycle>,
    today_date: Option<CivilDate>,
}

impl ResolvedCycleWindow {
    const DEFAULT_CYCLE_DAYS: u16 = 30;

    fn clock_neutral() -> Self {
        Self {
            cycle_key: String::new(),
            cycle_days: Self::DEFAULT_CYCLE_DAYS,
            elapsed_days: 0,
            days_remaining: Self::DEFAULT_CYCLE_DAYS,
            daily_curve: Vec::new(),
            cycle_proxy_bytes: 0,
            cycle: None,
            today_date: None,
        }
    }
}

/// Resolves the subscription usage view model using pre-aggregated per-node raw proxy bytes
/// (allowing lightweight surfaces such as the menu bar popover snapshot to preserve exact
/// multiplier-weighted parity without cloning full connection tables).
#[must_use]
pub fn resolve_usage_view_with_node_bytes(
    sub: Option<&SubscriptionMeta>,
    cfg: &StatsUsageConfig,
    telemetry: Option<&UsageCycleTelemetry>,
    accounting: Option<&TrafficAccountingSummary>,
    fallback_node_raw_bytes: Option<&[(String, u64)]>,
) -> ResolvedUsageView {
    resolve_usage_view_with_totals(
        sub,
        cfg,
        telemetry,
        accounting,
        fallback_node_raw_bytes,
        None,
    )
}

pub(crate) fn resolve_usage_view_with_totals(
    sub: Option<&SubscriptionMeta>,
    cfg: &StatsUsageConfig,
    telemetry: Option<&UsageCycleTelemetry>,
    accounting: Option<&TrafficAccountingSummary>,
    fallback_node_raw_bytes: Option<&[(String, u64)]>,
    released_totals: Option<(u64, u64)>,
) -> ResolvedUsageView {
    let sub_id = sub.map(|s| s.id.clone()).unwrap_or_default();
    let scope_key = AppSettings::rule_scope_key(sub.map(|s| s.id.as_str()));
    let sub_name = sub.map_or_else(|| "默认配置".into(), |s| s.name.clone());
    let expire_date = sub.and_then(|s| s.expire_date.clone());

    let ledger_sub = accounting.and_then(|acc| {
        acc.subscription_usages.get(scope_key).or_else(|| {
            sub_id
                .is_empty()
                .then_some(acc.active_subscription_usage.as_ref())
                .flatten()
        })
    });
    let (reset_day, reset_offset) = ledger_sub.filter(|_| cfg.is_default_empty()).map_or(
        (cfg.reset_day.clamp(1, 31), cfg.reset_offset),
        |ls| {
            (
                ls.config.reset_day.unwrap_or(1).clamp(1, 31),
                ls.config.reset_offset,
            )
        },
    );
    let pending_clock = ledger_sub.is_some_and(|ls| {
        ls.config.reset_offset != reset_offset
            || ls.config.reset_day.is_some_and(|day| day != reset_day)
    });
    let accounting = accounting.filter(|_| !pending_clock);
    let ledger_sub = ledger_sub.filter(|_| !pending_clock);

    let cycle_window = if let Some(acc) = accounting.filter(|a| a.as_of_unix > 0) {
        let today = reset_offset.date(acc.as_of_unix);
        let cycle = BillingCycleRule::Monthly { reset_day }.cycle_for_date(today);
        let cycle_days = cycle.total_days().clamp(1, 366) as u16;
        let elapsed_days =
            (cycle.elapsed_days(today).saturating_add(1)).clamp(1, cycle_days as u32) as u16;
        let days_remaining = cycle_days.saturating_sub(elapsed_days);
        let cycle_key = format!(
            "{:04}-{:02}-{:02}",
            cycle.start.year, cycle.start.month, cycle.start.day
        );
        let history = if acc.subscription_daily_history.is_empty() {
            acc.daily_history.as_slice()
        } else {
            acc.subscription_daily_history
                .get(scope_key)
                .map_or(&[][..], Vec::as_slice)
        };
        let (daily_curve, cycle_proxy_bytes) =
            build_cycle_daily_curve(history, cycle, elapsed_days as usize);
        ResolvedCycleWindow {
            cycle_key,
            cycle_days,
            elapsed_days,
            days_remaining,
            daily_curve,
            cycle_proxy_bytes,
            cycle: Some(cycle),
            today_date: Some(today),
        }
    } else if let Some(tel) = telemetry {
        let cycle_days = tel.cycle_days.max(1);
        let elapsed_days = tel.elapsed_days.clamp(1, cycle_days);
        ResolvedCycleWindow {
            cycle_key: tel.cycle_key.clone(),
            cycle_days,
            elapsed_days,
            days_remaining: cycle_days.saturating_sub(elapsed_days),
            daily_curve: tel.daily_cumulative_raw_bytes.clone(),
            cycle_proxy_bytes: 0,
            cycle: None,
            today_date: None,
        }
    } else {
        ResolvedCycleWindow::clock_neutral()
    };
    let cycle_key = cycle_window.cycle_key.clone();
    let cycle_days = cycle_window.cycle_days;
    let elapsed_days = cycle_window.elapsed_days;
    let days_remaining = cycle_window.days_remaining;
    let live_cycle_proxy = cycle_window.cycle_proxy_bytes;
    let as_of_unix = accounting.map_or(0, |a| a.as_of_unix);

    let (raw_nodes, node_breakdown_scope): (Vec<(String, u64)>, UsageNodeBreakdownScope) =
        if let Some(tel) = telemetry
            && !tel.node_raw_bytes.is_empty()
        {
            (
                tel.node_raw_bytes.clone(),
                UsageNodeBreakdownScope::BillingCycle,
            )
        } else if let Some(nodes) = fallback_node_raw_bytes {
            (nodes.to_vec(), UsageNodeBreakdownScope::ActiveConnections)
        } else if accounting.is_some() {
            (Vec::new(), UsageNodeBreakdownScope::ActiveConnections)
        } else {
            (Vec::new(), UsageNodeBreakdownScope::None)
        };

    let mut node_breakdown: Vec<UsageNodeBreakdownRow> = raw_nodes
        .iter()
        .map(|(node_name, raw_bytes)| {
            let (multiplier, source) = resolve_node_multiplier(node_name, cfg);
            let weighted_bytes = multiplier.apply_bytes(*raw_bytes);
            UsageNodeBreakdownRow {
                node_name: node_name.clone(),
                raw_bytes: *raw_bytes,
                multiplier,
                source,
                weighted_bytes,
            }
        })
        .collect();
    node_breakdown.sort_by_key(|row| std::cmp::Reverse(row.weighted_bytes));

    let (node_raw_sum, node_weighted_sum) = if node_breakdown.is_empty() {
        released_totals.unwrap_or_default()
    } else {
        node_breakdown
            .iter()
            .fold((0u64, 0u64), |(raw, weighted), row| {
                (
                    raw.saturating_add(row.raw_bytes),
                    weighted.saturating_add(row.weighted_bytes),
                )
            })
    };

    let ledger_cycle_weighted: Option<u64> = ledger_sub.map(|s| s.cycle_weighted_proxy_bytes);
    let ledger_in_cycle = ledger_sub.is_some_and(|ls| {
        ls.calibration.calibrated_at_unix > 0
            && (ls.calibration_in_current_cycle
                || (ls.current_cycle_key.is_none()
                    && ls
                        .calibration
                        .cycle_key
                        .as_deref()
                        .is_none_or(|ck| ck == cycle_key)))
    });
    let scoped = accounting
        .is_some_and(|summary| summary.subscription_daily_history.contains_key(scope_key));
    let raw_proxy_bytes = if scoped {
        live_cycle_proxy
    } else {
        node_raw_sum.max(live_cycle_proxy)
    };
    let weighted_proxy_bytes = if scoped {
        ledger_cycle_weighted.unwrap_or(0)
    } else if let Some(ledger_weighted) = ledger_cycle_weighted {
        ledger_weighted.max(node_weighted_sum)
    } else if node_raw_sum > 0 && node_raw_sum >= live_cycle_proxy {
        node_weighted_sum
    } else if node_raw_sum > 0 && raw_proxy_bytes > node_raw_sum {
        let extra = raw_proxy_bytes.saturating_sub(node_raw_sum);
        node_weighted_sum.saturating_add(extra)
    } else {
        raw_proxy_bytes
    };

    let sync_error = sub
        .and_then(|s| s.usage_sync_error.clone())
        .filter(|e| !e.trim().is_empty());
    let can_remote_sync = sub.is_some_and(|s| s.kind == SubscriptionKind::Remote);
    let provider_snapshot_stale_cycle =
        sub.and_then(|s| s.userinfo_synced_at_unix)
            .is_some_and(|ts| {
                accounting.is_some_and(|acc| acc.as_of_unix > 0)
                    && reset_offset.cycle_key(ts, reset_day) != cycle_key
            });

    let active_cfg_cal = cfg.calibration.as_ref().filter(|cal| {
        if as_of_unix > 0 && cal.anchored_at_unix > 0 {
            reset_offset.cycle_key(cal.anchored_at_unix.min(as_of_unix), reset_day) == cycle_key
        } else {
            cal.cycle_key == cycle_key
        }
    });
    let active_ledger_cal = ledger_sub.filter(|_| ledger_in_cycle);

    let use_cfg_cal = match (active_cfg_cal, active_ledger_cal) {
        (Some(cal), Some(ls)) => cal.anchored_at_unix > ls.calibration.calibrated_at_unix,
        (Some(_), None) => true,
        (None, _) => false,
    };

    let (
        anchored_used_bytes,
        anchor_baseline_bytes,
        post_anchor_delta_bytes,
        anchor_source_candidate,
        anchor_ts,
        anchor_time_label_candidate,
    ) = if use_cfg_cal && let Some(cal) = active_cfg_cal {
        let post_cal_delta = weighted_proxy_bytes.saturating_sub(cal.baseline_weighted_bytes);
        let used = cal.calibrated_used_bytes.saturating_add(post_cal_delta);
        let time_lbl = if as_of_unix > 0 && cal.anchored_at_unix > 0 {
            format_relative_unix_opt(cal.anchored_at_unix, as_of_unix)
        } else if !cal.updated_label.trim().is_empty() {
            Some(cal.updated_label.clone())
        } else {
            None
        };
        (
            used,
            Some(cal.calibrated_used_bytes),
            post_cal_delta,
            UsageAnchorSource::ManualCalibration,
            cal.anchored_at_unix,
            time_lbl,
        )
    } else if let Some(ls) = active_ledger_cal {
        let baseline = ls.calibration.baseline_used_bytes;
        let delta = ls.calibration.delta_since_calibration_bytes;
        let used = baseline.saturating_add(delta);
        let src = match ls.calibration.source {
            LedgerCalibrationSource::Manual => UsageAnchorSource::ManualCalibration,
            LedgerCalibrationSource::ProviderHeader => UsageAnchorSource::ProviderSync,
            LedgerCalibrationSource::None => UsageAnchorSource::None,
        };
        let ts = ls.calibration.calibrated_at_unix;
        let time_lbl = if as_of_unix > 0 && ts > 0 {
            format_relative_unix_opt(ts, as_of_unix)
        } else {
            None
        };
        (used, Some(baseline), delta, src, ts, time_lbl)
    } else {
        (
            weighted_proxy_bytes,
            None,
            0,
            UsageAnchorSource::None,
            0,
            None,
        )
    };

    let provider_used = sub.and_then(|s| s.used_bytes);
    let provider_quota = sub.and_then(|s| s.total_bytes).filter(|&total| total > 0);
    let provider_synced_at = sub.and_then(|s| s.userinfo_synced_at_unix).unwrap_or(0);
    let provider_time_label = if as_of_unix > 0 && provider_synced_at > 0 {
        format_relative_unix_opt(provider_synced_at, as_of_unix)
    } else {
        None
    };
    let provider_valid = provider_used.is_some()
        && provider_quota.is_some()
        && sync_error.is_none()
        && !provider_snapshot_stale_cycle;

    let effective_local_quota = cfg
        .quota_bytes
        .or_else(|| ledger_sub.and_then(|ls| ls.config.quota_bytes))
        .filter(|&q| q > 0)
        .or(provider_quota);

    let (
        source_state,
        used_bytes,
        quota_bytes,
        final_baseline,
        final_post_delta,
        final_anchor_source,
        final_anchor_ts,
        final_anchor_time_label,
        using_ledger_anchor,
    ) = if provider_valid && let (Some(p_used), Some(p_total)) = (provider_used, provider_quota) {
        let anchor_is_fresh = provider_synced_at == 0 || anchor_ts >= provider_synced_at;
        if anchor_is_fresh && let Some(anchor_base) = anchor_baseline_bytes {
            let src = if anchor_source_candidate == UsageAnchorSource::None {
                UsageAnchorSource::ProviderSync
            } else {
                anchor_source_candidate
            };
            (
                UsageSourceState::ProviderData,
                anchored_used_bytes,
                Some(p_total),
                Some(anchor_base),
                post_anchor_delta_bytes,
                src,
                anchor_ts,
                anchor_time_label_candidate.or(provider_time_label),
                !use_cfg_cal && active_ledger_cal.is_some(),
            )
        } else {
            (
                UsageSourceState::ProviderData,
                p_used,
                Some(p_total),
                Some(p_used),
                0,
                UsageAnchorSource::ProviderSync,
                provider_synced_at,
                provider_time_label,
                false,
            )
        }
    } else if let Some(quota) = effective_local_quota {
        if let Some(anchor_base) = anchor_baseline_bytes {
            let src = if anchor_source_candidate == UsageAnchorSource::None {
                UsageAnchorSource::ManualCalibration
            } else {
                anchor_source_candidate
            };
            (
                UsageSourceState::LocalEstimate,
                anchored_used_bytes,
                Some(quota),
                Some(anchor_base),
                post_anchor_delta_bytes,
                src,
                anchor_ts,
                anchor_time_label_candidate,
                !use_cfg_cal && active_ledger_cal.is_some(),
            )
        } else if sync_error.is_some()
            && !provider_snapshot_stale_cycle
            && let Some(last_known) = provider_used
        {
            (
                UsageSourceState::LocalEstimate,
                last_known,
                Some(quota),
                Some(last_known),
                0,
                UsageAnchorSource::ProviderSync,
                provider_synced_at,
                provider_time_label,
                false,
            )
        } else {
            (
                UsageSourceState::LocalEstimate,
                weighted_proxy_bytes,
                Some(quota),
                None,
                0,
                UsageAnchorSource::None,
                0,
                None,
                false,
            )
        }
    } else {
        (
            UsageSourceState::Unconfigured,
            anchored_used_bytes,
            None,
            anchor_baseline_bytes,
            post_anchor_delta_bytes,
            anchor_source_candidate,
            anchor_ts,
            anchor_time_label_candidate,
            !use_cfg_cal && active_ledger_cal.is_some(),
        )
    };

    let calibration_label = format_calibration_label(
        source_state,
        final_anchor_source,
        final_baseline,
        final_post_delta,
        final_anchor_time_label.as_deref(),
        sync_error.is_some(),
        provider_snapshot_stale_cycle,
    );

    let remaining_bytes = quota_bytes.map(|q| q.saturating_sub(used_bytes));
    let usage_pct = quota_bytes.and_then(|q| {
        if q > 0 {
            Some((used_bytes as f64 / q as f64) * 100.0)
        } else {
            None
        }
    });

    let anchor_updated_at_unix = (final_anchor_ts > 0).then_some(final_anchor_ts);
    let has_full_cycle_telemetry_history = final_anchor_source == UsageAnchorSource::ProviderSync
        && anchor_updated_at_unix.is_none()
        && telemetry.is_some()
        && !cycle_window.daily_curve.is_empty();
    let curve_mode = match (final_anchor_source, final_baseline) {
        (
            UsageAnchorSource::ManualCalibration | UsageAnchorSource::ProviderSync,
            Some(baseline_bytes),
        ) if !has_full_cycle_telemetry_history => CurveBuildMode::Anchored {
            baseline_bytes,
            anchored_at_unix: anchor_updated_at_unix,
            using_ledger_anchor,
        },
        _ => CurveBuildMode::FullCycleHistory,
    };
    let curve = build_usage_cumulative_curve(
        &cycle_window,
        ledger_sub,
        curve_mode,
        used_bytes,
        reset_offset,
    );
    // Zero-filled days and a single provider snapshot are not independent samples.
    let mut nonzero_days = cycle_window
        .daily_curve
        .iter()
        .take(usize::from(elapsed_days))
        .filter(|&&total| total > 0);
    let has_usage_history = nonzero_days
        .next()
        .is_some_and(|first| nonzero_days.any(|total| total > first));

    let cycle_daily_avg_bytes = if used_bytes == 0 || elapsed_days == 0 {
        0
    } else {
        (used_bytes as f64 / f64::from(elapsed_days)).round() as u64
    };
    let projected_end_bytes = if used_bytes == 0 {
        0
    } else if elapsed_days == 0 || elapsed_days >= cycle_days {
        used_bytes
    } else {
        let daily_avg = used_bytes as f64 / f64::from(elapsed_days);
        (daily_avg * f64::from(cycle_days))
            .round()
            .max(used_bytes as f64) as u64
    };
    let projected_overage_bytes = quota_bytes
        .map(|q| projected_end_bytes.saturating_sub(q))
        .unwrap_or(0);

    let alert_level = compute_alert_level(used_bytes, quota_bytes, cfg);

    ResolvedUsageView {
        source_state,
        subscription_id: sub_id,
        subscription_name: sub_name,
        expire_date,
        cycle_key,
        cycle_days,
        elapsed_days,
        days_remaining,
        reset_day,
        reset_offset,
        used_bytes,
        quota_bytes,
        remaining_bytes,
        usage_pct,
        cycle_daily_avg_bytes,
        has_usage_history,
        projected_end_bytes,
        projected_overage_bytes,
        curve,
        raw_proxy_bytes,
        weighted_proxy_bytes,
        calibration_label,
        auto_parse_multiplier: cfg.auto_parse_multiplier,
        node_breakdown,
        node_breakdown_scope,
        alert_level,
        sync_error,
        can_remote_sync,
        anchor_baseline_bytes: final_baseline,
        anchor_source: final_anchor_source,
        anchor_updated_at_unix,
        anchor_updated_label: final_anchor_time_label,
        post_anchor_delta_bytes: final_post_delta,
    }
}

fn format_calibration_label(
    source_state: UsageSourceState,
    anchor_source: UsageAnchorSource,
    baseline: Option<u64>,
    post_delta: u64,
    time_label: Option<&str>,
    has_sync_error: bool,
    provider_snapshot_stale_cycle: bool,
) -> Option<String> {
    let time_paren = time_label.map(|t| format!("（{t}）")).unwrap_or_default();
    match (anchor_source, baseline) {
        (UsageAnchorSource::ManualCalibration, Some(base)) => {
            if post_delta > 0 {
                Some(format!(
                    "手动校准已生效{time_paren} · 基准 {} + 校准后新增 {}",
                    format_bytes(base),
                    format_bytes(post_delta)
                ))
            } else {
                Some(format!(
                    "手动校准已生效{time_paren} · 基准 {}，校准后新增 0 B",
                    format_bytes(base)
                ))
            }
        }
        (UsageAnchorSource::ProviderSync, Some(base)) => {
            if source_state == UsageSourceState::ProviderData {
                let sync_paren = time_label
                    .map(|t| format!("（{t}同步）"))
                    .unwrap_or_default();
                if post_delta > 0 {
                    Some(format!(
                        "机场基准{sync_paren} {} + 同步后新增 {}",
                        format_bytes(base),
                        format_bytes(post_delta)
                    ))
                } else {
                    Some(format!(
                        "已同步机场基准{sync_paren} {}，新代理流量将实时叠加",
                        format_bytes(base)
                    ))
                }
            } else if post_delta > 0 {
                Some(format!(
                    "沿用上次机场基准{time_paren} {} + 本地新增 {}",
                    format_bytes(base),
                    format_bytes(post_delta)
                ))
            } else {
                Some(format!(
                    "沿用上次机场基准{time_paren} {}，等待新代理流量累计",
                    format_bytes(base)
                ))
            }
        }
        _ => {
            if has_sync_error {
                Some("远端同步失败 · 按本周期本地代理流量估算".into())
            } else if provider_snapshot_stale_cycle {
                Some("已进入新计费周期，按本周期本地代理流量估算".into())
            } else {
                None
            }
        }
    }
}

fn format_civil_mm_dd(date: CivilDate) -> String {
    format!("{:02}/{:02}", date.month, date.day)
}

fn build_cycle_daily_curve(
    daily_history: &[DailyTrafficBucket],
    cycle: BillingCycle,
    elapsed_days: usize,
) -> (Vec<u64>, u64) {
    let start_day = cycle.start.to_unix_days();
    let end_day = cycle.end.to_unix_days();
    let mut per_day = vec![0u64; elapsed_days.max(1)];
    for bucket in daily_history {
        let Ok(day) = i64::try_from(bucket.day_epoch) else {
            continue;
        };
        if day >= start_day && day < end_day {
            let offset = (day - start_day) as usize;
            if offset < per_day.len() {
                per_day[offset] = per_day[offset].saturating_add(bucket.split.proxy_total());
            }
        }
    }
    let mut cum = 0u64;
    let mut curve = Vec::with_capacity(per_day.len());
    for d in per_day {
        cum = cum.saturating_add(d);
        curve.push(cum);
    }
    (curve, cum)
}

enum CurveBuildMode {
    Anchored {
        baseline_bytes: u64,
        anchored_at_unix: Option<u64>,
        using_ledger_anchor: bool,
    },
    FullCycleHistory,
}

fn build_usage_cumulative_curve(
    cycle_window: &ResolvedCycleWindow,
    ledger_sub: Option<&SubscriptionUsageSummary>,
    mode: CurveBuildMode,
    used_bytes: u64,
    reset_offset: BillingOffset,
) -> UsageCurveSeries {
    let len = (cycle_window.elapsed_days as usize).max(1);
    let today_idx = len - 1;
    let (cycle_start_label, today_date_label, cycle_end_label) =
        match (cycle_window.cycle, cycle_window.today_date) {
            (Some(cycle), Some(today)) => (
                format_civil_mm_dd(cycle.start),
                format_civil_mm_dd(today),
                format_civil_mm_dd(cycle.end),
            ),
            _ => (String::new(), String::new(), String::new()),
        };

    if let CurveBuildMode::Anchored {
        baseline_bytes: base,
        anchored_at_unix,
        using_ledger_anchor,
    } = mode
    {
        let anchor_day_idx = match (cycle_window.cycle, anchored_at_unix) {
            (Some(cycle), Some(ts)) => {
                let anchor_date = reset_offset.date(ts);
                let offset = anchor_date
                    .to_unix_days()
                    .saturating_sub(cycle.start.to_unix_days());
                (offset.max(0) as usize).min(today_idx)
            }
            _ => today_idx,
        };
        let anchor_date_label = cycle_window
            .cycle
            .map(|cycle| format_civil_mm_dd(cycle.start.add_days(anchor_day_idx as i64)));

        let mut points = vec![None; len];
        // Legacy ledgers can contain only a suffix of post-calibration days.
        // Whole days after the anchor are recoverable from the hourly ledger.
        let post_daily = ledger_sub
            .filter(|_| using_ledger_anchor)
            .map(|ls| ls.calibration.post_calibration_daily_weighted.as_slice())
            .filter(|days| {
                days.iter()
                    .fold(0u64, |sum, day| sum.saturating_add(day.weighted_bytes))
                    == used_bytes.saturating_sub(base)
            });
        let cycle_daily = ledger_sub.map_or(&[][..], |ls| ls.cycle_daily_weighted_bytes.as_slice());
        let daily = post_daily.unwrap_or(cycle_daily);
        let mut cumulative = base;
        if let Some(cycle) = cycle_window.cycle {
            let start_day = cycle.start.to_unix_days();
            if post_daily.is_none() {
                let anchor_day = (start_day + anchor_day_idx as i64).max(0) as u64;
                let later_bytes = daily
                    .iter()
                    .filter(|day| day.day_epoch > anchor_day)
                    .fold(0u64, |sum, day| sum.saturating_add(day.weighted_bytes));
                let same_day = used_bytes.saturating_sub(base).saturating_sub(later_bytes);
                cumulative = base.saturating_add(
                    same_day.min(lookup_daily_weighted(daily, anchor_day).unwrap_or(0)),
                );
            }
            for (idx, slot) in points.iter_mut().enumerate().skip(anchor_day_idx) {
                if idx > anchor_day_idx || post_daily.is_some() {
                    let day_epoch = (start_day + idx as i64).max(0) as u64;
                    cumulative = cumulative
                        .saturating_add(lookup_daily_weighted(daily, day_epoch).unwrap_or(0));
                }
                *slot = Some(cumulative.min(used_bytes));
            }
        }
        points[today_idx] = Some(used_bytes);

        return UsageCurveSeries {
            points,
            anchor_day_index: Some(anchor_day_idx),
            anchor_baseline_bytes: Some(base),
            cycle_start_label,
            anchor_date_label,
            today_date_label,
            cycle_end_label,
        };
    }

    let points = if used_bytes == 0 {
        vec![Some(0); len]
    } else if let (Some(cycle), Some(ls)) = (cycle_window.cycle, ledger_sub)
        && !ls.cycle_daily_weighted_bytes.is_empty()
    {
        let start_day = cycle.start.to_unix_days();
        let mut cum = 0u64;
        let mut pts = Vec::with_capacity(len);
        for idx in 0..len {
            let day_epoch = (start_day + idx as i64).max(0) as u64;
            if let Some(day_delta) =
                lookup_daily_weighted(&ls.cycle_daily_weighted_bytes, day_epoch)
            {
                cum = cum.saturating_add(day_delta);
            }
            pts.push(Some(cum.min(used_bytes)));
        }
        if let Some(last) = pts.last_mut() {
            *last = Some(used_bytes);
        }
        pts
    } else if !cycle_window.daily_curve.is_empty()
        && *cycle_window.daily_curve.last().unwrap_or(&0) > 0
    {
        build_trusted_unanchored_points(&cycle_window.daily_curve, len, used_bytes)
    } else {
        let mut pts = vec![Some(0); len];
        pts[today_idx] = Some(used_bytes);
        pts
    };

    UsageCurveSeries {
        points,
        anchor_day_index: None,
        anchor_baseline_bytes: None,
        cycle_start_label,
        anchor_date_label: None,
        today_date_label,
        cycle_end_label,
    }
}

fn lookup_daily_weighted(series: &[DailyWeightedBytes], day_epoch: u64) -> Option<u64> {
    let mut sum = 0u64;
    let mut found = false;
    for entry in series {
        if entry.day_epoch == day_epoch {
            sum = sum.saturating_add(entry.weighted_bytes);
            found = true;
        }
    }
    found.then_some(sum)
}

fn build_trusted_unanchored_points(
    series: &[u64],
    len: usize,
    final_used_bytes: u64,
) -> Vec<Option<u64>> {
    let mut pts = Vec::with_capacity(len);
    let mut prev = 0u64;
    for idx in 0..len {
        let raw = series.get(idx).copied().unwrap_or(prev);
        let mono = raw.max(prev).min(final_used_bytes);
        pts.push(Some(mono));
        prev = mono;
    }
    if let Some(last) = pts.last_mut() {
        *last = Some(final_used_bytes);
    }
    pts
}

fn reached_threshold(used: u64, quota: u64, threshold: u8) -> bool {
    u128::from(used) * 100 >= u128::from(quota) * u128::from(threshold)
}

fn compute_alert_level(used: u64, quota: Option<u64>, cfg: &StatsUsageConfig) -> UsageAlertLevel {
    if !cfg.alerts_enabled {
        return UsageAlertLevel::None;
    }
    let Some(quota) = quota.filter(|&q| q > 0) else {
        return UsageAlertLevel::None;
    };
    let mut crossed: Option<u8> = None;
    for &threshold in &cfg.alert_thresholds_pct {
        if !(1..=100).contains(&threshold) {
            continue;
        }
        if reached_threshold(used, quota, threshold) && crossed.is_none_or(|cur| threshold > cur) {
            crossed = Some(threshold);
        }
    }
    match crossed {
        Some(t) if t >= 100 => UsageAlertLevel::Critical { threshold_pct: t },
        Some(t) => UsageAlertLevel::Warning { threshold_pct: t },
        None => UsageAlertLevel::None,
    }
}

/// Evaluates whether crossing a quota threshold should emit a new in-app Toast notification.
///
/// Enforces strict deduplication: each threshold in `cfg.alert_thresholds_pct` fires **at most
/// once per `cycle_key`**. Crossing multiple thresholds in a single jump marks all of them as
/// fired and emits one Toast for the highest crossed threshold.
pub fn evaluate_usage_alert(
    subscription_name: &str,
    cycle_key: &str,
    used_bytes: u64,
    quota_bytes: Option<u64>,
    cfg: &mut StatsUsageConfig,
) -> Option<ToastNotice> {
    evaluate_usage_alert_at(
        subscription_name,
        cycle_key,
        used_bytes,
        quota_bytes,
        cfg,
        0,
    )
}

pub fn evaluate_usage_alert_at(
    subscription_name: &str,
    cycle_key: &str,
    used_bytes: u64,
    quota_bytes: Option<u64>,
    cfg: &mut StatsUsageConfig,
    as_of_unix: u64,
) -> Option<ToastNotice> {
    take_usage_alert(
        subscription_name,
        cycle_key,
        used_bytes,
        quota_bytes,
        cfg,
        as_of_unix,
    )
    .map(|(_, notice)| notice)
}

fn take_usage_alert(
    subscription_name: &str,
    cycle_key: &str,
    used_bytes: u64,
    quota_bytes: Option<u64>,
    cfg: &mut StatsUsageConfig,
    as_of_unix: u64,
) -> Option<(u8, ToastNotice)> {
    if !cfg.alerts_enabled || cycle_key.is_empty() {
        return None;
    }
    let quota = quota_bytes.filter(|&q| q > 0)?;
    let mut thresholds: Vec<u8> = cfg
        .alert_thresholds_pct
        .iter()
        .copied()
        .filter(|&t| (1..=100).contains(&t))
        .collect();
    thresholds.sort_unstable();
    thresholds.dedup();

    // Near midnight another selectable offset may still map to the adjacent cycle.
    let adjacent = (as_of_unix > 0).then(|| {
        [-720, 840].map(|offset| BillingOffset::from(offset).cycle_key(as_of_unix, cfg.reset_day))
    });
    cfg.fired_alerts_by_cycle.retain(|k, v| {
        !v.is_empty() && (k == cycle_key || adjacent.as_ref().is_some_and(|keys| keys.contains(k)))
    });

    let existing_fired = cfg
        .fired_alerts_by_cycle
        .get(cycle_key)
        .map_or(&[][..], Vec::as_slice);

    let mut newly_crossed: Vec<u8> = Vec::new();
    for threshold in thresholds {
        if reached_threshold(used_bytes, quota, threshold) && !existing_fired.contains(&threshold) {
            newly_crossed.push(threshold);
        }
    }
    if newly_crossed.is_empty() {
        return None;
    }

    let fired = cfg
        .fired_alerts_by_cycle
        .entry(cycle_key.to_string())
        .or_default();
    for &t in &newly_crossed {
        fired.push(t);
    }
    fired.sort_unstable();
    fired.dedup();

    let highest = *newly_crossed.last()?;
    let (level, title) = if highest >= 100 && used_bytes > quota {
        (
            ToastLevel::Error,
            format!("{subscription_name} 已超出本周期套餐上限"),
        )
    } else {
        (
            ToastLevel::Warning,
            format!("{subscription_name} 本周期用量已达 {highest}%"),
        )
    };
    let summary =
        "请在「统计 → 订阅用量」查看套餐余量和日预算。每个计费周期内同一阈值仅提醒一次。".into();
    Some((highest, ToastNotice::new(level, title, Some(summary), None)))
}

/// Holds UI selection state and optional fixture datasets inside [`crate::AppState`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StatsState {
    #[serde(skip)]
    pub tab: StatsTab,
    #[serde(skip)]
    pub range: StatsRange,
    #[serde(skip)]
    pub rank_dim: StatsRankDimension,
    #[serde(skip)]
    pub rank_live: bool,
    #[serde(skip)]
    pub selected_subscription_id: Option<String>,
    pub split_by_range: BTreeMap<StatsRange, SplitPeriodData>,
    pub usage_telemetry_by_sub: BTreeMap<String, UsageCycleTelemetry>,
}

impl StatsState {
    /// Returns the fixture split-routing dataset for the active [`StatsRange`], if present.
    #[must_use]
    pub fn active_split(&self) -> Option<&SplitPeriodData> {
        self.split_by_range.get(&self.range)
    }

    /// Builds rich deterministic sample data for all 4 time ranges, 4 ranking dimensions,
    /// and multi-subscription usage telemetry (used by `--scene stats*`).
    #[must_use]
    pub fn demo_fixture() -> Self {
        let mut split_by_range = BTreeMap::new();
        split_by_range.insert(StatsRange::Today, demo_split_today());
        split_by_range.insert(StatsRange::Days7, demo_split_7d());
        split_by_range.insert(StatsRange::Days30, demo_split_30d());
        split_by_range.insert(StatsRange::Days90, demo_split_90d());

        let mut usage_telemetry_by_sub = BTreeMap::new();
        usage_telemetry_by_sub.insert("nebula".into(), demo_usage_telemetry_nebula());
        usage_telemetry_by_sub.insert("backup-local".into(), demo_usage_telemetry_backup());

        Self {
            tab: StatsTab::Split,
            range: StatsRange::Days7,
            rank_dim: StatsRankDimension::App,
            rank_live: false,
            selected_subscription_id: Some("nebula".into()),
            split_by_range,
            usage_telemetry_by_sub,
        }
    }
}

const GIB: u64 = 1_073_741_824;
const MIB: u64 = 1_048_576;

fn demo_split_today() -> SplitPeriodData {
    let buckets = vec![
        SplitBucket {
            label: "00:00".into(),
            proxy_bytes: 210 * MIB,
            direct_bytes: 95 * MIB,
        },
        SplitBucket {
            label: "04:00".into(),
            proxy_bytes: 120 * MIB,
            direct_bytes: 60 * MIB,
        },
        SplitBucket {
            label: "08:00".into(),
            proxy_bytes: 640 * MIB,
            direct_bytes: 280 * MIB,
        },
        SplitBucket {
            label: "12:00".into(),
            proxy_bytes: 1_120 * MIB,
            direct_bytes: 490 * MIB,
        },
        SplitBucket {
            label: "16:00".into(),
            proxy_bytes: 1_480 * MIB,
            direct_bytes: 520 * MIB,
        },
        SplitBucket {
            label: "20:00".into(),
            proxy_bytes: 960 * MIB,
            direct_bytes: 340 * MIB,
        },
    ];
    let proxy_bytes: u64 = buckets
        .iter()
        .fold(0u64, |acc, b| acc.saturating_add(b.proxy_bytes));
    let direct_bytes: u64 = buckets
        .iter()
        .fold(0u64, |acc, b| acc.saturating_add(b.direct_bytes));
    let unclassified_bytes = 285 * MIB;
    let total_bytes = proxy_bytes
        .saturating_add(direct_bytes)
        .saturating_add(unclassified_bytes);
    SplitPeriodData {
        total_bytes,
        proxy_bytes,
        direct_bytes,
        unclassified_bytes,
        new_connections: 3_420,
        blocked_connections: 198,
        buckets,
        top_apps: vec![
            rank(
                "Cursor",
                "经代理 · 东京 03",
                "C",
                1_680 * MIB,
                642,
                1_620 * MIB,
                60 * MIB,
                4,
            ),
            rank(
                "Arc",
                "经代理 + 直连",
                "A",
                1_540 * MIB,
                1_120,
                1_090 * MIB,
                450 * MIB,
                142,
            ),
            rank(
                "WeChat",
                "直连 · 中国大陆",
                "W",
                840 * MIB,
                412,
                40 * MIB,
                800 * MIB,
                0,
            ),
            rank(
                "Discord",
                "经代理 · 东京 03",
                "D",
                720 * MIB,
                286,
                720 * MIB,
                0,
                12,
            ),
            rank(
                "cargo",
                "经代理 · 自动选择",
                "R",
                490 * MIB,
                188,
                440 * MIB,
                50 * MIB,
                0,
            ),
        ],
        top_domains: vec![
            rank(
                "api.anthropic.com",
                "规则 · OpenAI / AI",
                "AI",
                1_140 * MIB,
                488,
                1_140 * MIB,
                0,
                0,
            ),
            rank(
                "github.com",
                "规则 · 境外域名",
                "GH",
                890 * MIB,
                512,
                890 * MIB,
                0,
                0,
            ),
            rank(
                "googlevideo.com",
                "规则 · 流媒体",
                "YT",
                780 * MIB,
                210,
                780 * MIB,
                0,
                0,
            ),
            rank(
                "www.bilibili.com",
                "规则 · 国内直连",
                "BL",
                620 * MIB,
                390,
                0,
                620 * MIB,
                0,
            ),
            rank(
                "doubleclick.net",
                "规则 · 广告拦截",
                "AD",
                18 * MIB,
                198,
                0,
                0,
                198,
            ),
        ],
        top_rules: vec![
            rank(
                "GEOSITE,geolocation-!cn",
                "节点选择 · 东京 03",
                "GS",
                2_540 * MIB,
                1_310,
                2_540 * MIB,
                0,
                0,
            ),
            rank(
                "GEOIP,CN",
                "DIRECT",
                "CN",
                1_510 * MIB,
                1_120,
                0,
                1_510 * MIB,
                0,
            ),
            rank(
                "DOMAIN-SUFFIX,anthropic.com",
                "OpenAI",
                "DM",
                1_140 * MIB,
                488,
                1_140 * MIB,
                0,
                0,
            ),
            rank("MATCH", "节点选择（兜底）", "MT", 285 * MIB, 304, 0, 0, 0),
            rank(
                "GEOSITE,category-ads-all",
                "REJECT",
                "RJ",
                18 * MIB,
                198,
                0,
                0,
                198,
            ),
        ],
        top_nodes: vec![
            rank(
                "东京 03 · 1.5x",
                "VLESS · 38 ms",
                "JP",
                2_460 * MIB,
                1_120,
                2_460 * MIB,
                0,
                0,
            ),
            rank(
                "DIRECT",
                "直连出口",
                "CN",
                1_785 * MIB,
                1_172,
                0,
                1_785 * MIB,
                0,
            ),
            rank(
                "香港 01 · 2x",
                "Shadowsocks · 62 ms",
                "HK",
                1_180 * MIB,
                640,
                1_180 * MIB,
                0,
                0,
            ),
            rank(
                "新加坡 01 · 0.5x",
                "AnyTLS · 79 ms",
                "SG",
                610 * MIB,
                290,
                610 * MIB,
                0,
                0,
            ),
            rank("REJECT", "规则拦截", "RJ", 18 * MIB, 198, 0, 0, 198),
        ],
    }
}

fn demo_split_7d() -> SplitPeriodData {
    let buckets = vec![
        SplitBucket {
            label: "11/28".into(),
            proxy_bytes: 5_100 * MIB,
            direct_bytes: 1_820 * MIB,
        },
        SplitBucket {
            label: "11/29".into(),
            proxy_bytes: 4_350 * MIB,
            direct_bytes: 1_540 * MIB,
        },
        SplitBucket {
            label: "11/30".into(),
            proxy_bytes: 6_240 * MIB,
            direct_bytes: 2_180 * MIB,
        },
        SplitBucket {
            label: "12/01".into(),
            proxy_bytes: 5_820 * MIB,
            direct_bytes: 1_960 * MIB,
        },
        SplitBucket {
            label: "12/02".into(),
            proxy_bytes: 7_150 * MIB,
            direct_bytes: 2_410 * MIB,
        },
        SplitBucket {
            label: "12/03".into(),
            proxy_bytes: 6_480 * MIB,
            direct_bytes: 2_090 * MIB,
        },
        SplitBucket {
            label: "12/04".into(),
            proxy_bytes: 4_530 * MIB,
            direct_bytes: 1_785 * MIB,
        },
    ];
    let proxy_bytes: u64 = buckets
        .iter()
        .fold(0u64, |acc, b| acc.saturating_add(b.proxy_bytes));
    let direct_bytes: u64 = buckets
        .iter()
        .fold(0u64, |acc, b| acc.saturating_add(b.direct_bytes));
    let unclassified_bytes = 2_420 * MIB;
    let total_bytes = proxy_bytes
        .saturating_add(direct_bytes)
        .saturating_add(unclassified_bytes);
    SplitPeriodData {
        total_bytes,
        proxy_bytes,
        direct_bytes,
        unclassified_bytes,
        new_connections: 26_480,
        blocked_connections: 1_284,
        buckets,
        top_apps: vec![
            rank(
                "Arc",
                "经代理 + 直连",
                "A",
                16_820 * MIB,
                9_210,
                12_400 * MIB,
                4_420 * MIB,
                892,
            ),
            rank(
                "Cursor",
                "经代理 · 东京 03",
                "C",
                11_640 * MIB,
                4_890,
                11_120 * MIB,
                520 * MIB,
                28,
            ),
            rank(
                "WeChat",
                "直连 · 中国大陆",
                "W",
                6_920 * MIB,
                3_620,
                210 * MIB,
                6_710 * MIB,
                0,
            ),
            rank(
                "Discord",
                "经代理 · 东京 03",
                "D",
                5_410 * MIB,
                2_180,
                5_410 * MIB,
                0,
                64,
            ),
            rank(
                "cargo",
                "经代理 · 自动选择",
                "R",
                4_290 * MIB,
                1_410,
                3_910 * MIB,
                380 * MIB,
                0,
            ),
            rank(
                "Docker",
                "经代理 · 新加坡 01",
                "D",
                3_180 * MIB,
                980,
                3_180 * MIB,
                0,
                0,
            ),
        ],
        top_domains: vec![
            rank(
                "googlevideo.com",
                "规则 · 流媒体",
                "YT",
                10_920 * MIB,
                1_840,
                10_920 * MIB,
                0,
                0,
            ),
            rank(
                "api.anthropic.com",
                "规则 · OpenAI / AI",
                "AI",
                8_640 * MIB,
                3_920,
                8_640 * MIB,
                0,
                0,
            ),
            rank(
                "github.com",
                "规则 · 境外域名",
                "GH",
                7_180 * MIB,
                4_210,
                7_180 * MIB,
                0,
                0,
            ),
            rank(
                "www.bilibili.com",
                "规则 · 国内直连",
                "BL",
                5_420 * MIB,
                2_890,
                0,
                5_420 * MIB,
                0,
            ),
            rank(
                "registry.npmjs.org",
                "规则 · 开发镜像",
                "NP",
                3_190 * MIB,
                1_640,
                2_690 * MIB,
                500 * MIB,
                0,
            ),
            rank(
                "doubleclick.net",
                "规则 · 广告拦截",
                "AD",
                142 * MIB,
                1_284,
                0,
                0,
                1_284,
            ),
        ],
        top_rules: vec![
            rank(
                "GEOSITE,geolocation-!cn",
                "节点选择 · 东京 03",
                "GS",
                21_480 * MIB,
                10_820,
                21_480 * MIB,
                0,
                0,
            ),
            rank(
                "GEOIP,CN",
                "DIRECT",
                "CN",
                13_785 * MIB,
                8_410,
                0,
                13_785 * MIB,
                0,
            ),
            rank(
                "DOMAIN-SUFFIX,anthropic.com",
                "OpenAI",
                "DM",
                8_640 * MIB,
                3_920,
                8_640 * MIB,
                0,
                0,
            ),
            rank(
                "GEOSITE,youtube",
                "流媒体",
                "YT",
                6_550 * MIB,
                1_420,
                6_550 * MIB,
                0,
                0,
            ),
            rank("MATCH", "未归类 / 兜底", "MT", 2_420 * MIB, 626, 0, 0, 0),
            rank(
                "GEOSITE,category-ads-all",
                "REJECT",
                "RJ",
                142 * MIB,
                1_284,
                0,
                0,
                1_284,
            ),
        ],
        top_nodes: vec![
            rank(
                "东京 03 · 1.5x",
                "VLESS · 38 ms",
                "JP",
                18_420 * MIB,
                8_420,
                18_420 * MIB,
                0,
                0,
            ),
            rank(
                "DIRECT",
                "直连出口",
                "CN",
                13_785 * MIB,
                7_946,
                0,
                13_785 * MIB,
                0,
            ),
            rank(
                "香港 01 · 2x",
                "Shadowsocks · 62 ms",
                "HK",
                10_650 * MIB,
                4_910,
                10_650 * MIB,
                0,
                0,
            ),
            rank(
                "新加坡 01 · 0.5x",
                "AnyTLS · 79 ms",
                "SG",
                6_840 * MIB,
                2_610,
                6_840 * MIB,
                0,
                0,
            ),
            rank(
                "洛杉矶 01",
                "Hysteria2 · 162 ms",
                "US",
                3_760 * MIB,
                1_310,
                3_760 * MIB,
                0,
                0,
            ),
            rank("REJECT", "规则拦截", "RJ", 142 * MIB, 1_284, 0, 0, 1_284),
        ],
    }
}

fn demo_split_30d() -> SplitPeriodData {
    let buckets = vec![
        SplitBucket {
            label: "11/05".into(),
            proxy_bytes: 18 * GIB,
            direct_bytes: 6 * GIB,
        },
        SplitBucket {
            label: "11/10".into(),
            proxy_bytes: 22 * GIB,
            direct_bytes: 7 * GIB,
        },
        SplitBucket {
            label: "11/15".into(),
            proxy_bytes: 19 * GIB,
            direct_bytes: 8 * GIB,
        },
        SplitBucket {
            label: "11/20".into(),
            proxy_bytes: 25 * GIB,
            direct_bytes: 9 * GIB,
        },
        SplitBucket {
            label: "11/25".into(),
            proxy_bytes: 21 * GIB,
            direct_bytes: 7 * GIB,
        },
        SplitBucket {
            label: "11/30".into(),
            proxy_bytes: 26 * GIB,
            direct_bytes: 8 * GIB,
        },
        SplitBucket {
            label: "12/04".into(),
            proxy_bytes: 20 * GIB,
            direct_bytes: 6 * GIB,
        },
    ];
    let proxy_bytes: u64 = buckets
        .iter()
        .fold(0u64, |acc, b| acc.saturating_add(b.proxy_bytes));
    let direct_bytes: u64 = buckets
        .iter()
        .fold(0u64, |acc, b| acc.saturating_add(b.direct_bytes));
    let unclassified_bytes = 9 * GIB;
    let total_bytes = proxy_bytes
        .saturating_add(direct_bytes)
        .saturating_add(unclassified_bytes);
    SplitPeriodData {
        total_bytes,
        proxy_bytes,
        direct_bytes,
        unclassified_bytes,
        new_connections: 112_840,
        blocked_connections: 5_642,
        buckets,
        top_apps: vec![
            rank(
                "Arc",
                "经代理 + 直连",
                "A",
                68 * GIB,
                41_200,
                51 * GIB,
                17 * GIB,
                4_120,
            ),
            rank(
                "Cursor",
                "经代理 · 东京 03",
                "C",
                46 * GIB,
                19_800,
                44 * GIB,
                2 * GIB,
                120,
            ),
            rank(
                "WeChat",
                "直连 · 中国大陆",
                "W",
                29 * GIB,
                16_400,
                GIB,
                28 * GIB,
                0,
            ),
            rank(
                "Discord",
                "经代理 · 东京 03",
                "D",
                21 * GIB,
                8_910,
                21 * GIB,
                0,
                240,
            ),
            rank(
                "Docker",
                "经代理 · 新加坡 01",
                "D",
                16 * GIB,
                4_320,
                16 * GIB,
                0,
                0,
            ),
        ],
        top_domains: vec![
            rank(
                "googlevideo.com",
                "规则 · 流媒体",
                "YT",
                44 * GIB,
                7_620,
                44 * GIB,
                0,
                0,
            ),
            rank(
                "api.anthropic.com",
                "规则 · OpenAI / AI",
                "AI",
                36 * GIB,
                16_400,
                36 * GIB,
                0,
                0,
            ),
            rank(
                "github.com",
                "规则 · 境外域名",
                "GH",
                29 * GIB,
                18_120,
                29 * GIB,
                0,
                0,
            ),
            rank(
                "www.bilibili.com",
                "规则 · 国内直连",
                "BL",
                24 * GIB,
                12_800,
                0,
                24 * GIB,
                0,
            ),
            rank(
                "doubleclick.net",
                "规则 · 广告拦截",
                "AD",
                620 * MIB,
                5_642,
                0,
                0,
                5_642,
            ),
        ],
        top_rules: vec![
            rank(
                "GEOSITE,geolocation-!cn",
                "节点选择 · 东京 03",
                "GS",
                82 * GIB,
                46_200,
                82 * GIB,
                0,
                0,
            ),
            rank("GEOIP,CN", "DIRECT", "CN", 51 * GIB, 35_400, 0, 51 * GIB, 0),
            rank(
                "DOMAIN-SUFFIX,anthropic.com",
                "OpenAI",
                "DM",
                36 * GIB,
                16_400,
                36 * GIB,
                0,
                0,
            ),
            rank("MATCH", "未归类 / 兜底", "MT", 9 * GIB, 3_198, 0, 0, 0),
            rank(
                "GEOSITE,category-ads-all",
                "REJECT",
                "RJ",
                620 * MIB,
                5_642,
                0,
                0,
                5_642,
            ),
        ],
        top_nodes: vec![
            rank(
                "东京 03 · 1.5x",
                "VLESS · 38 ms",
                "JP",
                71 * GIB,
                36_400,
                71 * GIB,
                0,
                0,
            ),
            rank("DIRECT", "直连出口", "CN", 51 * GIB, 35_400, 0, 51 * GIB, 0),
            rank(
                "香港 01 · 2x",
                "Shadowsocks · 62 ms",
                "HK",
                42 * GIB,
                19_200,
                42 * GIB,
                0,
                0,
            ),
            rank(
                "新加坡 01 · 0.5x",
                "AnyTLS · 79 ms",
                "SG",
                26 * GIB,
                11_400,
                26 * GIB,
                0,
                0,
            ),
            rank(
                "洛杉矶 01",
                "Hysteria2 · 162 ms",
                "US",
                12 * GIB,
                4_800,
                12 * GIB,
                0,
                0,
            ),
        ],
    }
}

fn demo_split_90d() -> SplitPeriodData {
    let buckets = vec![
        SplitBucket {
            label: "09月下".into(),
            proxy_bytes: 62 * GIB,
            direct_bytes: 21 * GIB,
        },
        SplitBucket {
            label: "10月上".into(),
            proxy_bytes: 74 * GIB,
            direct_bytes: 24 * GIB,
        },
        SplitBucket {
            label: "10月下".into(),
            proxy_bytes: 69 * GIB,
            direct_bytes: 26 * GIB,
        },
        SplitBucket {
            label: "11月上".into(),
            proxy_bytes: 81 * GIB,
            direct_bytes: 28 * GIB,
        },
        SplitBucket {
            label: "11月下".into(),
            proxy_bytes: 78 * GIB,
            direct_bytes: 25 * GIB,
        },
        SplitBucket {
            label: "12月初".into(),
            proxy_bytes: 66 * GIB,
            direct_bytes: 22 * GIB,
        },
    ];
    let proxy_bytes: u64 = buckets
        .iter()
        .fold(0u64, |acc, b| acc.saturating_add(b.proxy_bytes));
    let direct_bytes: u64 = buckets
        .iter()
        .fold(0u64, |acc, b| acc.saturating_add(b.direct_bytes));
    let unclassified_bytes = 28 * GIB;
    let total_bytes = proxy_bytes
        .saturating_add(direct_bytes)
        .saturating_add(unclassified_bytes);
    SplitPeriodData {
        total_bytes,
        proxy_bytes,
        direct_bytes,
        unclassified_bytes,
        new_connections: 334_920,
        blocked_connections: 16_920,
        buckets,
        top_apps: vec![
            rank(
                "Arc",
                "经代理 + 直连",
                "A",
                198 * GIB,
                124_000,
                148 * GIB,
                50 * GIB,
                11_800,
            ),
            rank(
                "Cursor",
                "经代理 · 东京 03",
                "C",
                132 * GIB,
                58_400,
                126 * GIB,
                6 * GIB,
                340,
            ),
            rank(
                "WeChat",
                "直连 · 中国大陆",
                "W",
                84 * GIB,
                49_200,
                3 * GIB,
                81 * GIB,
                0,
            ),
            rank(
                "Discord",
                "经代理 · 东京 03",
                "D",
                64 * GIB,
                26_100,
                64 * GIB,
                0,
                720,
            ),
            rank(
                "Docker",
                "经代理 · 新加坡 01",
                "D",
                49 * GIB,
                13_900,
                49 * GIB,
                0,
                0,
            ),
        ],
        top_domains: vec![
            rank(
                "googlevideo.com",
                "规则 · 流媒体",
                "YT",
                128 * GIB,
                22_400,
                128 * GIB,
                0,
                0,
            ),
            rank(
                "api.anthropic.com",
                "规则 · OpenAI / AI",
                "AI",
                104 * GIB,
                48_900,
                104 * GIB,
                0,
                0,
            ),
            rank(
                "github.com",
                "规则 · 境外域名",
                "GH",
                86 * GIB,
                54_200,
                86 * GIB,
                0,
                0,
            ),
            rank(
                "www.bilibili.com",
                "规则 · 国内直连",
                "BL",
                69 * GIB,
                38_100,
                0,
                69 * GIB,
                0,
            ),
            rank(
                "doubleclick.net",
                "规则 · 广告拦截",
                "AD",
                2 * GIB,
                16_920,
                0,
                0,
                16_920,
            ),
        ],
        top_rules: vec![
            rank(
                "GEOSITE,geolocation-!cn",
                "节点选择 · 东京 03",
                "GS",
                236 * GIB,
                138_000,
                236 * GIB,
                0,
                0,
            ),
            rank(
                "GEOIP,CN",
                "DIRECT",
                "CN",
                146 * GIB,
                104_000,
                0,
                146 * GIB,
                0,
            ),
            rank(
                "DOMAIN-SUFFIX,anthropic.com",
                "OpenAI",
                "DM",
                104 * GIB,
                48_900,
                104 * GIB,
                0,
                0,
            ),
            rank("MATCH", "未归类 / 兜底", "MT", 28 * GIB, 9_400, 0, 0, 0),
            rank(
                "GEOSITE,category-ads-all",
                "REJECT",
                "RJ",
                2 * GIB,
                16_920,
                0,
                0,
                16_920,
            ),
        ],
        top_nodes: vec![
            rank(
                "东京 03 · 1.5x",
                "VLESS · 38 ms",
                "JP",
                204 * GIB,
                108_000,
                204 * GIB,
                0,
                0,
            ),
            rank(
                "DIRECT",
                "直连出口",
                "CN",
                146 * GIB,
                104_000,
                0,
                146 * GIB,
                0,
            ),
            rank(
                "香港 01 · 2x",
                "Shadowsocks · 62 ms",
                "HK",
                118 * GIB,
                56_000,
                118 * GIB,
                0,
                0,
            ),
            rank(
                "新加坡 01 · 0.5x",
                "AnyTLS · 79 ms",
                "SG",
                72 * GIB,
                34_000,
                72 * GIB,
                0,
                0,
            ),
            rank(
                "洛杉矶 01",
                "Hysteria2 · 162 ms",
                "US",
                36 * GIB,
                16_000,
                36 * GIB,
                0,
                0,
            ),
        ],
    }
}

fn demo_usage_telemetry_nebula() -> UsageCycleTelemetry {
    let daily: Vec<u64> = [
        3, 7, 11, 15, 19, 24, 28, 32, 36, 40, 44, 48, 52, 55, 59, 62, 65, 68,
    ]
    .into_iter()
    .map(|g| g * GIB)
    .collect();
    UsageCycleTelemetry {
        cycle_key: "2026-12-01".into(),
        cycle_days: 30,
        elapsed_days: 18,
        daily_cumulative_raw_bytes: daily,
        node_raw_bytes: vec![
            ("东京 03 · 1.5x".into(), 26 * GIB),
            ("香港 01 · 2x".into(), 11 * GIB),
            ("新加坡 01 · 0.5x".into(), 14 * GIB),
            ("洛杉矶 01".into(), 6 * GIB),
        ],
    }
}

fn demo_usage_telemetry_backup() -> UsageCycleTelemetry {
    let daily: Vec<u64> = [
        8, 17, 26, 35, 44, 54, 63, 72, 81, 91, 100, 109, 118, 127, 136, 145, 155, 164,
    ]
    .into_iter()
    .map(|g| g * GIB)
    .collect();
    UsageCycleTelemetry {
        cycle_key: "2026-12-01".into(),
        cycle_days: 30,
        elapsed_days: 18,
        daily_cumulative_raw_bytes: daily,
        node_raw_bytes: vec![
            ("香港 IPLC · 2x".into(), 38 * GIB),
            ("东京 03 · 1.5x".into(), 42 * GIB),
            ("新加坡 01 · 0.5x".into(), 28 * GIB),
            ("洛杉矶 01".into(), 11 * GIB),
        ],
    }
}

#[allow(clippy::too_many_arguments)]
fn rank(
    name: &str,
    subtitle: &str,
    badge: &str,
    bytes: u64,
    connections: u64,
    proxy_bytes: u64,
    direct_bytes: u64,
    blocked_count: u64,
) -> SplitRankItem {
    SplitRankItem {
        name: name.into(),
        subtitle: subtitle.into(),
        badge: badge.into(),
        bytes,
        connections,
        proxy_bytes,
        direct_bytes,
        blocked_count,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::SubscriptionKind;
    use crate::traffic_ledger::{SECS_PER_DAY, TrafficSplitBytes};
    use crate::traffic_stats::CivilDate;

    #[test]
    fn resolve_multiplier_uses_hardened_parser_zero_x_override_and_master_switch() {
        let mut cfg = StatsUsageConfig {
            auto_parse_multiplier: true,
            ..StatsUsageConfig::default()
        };

        assert_eq!(
            resolve_node_multiplier("香港 01 · 2x", &cfg),
            (
                NodeMultiplier::from_milli(2_000),
                MultiplierSource::AutoParsed
            )
        );
        assert_eq!(
            resolve_node_multiplier("下载专用 0x 免费", &cfg),
            (NodeMultiplier::ZERO, MultiplierSource::AutoParsed)
        );
        assert_eq!(
            resolve_node_multiplier("HK-X02", &cfg),
            (NodeMultiplier::ONE, MultiplierSource::Default)
        );
        assert_eq!(
            resolve_node_multiplier("x86 服务器", &cfg),
            (NodeMultiplier::ONE, MultiplierSource::Default)
        );

        cfg.auto_parse_multiplier = false;
        assert_eq!(
            resolve_node_multiplier("香港 01 · 2x", &cfg),
            (NodeMultiplier::ONE, MultiplierSource::Disabled)
        );

        // Reserved per-node manual override takes precedence even when auto-parse is disabled.
        cfg.node_multiplier_overrides
            .insert("香港 01 · 2x".into(), NodeMultiplier::from_milli(3_500));
        assert_eq!(
            resolve_node_multiplier("香港 01 · 2x", &cfg),
            (
                NodeMultiplier::from_milli(3_500),
                MultiplierSource::ManualOverride
            )
        );
    }

    #[test]
    fn usage_budget_gives_a_daily_allowance_and_compares_exact_pace_to_reset() {
        let telemetry = demo_usage_telemetry_backup();
        let view = |quota| {
            resolve_usage_view(
                None,
                &StatsUsageConfig {
                    quota_bytes: Some(quota),
                    ..Default::default()
                },
                Some(&telemetry),
                None,
                None,
            )
        };
        let typical = view(200 * GIB);
        assert_eq!(typical.days_remaining, 12);
        assert_eq!(
            typical.budget_label().as_deref(),
            Some("约 4 天用完 · 3 GB/天")
        );
        assert_eq!(
            view(165 * GIB).budget_outlook(),
            Some(UsageOutlook::LessThanOneDay)
        );
        assert_eq!(
            view(164 * GIB + 1).daily_budget_label().as_deref(),
            Some("不足 1 B")
        );
        assert_eq!(view(164 * GIB).budget_label().as_deref(), Some("已用完"));
        assert_eq!(
            view(164 * GIB - 1).budget_label().as_deref(),
            Some("已超额")
        );
        assert_eq!(view(164 * GIB).daily_budget_label(), None);
        assert_eq!(view(0).budget_label(), None);
        let break_even = (164 * GIB * 30).div_ceil(18);
        assert!(
            view(break_even - 1)
                .budget_label()
                .unwrap()
                .starts_with("可能提前用完")
        );
        assert_eq!(
            view(break_even).budget_outlook(),
            Some(UsageOutlook::EnoughUntilReset)
        );
        assert_eq!(
            view(break_even - 1).budget_outlook(),
            Some(UsageOutlook::JustShortOfReset)
        );
        assert_eq!(
            view(u64::MAX).budget_outlook(),
            Some(UsageOutlook::EnoughUntilReset)
        );
    }

    #[test]
    fn usage_budget_does_not_extrapolate_padded_days_or_confuse_last_day_with_reset() {
        let cfg = StatsUsageConfig {
            quota_bytes: Some(120 * GIB),
            reset_day: 31,
            ..Default::default()
        };
        assert_eq!(
            resolve_usage_view(None, &cfg, None, None, None).budget_label(),
            None
        );
        let mut ledger = crate::TrafficLedger::default();
        let day = |d| {
            CivilDate::try_new(2026, 2, d)
                .expect("February")
                .to_unix_days() as u64
                * SECS_PER_DAY
        };
        let resolve = |ledger: &crate::TrafficLedger, d| {
            let accounting = ledger.summarize(day(d), &[], None);
            resolve_usage_view(None, &cfg, None, Some(&accounting), None)
        };
        let empty = resolve(&ledger, 17);
        assert_eq!(
            empty.budget_outlook(),
            Some(UsageOutlook::InsufficientHistory)
        );
        assert!(empty.daily_budget_label().is_some());
        ledger.record_delta(
            day(18),
            TrafficSplitBytes {
                proxy_down: 30 * GIB,
                ..Default::default()
            },
            None,
        );
        let one = resolve(&ledger, 19);
        assert_eq!(
            one.budget_outlook(),
            Some(UsageOutlook::InsufficientHistory)
        );
        assert_eq!(one.daily_budget_label().as_deref(), Some("11.25 GB"));
        ledger.record_delta(
            day(20),
            TrafficSplitBytes {
                proxy_down: GIB,
                ..Default::default()
            },
            None,
        );
        assert_eq!(
            resolve(&ledger, 20).budget_outlook(),
            Some(UsageOutlook::EnoughUntilReset)
        );
        let last = resolve(&ledger, 27);
        assert_eq!(last.budget_label().as_deref(), Some("明日重置"));
        assert_eq!(last.daily_budget_label(), None);
        let first = resolve(&ledger, 28);
        assert_eq!(first.budget_outlook(), Some(UsageOutlook::ResetToday));
        assert_eq!(first.used_bytes, 0);
        assert_eq!(first.daily_budget_label().as_deref(), Some("4 GB"));
    }

    #[test]
    fn resolve_usage_view_distinguishes_provider_local_estimate_and_unconfigured() {
        let tel = demo_usage_telemetry_backup();

        let provider_sub = SubscriptionMeta {
            id: "nebula".into(),
            name: "Nebula Cloud".into(),
            kind: SubscriptionKind::Remote,
            used_bytes: Some(80 * GIB),
            total_bytes: Some(200 * GIB),
            ..SubscriptionMeta::default()
        };
        let cfg_empty = StatsUsageConfig::default();
        let v_provider =
            resolve_usage_view(Some(&provider_sub), &cfg_empty, Some(&tel), None, None);
        assert_eq!(v_provider.source_state, UsageSourceState::ProviderData);
        assert_eq!(v_provider.used_bytes, 80 * GIB);
        assert_eq!(v_provider.quota_bytes, Some(200 * GIB));

        let local_sub = SubscriptionMeta {
            id: "backup-local".into(),
            name: "Backup · 自建".into(),
            kind: SubscriptionKind::LocalFile,
            ..SubscriptionMeta::default()
        };
        let v_unset = resolve_usage_view(Some(&local_sub), &cfg_empty, Some(&tel), None, None);
        assert_eq!(v_unset.source_state, UsageSourceState::Unconfigured);
        assert_eq!(v_unset.quota_bytes, None);

        let mut cfg_local = StatsUsageConfig {
            quota_bytes: Some(200 * GIB),
            reset_day: 1,
            auto_parse_multiplier: true,
            ..StatsUsageConfig::default()
        };
        let v_est = resolve_usage_view(Some(&local_sub), &cfg_local, Some(&tel), None, None);
        assert_eq!(v_est.source_state, UsageSourceState::LocalEstimate);
        assert_eq!(v_est.weighted_proxy_bytes, 164 * GIB);
        assert_eq!(v_est.used_bytes, 164 * GIB);
        assert_eq!(
            v_est.alert_level,
            UsageAlertLevel::Warning { threshold_pct: 80 }
        );

        cfg_local.calibration = Some(UsageCalibration {
            cycle_key: tel.cycle_key.clone(),
            calibrated_used_bytes: 184 * GIB,
            baseline_weighted_bytes: v_est.weighted_proxy_bytes,
            updated_label: "刚刚".into(),
            anchored_at_unix: 0,
        });
        let v_cal = resolve_usage_view(Some(&local_sub), &cfg_local, Some(&tel), None, None);
        assert_eq!(v_cal.used_bytes, 184 * GIB);
        assert_eq!(v_cal.anchor_baseline_bytes, Some(184 * GIB));
        assert_eq!(v_cal.anchor_source, UsageAnchorSource::ManualCalibration);
        assert_eq!(v_cal.post_anchor_delta_bytes, 0);
        assert_eq!(v_cal.source_badge_label(), "手动校准");
        assert_eq!(
            v_cal.alert_level,
            UsageAlertLevel::Warning { threshold_pct: 90 }
        );
    }

    #[test]
    fn live_traffic_accounting_populates_split_and_real_billing_cycle_usage() {
        // 2026-12-18 12:00:00 UTC -> CivilDate(2026, 12, 18), reset_day=1 => elapsed=18/31, remaining=13.
        let dec18 = CivilDate::try_new(2026, 12, 18).expect("valid date");
        let as_of_unix = (dec18.to_unix_days() as u64) * SECS_PER_DAY + 43_200;
        let dec17_epoch = (CivilDate::try_new(2026, 12, 17)
            .expect("valid date")
            .to_unix_days()) as u64;
        let dec18_epoch = dec18.to_unix_days() as u64;

        let accounting = TrafficAccountingSummary {
            as_of_unix,
            today: TrafficSplitBytes {
                proxy_up: GIB,
                proxy_down: 4 * GIB,
                direct_up: 512 * MIB,
                direct_down: GIB,
            },
            last_7d: TrafficSplitBytes {
                proxy_up: 5 * GIB,
                proxy_down: 20 * GIB,
                direct_up: 2 * GIB,
                direct_down: 8 * GIB,
            },
            daily_history: vec![
                DailyTrafficBucket {
                    day_epoch: dec17_epoch,
                    date: "2026-12-17".into(),
                    split: TrafficSplitBytes {
                        proxy_up: 4 * GIB,
                        proxy_down: 16 * GIB,
                        direct_up: GIB,
                        direct_down: 4 * GIB,
                    },
                },
                DailyTrafficBucket {
                    day_epoch: dec18_epoch,
                    date: "2026-12-18".into(),
                    split: TrafficSplitBytes {
                        proxy_up: GIB,
                        proxy_down: 4 * GIB,
                        direct_up: 512 * MIB,
                        direct_down: GIB,
                    },
                },
            ],
            ..TrafficAccountingSummary::default()
        };

        let split = build_split_period_from_accounting(
            StatsRange::Days7,
            &accounting,
            &ConnectionsSnapshot::default(),
        );
        assert!(!split.is_empty());
        assert_eq!(split.proxy_bytes, 25 * GIB);
        assert_eq!(split.direct_bytes, 10 * GIB);
        assert_eq!(split.buckets.len(), 2);

        let local_sub = SubscriptionMeta {
            id: "self-hosted".into(),
            name: "Self Hosted".into(),
            kind: SubscriptionKind::LocalFile,
            ..SubscriptionMeta::default()
        };
        let cfg = StatsUsageConfig {
            quota_bytes: Some(100 * GIB),
            reset_day: 1,
            ..StatsUsageConfig::default()
        };
        let usage = resolve_usage_view(Some(&local_sub), &cfg, None, Some(&accounting), None);
        assert_eq!(usage.source_state, UsageSourceState::LocalEstimate);
        assert_eq!(usage.cycle_key, "2026-12-01");
        assert_eq!(usage.cycle_days, 31);
        assert_eq!(usage.elapsed_days, 18);
        assert_eq!(usage.used_bytes, 25 * GIB);
        // Projected over 31 days from 25 GB in 18 days = ~43 GB (NOT 30x = 750 GB!).
        assert!(usage.projected_end_bytes > 40 * GIB && usage.projected_end_bytes < 46 * GIB);
    }

    #[test]
    fn quota_threshold_uses_exact_bytes_before_rounding_for_display() {
        let mut cfg = StatsUsageConfig {
            alert_thresholds_pct: vec![100],
            ..Default::default()
        };
        let quota = 200 * GIB;
        assert_eq!(
            compute_alert_level(quota - 1, Some(quota), &cfg),
            UsageAlertLevel::None
        );
        assert!(
            evaluate_usage_alert("Backup", "2026-12-01", quota - 1, Some(quota), &mut cfg)
                .is_none()
        );
        let full = evaluate_usage_alert("Backup", "2026-12-01", quota, Some(quota), &mut cfg)
            .expect("quota reached");
        assert_eq!(full.title, "Backup 本周期用量已达 100%");
        assert!(
            evaluate_usage_alert("Backup", "2026-12-01", quota + 1, Some(quota), &mut cfg)
                .is_none()
        );
        let over = evaluate_usage_alert("Backup", "2027-01-01", quota + 1, Some(quota), &mut cfg)
            .expect("quota exceeded");
        assert!(over.title.contains("已超出"));
    }

    #[test]
    fn usage_alert_fires_at_most_once_per_threshold_per_billing_cycle() {
        let mut cfg = StatsUsageConfig {
            quota_bytes: Some(100 * GIB),
            alerts_enabled: true,
            alert_thresholds_pct: vec![80, 90, 100],
            ..StatsUsageConfig::default()
        };

        assert!(
            evaluate_usage_alert("Backup", "2026-12-01", 79 * GIB, cfg.quota_bytes, &mut cfg)
                .is_none()
        );
        let t80 = evaluate_usage_alert("Backup", "2026-12-01", 82 * GIB, cfg.quota_bytes, &mut cfg)
            .expect("80% threshold should fire");
        assert_eq!(t80.level, ToastLevel::Warning);
        assert!(t80.title.contains("80%"));

        assert!(
            evaluate_usage_alert("Backup", "2026-12-01", 85 * GIB, cfg.quota_bytes, &mut cfg)
                .is_none()
        );

        let t100 =
            evaluate_usage_alert("Backup", "2026-12-01", 102 * GIB, cfg.quota_bytes, &mut cfg)
                .expect("100% threshold should fire");
        assert_eq!(t100.level, ToastLevel::Error);
        assert_eq!(
            cfg.fired_alerts_by_cycle
                .get("2026-12-01")
                .map(Vec::as_slice),
            Some(&[80, 90, 100][..])
        );

        let next_cycle =
            evaluate_usage_alert("Backup", "2027-01-01", 81 * GIB, cfg.quota_bytes, &mut cfg)
                .expect("new billing cycle should fire 80% once");
        assert_eq!(next_cycle.level, ToastLevel::Warning);
    }

    #[test]
    fn split_period_blocked_ratio_and_shares_handle_zero_and_unclassified() {
        let empty = SplitPeriodData::default();
        assert!(empty.is_empty());
        assert_eq!(empty.blocked_ratio_pct(), 0.0);
        assert_eq!(empty.proxy_share_pct(), 0.0);

        let demo = demo_split_7d();
        assert!(!demo.is_empty());
        assert!(demo.unclassified_bytes > 0);
        let sum_pct =
            demo.proxy_share_pct() + demo.direct_share_pct() + demo.unclassified_share_pct();
        assert!((sum_pct - 100.0).abs() < 0.01);
        assert!(demo.blocked_ratio_pct() > 4.0 && demo.blocked_ratio_pct() < 6.0);
        for pair in demo.top_nodes.windows(2) {
            assert!(pair[0].bytes >= pair[1].bytes);
        }
    }

    #[test]
    fn short_mm_dd_handles_multibyte_utf8_without_panicking() {
        assert_eq!(short_mm_dd("2026-12-04"), "12/04");
        assert_eq!(short_mm_dd("2026年12月04日"), "2026年12月04日");
        assert_eq!(short_mm_dd("中文日期字符串"), "中文日期字符串");
        assert_eq!(short_mm_dd("short"), "short");
    }

    #[test]
    fn usage_alert_does_not_pollute_config_and_ignores_zero_threshold() {
        let mut cfg = StatsUsageConfig {
            quota_bytes: Some(100 * GIB),
            alert_thresholds_pct: vec![0, 80, 90, 100, 101],
            ..StatsUsageConfig::default()
        };
        assert_eq!(
            compute_alert_level(0, cfg.quota_bytes, &cfg),
            UsageAlertLevel::None
        );
        assert!(
            evaluate_usage_alert("Main", "2026-12-01", 0, cfg.quota_bytes, &mut cfg).is_none(),
            "threshold 0 must never fire on 0 usage"
        );
        assert!(
            cfg.fired_alerts_by_cycle.is_empty(),
            "non-firing check must not insert empty cycle entry"
        );

        let mut default_cfg = StatsUsageConfig::default();
        assert!(default_cfg.is_default_empty());
        assert!(
            evaluate_usage_alert(
                "Main",
                "2026-12-01",
                10 * GIB,
                Some(100 * GIB),
                &mut default_cfg
            )
            .is_none()
        );
        assert!(
            default_cfg.is_default_empty(),
            "default config must remain default-empty when no threshold fires"
        );

        let mut rolling = StatsUsageConfig {
            quota_bytes: Some(100 * GIB),
            ..StatsUsageConfig::default()
        };
        assert!(
            evaluate_usage_alert(
                "Main",
                "2026-11-01",
                85 * GIB,
                rolling.quota_bytes,
                &mut rolling
            )
            .is_some()
        );
        assert!(rolling.fired_alerts_by_cycle.contains_key("2026-11-01"));
        assert!(
            evaluate_usage_alert(
                "Main",
                "2026-12-01",
                10 * GIB,
                rolling.quota_bytes,
                &mut rolling
            )
            .is_none()
        );
        assert!(
            rolling.fired_alerts_by_cycle.is_empty(),
            "expired cycle keys must be pruned"
        );
    }

    #[test]
    fn cycle_days_sum_invariant_and_no_hardcoded_2026_fallback() {
        let dec18 = CivilDate::try_new(2026, 12, 18).expect("valid date");
        let as_of_unix = (dec18.to_unix_days() as u64) * SECS_PER_DAY + 43_200;
        let accounting = TrafficAccountingSummary {
            as_of_unix,
            ..TrafficAccountingSummary::default()
        };
        let cfg = StatsUsageConfig {
            quota_bytes: Some(100 * GIB),
            reset_day: 1,
            ..StatsUsageConfig::default()
        };
        let live = resolve_usage_view(None, &cfg, None, Some(&accounting), None);
        assert_eq!(live.cycle_days, 31);
        assert_eq!(live.elapsed_days, 18);
        assert_eq!(live.days_remaining, 13);
        assert_eq!(live.elapsed_days + live.days_remaining, live.cycle_days);

        let offline = resolve_usage_view(None, &cfg, None, None, None);
        assert_ne!(offline.cycle_key, "2026-12-01");
        assert!(offline.cycle_key.is_empty());
        assert_eq!(
            offline.elapsed_days + offline.days_remaining,
            offline.cycle_days
        );
    }

    #[test]
    fn provider_data_respects_manual_label_and_fresher_provider_sync() {
        let ts_old = 1_796_304_000u64;
        let ts_new = ts_old + 3_600;
        let ts_manual = ts_new + 3_600;
        let accounting_with =
            |calibrated_at: u64, baseline: u64, source: LedgerCalibrationSource| {
                let mut usages = BTreeMap::new();
                usages.insert(
                    "sub-a".into(),
                    crate::traffic_ledger::SubscriptionUsageSummary {
                        subscription_id: "sub-a".into(),
                        calibration: crate::traffic_ledger::SubscriptionUsageCalibration {
                            baseline_used_bytes: baseline,
                            calibrated_at_unix: calibrated_at,
                            delta_since_calibration_bytes: 2 * GIB,
                            cycle_key: Some("2026-12-01".into()),
                            source,
                            ..Default::default()
                        },
                        current_cycle_key: Some("2026-12-01".into()),
                        calibration_in_current_cycle: true,
                        ..Default::default()
                    },
                );
                TrafficAccountingSummary {
                    as_of_unix: ts_manual + 60,
                    subscription_usages: usages,
                    ..Default::default()
                }
            };

        let sub = SubscriptionMeta {
            id: "sub-a".into(),
            name: "Sub A".into(),
            kind: SubscriptionKind::Remote,
            used_bytes: Some(50 * GIB),
            total_bytes: Some(200 * GIB),
            userinfo_synced_at_unix: Some(ts_new),
            ..Default::default()
        };
        let cfg = StatsUsageConfig::default();

        let stale_acc = accounting_with(ts_old, 30 * GIB, LedgerCalibrationSource::Manual);
        let stale_view = resolve_usage_view(Some(&sub), &cfg, None, Some(&stale_acc), None);
        assert_eq!(stale_view.source_state, UsageSourceState::ProviderData);
        assert_eq!(stale_view.used_bytes, 50 * GIB);
        assert_eq!(stale_view.post_anchor_delta_bytes, 0);

        let manual_acc = accounting_with(ts_manual, 60 * GIB, LedgerCalibrationSource::Manual);
        let manual_view = resolve_usage_view(Some(&sub), &cfg, None, Some(&manual_acc), None);
        assert_eq!(manual_view.source_state, UsageSourceState::ProviderData);
        assert_eq!(manual_view.used_bytes, 62 * GIB);
        let label = manual_view
            .calibration_label
            .as_deref()
            .expect("manual calibration label");
        assert!(label.contains("手动校准"), "unexpected label: {label}");
        assert!(
            !label.contains("机场基准"),
            "must not mislabel manual as provider: {label}"
        );
    }

    #[test]
    fn unscoped_zero_x_free_node_is_not_billed_as_one_x() {
        let dec18 = CivilDate::try_new(2026, 12, 18).expect("valid date");
        let as_of_unix = (dec18.to_unix_days() as u64) * SECS_PER_DAY + 43_200;
        let dec18_epoch = dec18.to_unix_days() as u64;

        let mut usages = BTreeMap::new();
        usages.insert(
            crate::BOOTSTRAP_RULE_SCOPE.into(),
            crate::traffic_ledger::SubscriptionUsageSummary {
                subscription_id: crate::BOOTSTRAP_RULE_SCOPE.into(),
                cycle_weighted_proxy_bytes: 0,
                current_cycle_key: Some("2026-12-01".into()),
                ..Default::default()
            },
        );
        let accounting = TrafficAccountingSummary {
            as_of_unix,
            daily_history: vec![DailyTrafficBucket {
                day_epoch: dec18_epoch,
                date: "2026-12-18".into(),
                split: TrafficSplitBytes {
                    proxy_up: 2 * GIB,
                    proxy_down: 8 * GIB,
                    direct_up: 0,
                    direct_down: 0,
                },
            }],
            subscription_usages: usages,
            ..Default::default()
        };
        let cfg = StatsUsageConfig {
            quota_bytes: Some(100 * GIB),
            reset_day: 1,
            auto_parse_multiplier: true,
            ..Default::default()
        };
        let view = resolve_usage_view(None, &cfg, None, Some(&accounting), None);
        assert_eq!(view.raw_proxy_bytes, 10 * GIB);
        assert_eq!(
            view.weighted_proxy_bytes, 0,
            "0x free node traffic must stay 0 weighted bytes even when unscoped"
        );
        assert_eq!(view.used_bytes, 0);
    }
}
