//! Pure domain model for the Stats page: split-routing analytics (90-day local retention)
//! and subscription quota usage estimation, built directly on `traffic_stats`, `subscription_usage`,
//! and `traffic_ledger` (PR #35 + PR #36).

use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, LazyLock};

use serde::{Deserialize, Serialize};

use crate::api::{ConnectionEntry, ConnectionsSnapshot};
use crate::app_state::{ToastLevel, ToastNotice, TodayRuleHitItem, top_five};
use crate::format::{country_badge, format_bytes_parts, format_relative_unix_opt, write_bytes};
use crate::settings::{AppSettings, SubscriptionKind, SubscriptionMeta};
use crate::subscription_usage::{BillingCycle, BillingOffset};
use crate::traffic_ledger::{
    DailyWeightedBytes, LedgerCalibrationSource, SubscriptionUsageConfig, SubscriptionUsageSummary,
    TrafficAccountingSummary, TrafficRoute,
};
use crate::traffic_stats::{
    CivilDate, NodeMultiplier, TrafficCategory, chain_leaf, classify_chains, cycle_key, digits,
    parse_node_multiplier,
};

/// Local split-routing history retention horizon in days.
pub const STATS_RETENTION_DAYS: u16 = StatsRange::Days90.day_span() as u16;

/// Default quota warning / critical alert thresholds (percentage of cycle quota).
pub const USAGE_ALERT_THRESHOLDS: [u8; 3] = [80, 90, 100];

crate::types::named_options! {
    /// Top-level tab inside `Page::Stats`.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
    pub enum StatsTab (label -> &'static str) {
        #[default]
        Split => "分流",
        Usage => "订阅用量",
    }
}

crate::types::named_options! {
    /// Split-routing statistics within the local retention period.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
    pub enum StatsRange (label, slug) {
        Today => ("今天", "today"),
        #[default] Days7 => ("7 天", "7d"),
        Days30 => ("30 天", "30d"),
        Days90 => ("90 天", "90d"),
    }
}

impl StatsRange {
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
        const MAX_DAILY_BARS: usize = 8;
        if self.day_span() <= MAX_DAILY_BARS as u64
            || self.history(accounting).nth(MAX_DAILY_BARS).is_none()
        {
            return 1;
        }
        self.day_span() / 6
    }

    fn history(
        self,
        accounting: &TrafficAccountingSummary,
    ) -> impl Iterator<Item = &crate::DailyTrafficBucket> {
        let window = self.window(accounting);
        accounting
            .daily_history
            .iter()
            .filter(move |day| window.contains(&day.day_epoch))
    }
}

crate::types::named_options! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
    pub enum StatsRankDimension (label, slug) {
        #[default] App => ("应用", "app"),
        Domain => ("域名", "domain"),
        Rule => ("规则", "rule"),
        Node => ("节点", "node"),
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

impl SplitRankItem {
    #[must_use]
    pub fn route(&self) -> TrafficRoute {
        let empty = self.proxy_bytes == 0 && self.direct_bytes == 0;
        let matches = |badge: &str, label: &str| {
            self.badge.eq_ignore_ascii_case(badge)
                || self.subtitle.eq_ignore_ascii_case(label)
                || self.name.eq_ignore_ascii_case(label)
        };
        if (empty && self.blocked_count > 0) || matches("RJ", "REJECT") {
            TrafficRoute::Reject
        } else if self.direct_bytes > self.proxy_bytes || (empty && matches("CN", "DIRECT")) {
            TrafficRoute::Direct
        } else {
            TrafficRoute::Proxy
        }
    }
}

fn percentage(value: u64, total: u64) -> f64 {
    if total == 0 {
        0.0
    } else {
        value as f64 / total as f64 * 100.0
    }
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
        self.share_denominator() == 0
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
        percentage(self.proxy_bytes, self.share_denominator())
    }

    #[must_use]
    pub fn direct_share_pct(&self) -> f64 {
        percentage(self.direct_bytes, self.share_denominator())
    }

    #[must_use]
    pub fn unclassified_share_pct(&self) -> f64 {
        percentage(self.unclassified_bytes, self.share_denominator())
    }

    /// Percentage of the current snapshot with a reject route.
    #[must_use]
    pub fn blocked_ratio_pct(&self) -> f64 {
        percentage(self.blocked_connections, self.new_connections)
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
    split_for_dimensions(range, accounting, connections, &StatsRankDimension::ALL)
}

pub(crate) fn split_for_dimensions<'a>(
    range: StatsRange,
    accounting: &TrafficAccountingSummary,
    connections: &'a ConnectionsSnapshot,
    dimensions: &[StatsRankDimension],
) -> SplitPeriodData {
    use StatsRankDimension::*;
    let split = match range {
        StatsRange::Today => accounting.today,
        StatsRange::Days7 => accounting.last_7d,
        StatsRange::Days30 => accounting.last_30d,
        StatsRange::Days90 => accounting.last_90d,
    };

    let window = range.window(accounting);
    let unclassified_bytes = accounting
        .unclassified_by_day
        .iter()
        .filter(|(day, _)| window.contains(day))
        .fold(0u64, |total, (_, bytes)| total.saturating_add(*bytes));

    let [app, domain, rule, node] = [App, Domain, Rule, Node].map(|dim| dimensions.contains(&dim));
    let mut apps = HashMap::new();
    let mut domains = HashMap::new();
    let mut rules = HashMap::new();
    let mut nodes = HashMap::new();
    let mut blocked_connections = 0;
    let mut rule_key = String::new();
    for conn in &connections.connections {
        let (category, leaf) = chain_leaf(&conn.chains);
        blocked_connections += u64::from(category == TrafficCategory::Reject);
        let record = |table: &mut LiveRanks<'a, &'a str>, key: &'a str| {
            let (_, rank) = table
                .entry(key)
                .or_insert_with(|| (conn, LiveRank::default()));
            rank.add(conn, category);
        };
        if app {
            record(&mut apps, conn.metadata.display_process());
        }
        if domain {
            record(&mut domains, conn.metadata.display_host());
        }
        if node {
            let name = match category {
                TrafficCategory::Proxy => leaf,
                TrafficCategory::Direct => "DIRECT",
                TrafficCategory::Reject => "REJECT",
                TrafficCategory::Unattributed => "未归类",
            };
            record(&mut nodes, name);
        }
        if rule {
            record_rule(&mut rules, &mut rule_key, conn, category);
        }
    }

    SplitPeriodData {
        total_bytes: split.total_bytes().saturating_add(unclassified_bytes),
        proxy_bytes: split.proxy_total(),
        direct_bytes: split.direct_total(),
        unclassified_bytes,
        new_connections: connections.connections.len() as u64,
        blocked_connections,
        buckets: build_buckets_from_daily_history(range, accounting, split),
        top_apps: finalize_ranks(apps, App),
        top_domains: finalize_ranks(domains, Domain),
        top_rules: finalize_ranks(rules, Rule),
        top_nodes: finalize_ranks(nodes, Node),
    }
}

type LiveRanks<'a, K> = HashMap<K, (&'a ConnectionEntry, LiveRank)>;

#[derive(Default)]
struct LiveRank {
    bytes: u64,
    connections: u64,
    proxy: (u64, u64),
    direct: (u64, u64),
    blocked_count: u64,
}

fn policy(conn: &ConnectionEntry) -> &str {
    conn.chains.last().map_or("DIRECT", String::as_str)
}

impl LiveRank {
    fn add(&mut self, conn: &ConnectionEntry, category: TrafficCategory) {
        let bytes = conn.upload.saturating_add(conn.download);
        self.bytes = self.bytes.saturating_add(bytes);
        self.connections += 1;
        let (sum, count) = match category {
            TrafficCategory::Proxy => &mut self.proxy,
            TrafficCategory::Direct => &mut self.direct,
            TrafficCategory::Reject => {
                self.blocked_count += 1;
                return;
            }
            TrafficCategory::Unattributed => return,
        };
        *sum = sum.saturating_add(bytes);
        *count += 1;
    }

    fn route(&self, policy: &str) -> TrafficRoute {
        if self.blocked_count > 0 && self.proxy.1 == 0 && self.direct.1 == 0 {
            TrafficRoute::Reject
        } else if self.direct > self.proxy
            || (self.direct == self.proxy && policy.eq_ignore_ascii_case("DIRECT"))
        {
            TrafficRoute::Direct
        } else if policy.eq_ignore_ascii_case("REJECT") {
            TrafficRoute::Reject
        } else {
            TrafficRoute::Proxy
        }
    }

    fn render(
        self,
        first: &ConnectionEntry,
        name: String,
        dimension: StatsRankDimension,
    ) -> SplitRankItem {
        let (category, leaf) = classify_chains(&first.chains);
        use TrafficCategory::*;
        let (badge, rule_badge, description, exit) = match category {
            Direct => ("CN", "CN", "直连", "直连出口"),
            Reject => ("RJ", "RJ", "规则拦截", "规则拦截"),
            Proxy => ("PX", "RL", "经代理", "代理节点"),
            Unattributed => ("UN", "RL", "未归类", "未归类流量"),
        };
        let (subtitle, badge) = match dimension {
            StatsRankDimension::App => {
                let initial = name.chars().next().unwrap_or('?').to_ascii_uppercase();
                let text =
                    leaf.map_or_else(|| description.to_owned(), |node| format!("经代理 · {node}"));
                (text, initial.to_string())
            }
            StatsRankDimension::Domain => {
                let label = first.display_rule();
                let text = if label.is_empty() {
                    "实时连接".into()
                } else {
                    format!("规则 · {label}")
                };
                (text, badge.into())
            }
            StatsRankDimension::Rule => (policy(first).into(), rule_badge.into()),
            StatsRankDimension::Node => (exit.into(), leaf.map_or(badge, country_badge).into()),
        };
        SplitRankItem {
            name,
            subtitle,
            badge,
            bytes: self.bytes,
            connections: self.connections,
            proxy_bytes: self.proxy.0,
            direct_bytes: self.direct.0,
            blocked_count: self.blocked_count,
        }
    }
}

fn record_rule<'a>(
    rules: &mut LiveRanks<'a, String>,
    key: &mut String,
    conn: &'a ConnectionEntry,
    category: TrafficCategory,
) {
    let name = match (conn.rule.as_str(), conn.rule_payload.as_str()) {
        ("", "") => "MATCH",
        (rule, "") => rule,
        (rule, payload) => {
            key.clear();
            key.push_str(rule);
            key.push(',');
            key.push_str(payload);
            key.as_str()
        }
    };
    let (_, rank) = match rules.get_mut(name) {
        Some(row) => row,
        None => rules
            .entry(name.to_owned())
            .or_insert_with(|| (conn, LiveRank::default())),
    };
    rank.add(conn, category);
}

pub(crate) fn today_rule_hits(
    connections: &ConnectionsSnapshot,
    fixture: Option<&SplitPeriodData>,
) -> Vec<TodayRuleHitItem> {
    let hit = |name: &str, policy: &str, connections, total, route| TodayRuleHitItem {
        rule_text: name.into(),
        policy: policy.into(),
        connections,
        pct: percentage(connections, total).round().min(100.0) as u8,
        route,
    };
    let score = |count, bytes, name| (Reverse(count), Reverse(bytes), name);
    if let Some(period) = fixture {
        let rows = period.top_rules.iter().filter(|r| r.connections != 0);
        let sum = rows
            .clone()
            .fold(0u64, |acc, r| acc.saturating_add(r.connections));
        let total = period.new_connections.max(sum);
        return top_five(rows, |r| score(r.connections, r.bytes, r.name.as_str()))
            .map(|r| hit(&r.name, &r.subtitle, r.connections, total, r.route()))
            .collect();
    }
    let mut rules = HashMap::new();
    let mut key = String::new();
    for conn in &connections.connections {
        record_rule(&mut rules, &mut key, conn, classify_chains(&conn.chains).0);
    }
    let total = connections.connections.len() as u64;
    top_five(&rules, |(name, (_, r))| {
        score(r.connections, r.bytes, name.as_str())
    })
    .map(|(name, (first, r))| {
        let policy = policy(first);
        hit(name, policy, r.connections, total, r.route(policy))
    })
    .collect()
}

pub(crate) fn top_six<K: Ord, V>(
    entries: impl IntoIterator<Item = (K, V)>,
    score: impl Fn(&V) -> (u64, u64),
) -> impl Iterator<Item = (K, V)> {
    const LIMIT: usize = 6;
    let entries = entries.into_iter();
    let mut rows = Vec::with_capacity(entries.size_hint().0.min(LIMIT));
    for (name, value) in entries {
        let rank = score(&value);
        let ahead = |(other, v): &(K, V)| (Reverse(score(v)), other) <= (Reverse(rank), &name);
        if rows.len() == LIMIT {
            if ahead(&rows[LIMIT - 1]) {
                continue;
            }
            rows.pop();
        }
        rows.insert(rows.partition_point(ahead), (name, value));
    }
    rows.into_iter()
}

fn finalize_ranks<K: Ord + Into<String>>(
    map: LiveRanks<'_, K>,
    dimension: StatsRankDimension,
) -> Vec<SplitRankItem> {
    top_six(map, |(_, r)| (r.bytes, r.connections))
        .map(|(name, (first, rank))| rank.render(first, name.into(), dimension))
        .collect()
}

fn build_buckets_from_daily_history(
    range: StatsRange,
    accounting: &TrafficAccountingSummary,
    fallback: crate::TrafficSplitBytes,
) -> Vec<SplitBucket> {
    let mut filtered = range.history(accounting).peekable();
    if filtered.peek().is_none() && !fallback.is_zero() {
        return vec![SplitBucket {
            label: range.label().into(),
            proxy_bytes: fallback.proxy_total(),
            direct_bytes: fallback.direct_total(),
        }];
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

    range
        .window(accounting)
        .step_by(days as usize)
        .map(|start| {
            let mut bar = SplitBucket {
                label: month_day(CivilDate::from_unix_days(start as i64)).into_owned(),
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

crate::types::named_options! {
    /// Provenance of a node's effective billing multiplier.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum MultiplierSource (label -> &'static str) {
        /// Reserved per-node manual override entry in `StatsUsageConfig::node_multiplier_overrides`.
        ManualOverride => "覆写",
        /// Automatically parsed from the node name via `traffic_stats::parse_node_multiplier`.
        AutoParsed => "自动",
        /// No explicit marker found in node name; defaulted to `1x`.
        Default => "默认",
        /// Automatic parsing master switch is off; forced to `1x`.
        Disabled => "已关闭",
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

/// Persisted per-subscription local quota estimation, billing reset day, node multiplier,
/// calibration, and per-cycle threshold alert config.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StatsUsageConfig {
    /// Configured monthly/cycle quota in bytes (`None` means unconfigured).
    pub quota_bytes: Option<u64>,
    /// Billing reset day of month (`1..=31`).
    pub reset_day: u8,
    #[serde(rename = "reset_offset_minutes")]
    pub reset_offset: BillingOffset,
    /// Master switch enabling automatic node multiplier parsing from node names.
    pub auto_parse_multiplier: bool,
    /// Reserved extension slot for future per-node manual multiplier overrides.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub node_multiplier_overrides: BTreeMap<String, NodeMultiplier>,
    /// Whether in-app Toast and card highlight alerts are enabled for quota thresholds.
    pub alerts_enabled: bool,
    pub system_notifications_enabled: bool,
    /// Sorted unique alert thresholds in percent (default `[80, 90, 100]`).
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
            && let Some(cal) = &mut config.calibration
            && cal.anchored_at_unix > 0
        {
            cal.cycle_key = self
                .reset_offset
                .cycle_key(cal.anchored_at_unix.min(as_of), self.reset_day);
        }
        Ok(())
    }
}

pub(crate) static DEFAULT_USAGE: LazyLock<StatsUsageConfig> =
    LazyLock::new(StatsUsageConfig::default);

impl Default for StatsUsageConfig {
    fn default() -> Self {
        Self {
            quota_bytes: None,
            reset_day: 1,
            reset_offset: BillingOffset::default(),
            auto_parse_multiplier: true,
            node_multiplier_overrides: BTreeMap::new(),
            alerts_enabled: true,
            system_notifications_enabled: false,
            alert_thresholds_pct: USAGE_ALERT_THRESHOLDS.to_vec(),
            calibration: None,
            fired_alerts_by_cycle: BTreeMap::new(),
        }
    }
}

impl StatsUsageConfig {
    pub(crate) fn clock(&self) -> (u8, BillingOffset) {
        (self.reset_day.clamp(1, 31), self.reset_offset)
    }

    /// Returns true if the config contains only defaults and can be omitted from `settings.json`.
    #[must_use]
    pub fn is_default_empty(&self) -> bool {
        self == &*DEFAULT_USAGE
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

crate::types::named_options! {
    /// Three mutually exclusive source states for the Subscription Usage view.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum UsageSourceState (label -> &'static str) {
        /// Official provider `subscription-userinfo` headers (`used_bytes` + `total_bytes`).
        ProviderData => "机场数据",
        /// Local estimation configured with a user-provided cycle quota (`quota_bytes`).
        LocalEstimate => "本地估算",
        /// Neither provider quota data nor local estimation quota is configured.
        Unconfigured => "未设置",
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
    pub node_name: Arc<str>,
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
    pub node_raw_bytes: Vec<(Arc<str>, u64)>,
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
    pub cycle_start_label: Cow<'static, str>,
    pub anchor_date_label: Option<Cow<'static, str>>,
    pub today_date_label: Cow<'static, str>,
    pub cycle_end_label: Cow<'static, str>,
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
        use UsageOutlook::*;
        let quota = self.quota_bytes.filter(|&q| q > 0)?;
        let used = u128::from(self.used_bytes);
        let remaining = u128::from(self.days_remaining);
        let available =
            u128::from(quota.saturating_sub(self.used_bytes)) * u128::from(self.elapsed_days);
        Some(match self.used_bytes.cmp(&quota) {
            std::cmp::Ordering::Greater => OverQuota,
            std::cmp::Ordering::Equal => Exhausted,
            _ if self.elapsed_days == 0 || self.cycle_key.is_empty() => return None,
            _ if remaining == 0 => LastDay,
            _ if self.elapsed_days == 1 => ResetToday,
            _ if !self.has_usage_history || used == 0 => InsufficientHistory,
            _ if available >= used * remaining => EnoughUntilReset,
            _ if available < used => LessThanOneDay,
            _ => {
                let days = (available + used / 2) / used;
                if days == remaining {
                    JustShortOfReset
                } else {
                    RunsOutIn(days as u16)
                }
            }
        })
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
        match self.source_state {
            UsageSourceState::Unconfigured => self.source_state.label(),
            _ if self.is_manual_calibrated() => "手动校准",
            _ if self.is_sync_degraded() => "同步失败 · 本地估算",
            state => state.label(),
        }
    }
}

/// Aggregates per-leaf-node raw proxy byte totals from an active [`ConnectionsSnapshot`].
#[must_use]
pub fn aggregate_connection_node_bytes(connections: &ConnectionsSnapshot) -> Vec<(String, u64)> {
    aggregate_nodes(connections)
}

pub(crate) fn aggregate_nodes<'a, S: From<&'a str>>(
    connections: &'a ConnectionsSnapshot,
) -> Vec<(S, u64)> {
    let mut by_node = BTreeMap::<_, u64>::new();
    for c in &connections.connections {
        if let (_, Some(node)) = classify_chains(&c.chains) {
            let bytes = c.upload.saturating_add(c.download);
            let entry = by_node.entry(node).or_insert(0);
            *entry = entry.saturating_add(bytes);
        }
    }
    by_node
        .into_iter()
        .map(|(name, bytes)| (S::from(name), bytes))
        .collect()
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
    let conn_nodes = connections
        .filter(|_| telemetry.is_none_or(|t| t.node_raw_bytes.is_empty()))
        .map(aggregate_nodes);
    resolve_usage_view_with_totals(sub, cfg, telemetry, accounting, conn_nodes.as_deref(), None)
}

const MAX_MONTH_DAYS: usize = 31;

fn accumulate_days(days: &mut [u64], start: i64, buckets: impl Iterator<Item = (u64, u64)>) {
    for (epoch, bytes) in buckets {
        let i = epoch.wrapping_sub(start as u64);
        if let Ok(i) = usize::try_from(i)
            && epoch <= i64::MAX as u64
            && let Some(slot) = days.get_mut(i)
        {
            *slot = slot.saturating_add(bytes);
        }
    }
}

#[derive(Default)]
struct UsagePeriod<'a> {
    key: String,
    days: u16,
    elapsed: u16,
    calendar: Option<(BillingCycle, CivilDate)>,
    raw: &'a [u64],
    ledger: Option<&'a SubscriptionUsageSummary>,
    offset: BillingOffset,
    reset_day: u8,
    now: u64,
    scoped: bool,
    has_accounting: bool,
}

#[derive(Clone, Copy, Default)]
struct UsageAnchor<'a> {
    source: UsageAnchorSource,
    at: u64,
    baseline: u64,
    delta: u64,
    post_daily: Option<&'a [DailyWeightedBytes]>,
    saved_label: Option<&'a str>,
}

impl<'a> UsagePeriod<'a> {
    fn resolve(
        id: Option<&str>,
        cfg: &StatsUsageConfig,
        telemetry: Option<&'a UsageCycleTelemetry>,
        accounting: Option<&'a TrafficAccountingSummary>,
        daily: &'a mut [u64; MAX_MONTH_DAYS],
    ) -> Self {
        let scope = AppSettings::rule_scope_key(id);
        let ledger = accounting.and_then(|acc| {
            acc.subscription_usages.get(scope).or_else(|| {
                acc.active_subscription_usage
                    .as_ref()
                    .filter(|_| id.is_none_or(str::is_empty))
            })
        });
        let (reset_day, reset_offset) = match ledger {
            Some(ls) if cfg.is_default_empty() => ls.config.clock(None),
            _ => cfg.clock(),
        };
        let pending = ledger.is_some_and(|ls| {
            ls.config.reset_offset != reset_offset
                || ls.config.reset_day.is_some_and(|day| day != reset_day)
        });
        let accounting = accounting.filter(|_| !pending);
        let ledger = ledger.filter(|_| !pending);
        let now = accounting.map_or(0, |acc| acc.as_of_unix);
        let scoped = accounting.and_then(|acc| acc.subscription_daily_history.get(scope));

        let mut period = Self {
            days: 30,
            ledger,
            offset: reset_offset,
            reset_day,
            now,
            scoped: scoped.is_some(),
            has_accounting: accounting.is_some(),
            ..Default::default()
        };
        if now > 0 {
            let epoch = reset_offset.calendar_day(now);
            let today = CivilDate::from_unix_days(epoch);
            let cycle = BillingCycle::for_monthly_reset(today, reset_day);
            period.calendar = Some((cycle, today));
            period.key = cycle_key(cycle.start);
            let history = match accounting {
                Some(a) if a.subscription_daily_history.is_empty() => &a.daily_history[..],
                _ => scoped.map_or(&[][..], Vec::as_slice),
            };
            let start = cycle.start.to_unix_days();
            period.days = (cycle.end.to_unix_days() - start) as u16;
            period.elapsed = (epoch - start + 1) as u16;
            let raw = &mut daily[..usize::from(period.elapsed)];
            let buckets = history.iter().map(|b| (b.day_epoch, b.split.proxy_total()));
            accumulate_days(raw, start, buckets);
            let mut total = 0u64;
            for slot in &mut *raw {
                total = total.saturating_add(*slot);
                *slot = total;
            }
            period.raw = raw;
        } else if let Some(tel) = telemetry {
            period.key.clone_from(&tel.cycle_key);
            period.days = tel.cycle_days.max(1);
            period.elapsed = tel.elapsed_days.clamp(1, period.days);
            period.raw = &tel.daily_cumulative_raw_bytes;
        }
        period
    }

    fn calibration(
        &self,
        cfg: &'a StatsUsageConfig,
        weighted: u64,
        state: UsageSourceState,
    ) -> Option<UsageAnchor<'a>> {
        let ledger = self
            .ledger
            .filter(|ls| {
                let cal = &ls.calibration;
                cal.calibrated_at_unix > 0
                    && (ls.calibration_in_current_cycle
                        || (ls.current_cycle_key.is_none()
                            && cal.cycle_key.as_ref().is_none_or(|k| k == &self.key)))
            })
            .map(|ls| &ls.calibration);
        if let Some(cal) = &cfg.calibration
            && ledger.is_none_or(|l| cal.anchored_at_unix > l.calibrated_at_unix)
            && match self.calendar {
                Some((cycle, _)) if cal.anchored_at_unix > 0 => {
                    cycle.contains_unix(self.offset, cal.anchored_at_unix.min(self.now))
                }
                _ => cal.cycle_key == self.key,
            }
        {
            return Some(UsageAnchor {
                source: UsageAnchorSource::ManualCalibration,
                at: cal.anchored_at_unix,
                baseline: cal.calibrated_used_bytes,
                delta: weighted.saturating_sub(cal.baseline_weighted_bytes),
                saved_label: (!cal.updated_label.trim().is_empty()).then_some(&cal.updated_label),
                post_daily: None,
            });
        }
        let cal = ledger?;
        let source = match cal.source {
            LedgerCalibrationSource::Manual => UsageAnchorSource::ManualCalibration,
            LedgerCalibrationSource::ProviderHeader => UsageAnchorSource::ProviderSync,
            LedgerCalibrationSource::None => match state {
                UsageSourceState::ProviderData => UsageAnchorSource::ProviderSync,
                UsageSourceState::LocalEstimate => UsageAnchorSource::ManualCalibration,
                UsageSourceState::Unconfigured => UsageAnchorSource::None,
            },
        };
        Some(UsageAnchor {
            source,
            at: cal.calibrated_at_unix,
            baseline: cal.baseline_used_bytes,
            delta: cal.delta_since_calibration_bytes,
            post_daily: Some(&cal.post_calibration_daily_weighted),
            saved_label: None,
        })
    }

    fn has_history(&self) -> bool {
        let days = self.raw.iter().take(usize::from(self.elapsed));
        let mut totals = days.filter(|&&total| total > 0);
        totals
            .next()
            .is_some_and(|first| totals.any(|total| total > first))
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
    let fallback = fallback_node_raw_bytes
        .filter(|_| telemetry.is_none_or(|t| t.node_raw_bytes.is_empty()))
        .map(|nodes| {
            nodes
                .iter()
                .map(|(name, bytes)| (Arc::from(name.as_str()), *bytes))
                .collect::<Vec<_>>()
        });
    resolve_usage_view_with_totals(sub, cfg, telemetry, accounting, fallback.as_deref(), None)
}

pub(crate) fn resolve_usage_view_with_totals(
    sub: Option<&SubscriptionMeta>,
    cfg: &StatsUsageConfig,
    telemetry: Option<&UsageCycleTelemetry>,
    accounting: Option<&TrafficAccountingSummary>,
    fallback_node_raw_bytes: Option<&[(Arc<str>, u64)]>,
    released_totals: Option<(u64, u64)>,
) -> ResolvedUsageView {
    let id = sub.map(|s| s.id.as_str());
    let mut daily = [0; MAX_MONTH_DAYS];
    let period = UsagePeriod::resolve(id, cfg, telemetry, accounting, &mut daily);
    let (nodes, node_breakdown_scope) = match (telemetry, fallback_node_raw_bytes) {
        (Some(t), _) if !t.node_raw_bytes.is_empty() => (
            t.node_raw_bytes.as_slice(),
            UsageNodeBreakdownScope::BillingCycle,
        ),
        (_, Some(nodes)) => (nodes, UsageNodeBreakdownScope::ActiveConnections),
        _ if period.has_accounting => (&[][..], UsageNodeBreakdownScope::ActiveConnections),
        _ => (&[][..], UsageNodeBreakdownScope::None),
    };
    let (mut node_raw, mut node_weighted) = released_totals
        .filter(|_| nodes.is_empty())
        .unwrap_or_default();
    let mut node_breakdown = Vec::with_capacity(nodes.len());
    for (name, raw_bytes) in nodes {
        let (multiplier, source) = resolve_node_multiplier(name, cfg);
        let weighted_bytes = multiplier.apply_bytes(*raw_bytes);
        node_raw = node_raw.saturating_add(*raw_bytes);
        node_weighted = node_weighted.saturating_add(weighted_bytes);
        node_breakdown.push(UsageNodeBreakdownRow {
            node_name: Arc::clone(name),
            raw_bytes: *raw_bytes,
            multiplier,
            source,
            weighted_bytes,
        });
    }
    node_breakdown.sort_by_key(|row| Reverse(row.weighted_bytes));
    let live = period
        .calendar
        .and(period.raw.last().copied())
        .unwrap_or_default();
    let billed = period.ledger.map(|ls| ls.cycle_weighted_proxy_bytes);
    let (raw_proxy_bytes, weighted_proxy_bytes) = if period.scoped {
        (live, billed.unwrap_or_default())
    } else {
        let weighted = match billed {
            Some(bytes) => bytes.max(node_weighted),
            None if node_raw > 0 => node_weighted.saturating_add(live.saturating_sub(node_raw)),
            None => live,
        };
        (node_raw.max(live), weighted)
    };

    let sync_error = sub
        .and_then(|s| s.usage_sync_error.as_ref())
        .filter(|e| !e.trim().is_empty())
        .cloned();
    let synced = sub.and_then(|s| s.userinfo_synced_at_unix);
    let provider_used = sub.and_then(|s| match period.calendar {
        Some((cycle, _)) => cycle.provider_usage(period.offset, s),
        None => s.used_bytes,
    });
    let stale = provider_used.is_none() && sub.is_some_and(|s| s.used_bytes.is_some());
    let provider_quota = sub.and_then(|s| s.total_bytes).filter(|&q| q > 0);
    let trusted = provider_used.is_some() && provider_quota.is_some() && sync_error.is_none();
    let quota_bytes = if trusted {
        provider_quota
    } else {
        cfg.quota_bytes
            .or_else(|| period.ledger.and_then(|ls| ls.config.quota_bytes))
            .filter(|&q| q > 0)
            .or(provider_quota)
    };
    let source_state = match quota_bytes {
        None => UsageSourceState::Unconfigured,
        Some(_) if trusted => UsageSourceState::ProviderData,
        Some(_) => UsageSourceState::LocalEstimate,
    };
    let at = synced.unwrap_or_default();
    let calibration = period.calibration(cfg, weighted_proxy_bytes, source_state);
    let anchor = calibration.filter(|a| !trusted || a.at >= at).or_else(|| {
        let baseline =
            provider_used.filter(|_| trusted || (sync_error.is_some() && quota_bytes.is_some()))?;
        Some(UsageAnchor {
            source: UsageAnchorSource::ProviderSync,
            at,
            baseline,
            ..Default::default()
        })
    });
    let used_bytes = anchor.map_or(weighted_proxy_bytes, |a| a.baseline.saturating_add(a.delta));
    let anchor_updated_label = anchor.and_then(|a| match (period.now, a.at) {
        (0, _) | (_, 0) => a.saved_label.map(str::to_owned),
        (now, at) => format_relative_unix_opt(at, now).or_else(|| {
            synced
                .filter(|_| trusted)
                .and_then(|ts| format_relative_unix_opt(ts, now))
        }),
    });
    let calibration_label = calibration_label(
        anchor,
        source_state,
        anchor_updated_label.as_deref(),
        sync_error.is_some(),
        stale,
    );
    let curve_anchor = anchor.filter(|a| match a.source {
        UsageAnchorSource::ProviderSync => a.at > 0 || telemetry.is_none() || period.raw.is_empty(),
        UsageAnchorSource::ManualCalibration => true,
        UsageAnchorSource::None => false,
    });
    let curve = period.curve(curve_anchor, used_bytes);
    let (days, elapsed) = (period.days, period.elapsed);
    let avg = used_bytes as f64 / f64::from(elapsed.max(1));
    let projected_end_bytes = if elapsed == 0 || elapsed == days {
        used_bytes
    } else {
        (avg * f64::from(days)).round().max(used_bytes as f64) as u64
    };

    ResolvedUsageView {
        source_state,
        subscription_id: id.unwrap_or_default().to_owned(),
        subscription_name: sub.map_or_else(|| "默认配置".into(), |s| s.name.clone()),
        expire_date: sub.and_then(|s| s.expire_date.clone()),
        has_usage_history: period.has_history(),
        cycle_key: period.key,
        cycle_days: days,
        elapsed_days: elapsed,
        days_remaining: days - elapsed,
        reset_day: period.reset_day,
        reset_offset: period.offset,
        used_bytes,
        quota_bytes,
        remaining_bytes: quota_bytes.map(|q| q.saturating_sub(used_bytes)),
        usage_pct: quota_bytes.map(|q| percentage(used_bytes, q)),
        cycle_daily_avg_bytes: if elapsed == 0 { 0 } else { avg.round() as u64 },
        projected_end_bytes,
        projected_overage_bytes: quota_bytes.map_or(0, |q| projected_end_bytes.saturating_sub(q)),
        curve,
        raw_proxy_bytes,
        weighted_proxy_bytes,
        calibration_label,
        auto_parse_multiplier: cfg.auto_parse_multiplier,
        node_breakdown,
        node_breakdown_scope,
        alert_level: compute_alert_level(used_bytes, quota_bytes, cfg),
        sync_error,
        can_remote_sync: sub.is_some_and(|s| s.kind == SubscriptionKind::Remote),
        anchor_baseline_bytes: anchor.map(|a| a.baseline),
        anchor_source: anchor.map(|a| a.source).unwrap_or_default(),
        anchor_updated_at_unix: anchor.map(|a| a.at).filter(|&at| at > 0),
        anchor_updated_label,
        post_anchor_delta_bytes: anchor.map_or(0, |a| a.delta),
    }
}

fn calibration_label(
    anchor: Option<UsageAnchor<'_>>,
    state: UsageSourceState,
    time: Option<&str>,
    failed: bool,
    stale: bool,
) -> Option<String> {
    let Some(a) = anchor.filter(|a| a.source != UsageAnchorSource::None) else {
        return if failed {
            Some("远端同步失败 · 按本周期本地代理流量估算".into())
        } else if stale {
            Some("已进入新计费周期，按本周期本地代理流量估算".into())
        } else {
            None
        };
    };
    let provider =
        a.source == UsageAnchorSource::ProviderSync && state == UsageSourceState::ProviderData;

    let manual = a.source == UsageAnchorSource::ManualCalibration;
    let mut label = String::with_capacity(100 + time.map_or(0, str::len));
    label.push_str(match (manual, provider, a.delta) {
        (true, _, _) => "手动校准已生效",
        (_, false, _) => "沿用上次机场基准",
        (_, _, 0) => "已同步机场基准",
        _ => "机场基准",
    });
    if let Some(t) = time {
        label.push('（');
        label.push_str(t);
        label.push_str(if provider { "同步）" } else { "）" });
    }
    label.push_str(if manual { " · 基准 " } else { " " });
    write_bytes(&mut label, a.baseline);
    label.push_str(match (manual, provider, a.delta) {
        (true, _, 0) => "，校准后新增 0 B",
        (_, true, 0) => "，新代理流量将实时叠加",
        (_, _, 0) => "，等待新代理流量累计",
        (true, _, _) => " + 校准后新增 ",
        (_, true, _) => " + 同步后新增 ",
        _ => " + 本地新增 ",
    });
    if a.delta != 0 {
        write_bytes(&mut label, a.delta);
    }
    Some(label)
}

fn month_day(date: CivilDate) -> Cow<'static, str> {
    static LABELS: [[u8; 5]; 12 * 31] = {
        let mut labels = [[0; 5]; 12 * 31];
        let mut i = 0;
        while i < labels.len() {
            let [m, n] = digits((i / 31 + 1) as u8);
            let [d, e] = digits((i % 31 + 1) as u8);
            labels[i] = [m, n, b'/', d, e];
            i += 1;
        }
        labels
    };
    let slot = usize::from(date.month - 1) * 31 + usize::from(date.day - 1);
    Cow::Borrowed(std::str::from_utf8(&LABELS[slot]).unwrap_or_default())
}

impl UsagePeriod<'_> {
    fn curve(&self, anchor: Option<UsageAnchor<'_>>, used: u64) -> UsageCurveSeries {
        let len = usize::from(self.elapsed).max(1);
        let today = len - 1;
        let anchor_day_index = anchor.map(|a| match self.calendar {
            Some((cycle, _)) if a.at > 0 => {
                let epoch = self.offset.calendar_day(a.at);
                (epoch - cycle.start.to_unix_days()).clamp(0, today as i64) as usize
            }
            _ => today,
        });
        let daily = self
            .ledger
            .map_or(&[][..], |ls| ls.cycle_daily_weighted_bytes.as_slice());
        let direct = self.calendar.is_some() && anchor.is_none() && daily.is_empty();
        let points = if direct {
            self.raw.iter().map(|&v| Some(used.min(v))).collect()
        } else {
            vec![Some(0); len]
        };
        let mut series = UsageCurveSeries {
            points,
            anchor_day_index,
            anchor_baseline_bytes: anchor.map(|a| a.baseline),
            ..Default::default()
        };
        if let Some((cycle, date)) = self.calendar {
            series.cycle_start_label = month_day(cycle.start);
            series.cycle_end_label = month_day(cycle.end);
            series.today_date_label = month_day(date);
            series.anchor_date_label =
                anchor_day_index.map(|i| month_day(cycle.start.add_days(i as i64)));
        }
        let idx = anchor_day_index.unwrap_or_default();
        series.points[..idx].fill(None);
        series.points[today] = Some(used);
        if direct || used == 0 || idx == today {
            return series;
        }
        if let Some((cycle, _)) = self.calendar {
            let mut bytes = [0; MAX_MONTH_DAYS];
            let start = cycle.start.to_unix_days();
            let base = series.anchor_baseline_bytes.unwrap_or_default();
            let delta = used.saturating_sub(base);
            // Legacy post-calibration records can contain only a suffix of the days.
            let post = anchor
                .and_then(|a| a.post_daily)
                .filter(|days| weighted_sum(days.iter()) == delta);
            let days = post.unwrap_or(daily);
            let buckets = days.iter().map(|d| (d.day_epoch, d.weighted_bytes));
            accumulate_days(&mut bytes, start, buckets);
            // Weighted ledger lookups saturate at 1970-01-01.
            if start < 0 {
                let epoch = (-start) as usize;
                let first = bytes[epoch];
                bytes[..epoch].fill(first);
            }
            if anchor.is_some() && post.is_none() {
                let day = (start + idx as i64).max(0) as u64;
                let later = weighted_sum(days.iter().filter(|d| d.day_epoch > day));
                bytes[idx] = bytes[idx].min(delta.saturating_sub(later));
            }
            let mut total = base;
            for (point, &add) in series.points[idx..today].iter_mut().zip(&bytes[idx..]) {
                total = total.saturating_add(add);
                *point = Some(total.min(used));
            }
        } else if self.raw.last().is_some_and(|&n| n > 0) {
            let mut prev = 0;
            for (i, point) in series.points[..today].iter_mut().enumerate() {
                prev = self.raw.get(i).copied().unwrap_or(prev).max(prev).min(used);
                *point = Some(prev);
            }
        }
        series
    }
}

fn weighted_sum<'a>(days: impl Iterator<Item = &'a DailyWeightedBytes>) -> u64 {
    days.fold(0u64, |acc, day| acc.saturating_add(day.weighted_bytes))
}

fn crossed_thresholds(used: u64, quota: u64, thresholds: &[u8]) -> impl Iterator<Item = u8> {
    thresholds.iter().copied().filter(move |&t| {
        (1..=100).contains(&t) && u128::from(used) * 100 >= u128::from(quota) * u128::from(t)
    })
}

fn compute_alert_level(used: u64, quota: Option<u64>, cfg: &StatsUsageConfig) -> UsageAlertLevel {
    let highest = quota
        .filter(|&q| cfg.alerts_enabled && q > 0)
        .and_then(|q| crossed_thresholds(used, q, &cfg.alert_thresholds_pct).max());
    match highest {
        Some(100) => UsageAlertLevel::Critical { threshold_pct: 100 },
        Some(threshold_pct) => UsageAlertLevel::Warning { threshold_pct },
        None => UsageAlertLevel::None,
    }
}

/// Evaluates whether crossing a quota threshold should emit a new in-app Toast notification.
///
/// Enforces strict deduplication: each threshold in `cfg.alert_thresholds_pct` fires **at most
/// once per `cycle_key`**. Crossing multiple thresholds in a single jump marks all of them as
/// fired and emits one Toast for the highest crossed threshold.
pub fn evaluate_usage_alert(
    name: &str,
    cycle: &str,
    used: u64,
    limit: Option<u64>,
    cfg: &mut StatsUsageConfig,
) -> Option<ToastNotice> {
    evaluate_usage_alert_at(name, cycle, used, limit, cfg, 0)
}

pub fn evaluate_usage_alert_at(
    name: &str,
    cycle: &str,
    used: u64,
    limit: Option<u64>,
    cfg: &mut StatsUsageConfig,
    now: u64,
) -> Option<ToastNotice> {
    take_usage_alert(name, cycle, used, limit, cfg, now).map(|(_, notice)| notice)
}

fn take_usage_alert(
    name: &str,
    cycle: &str,
    used: u64,
    limit: Option<u64>,
    cfg: &mut StatsUsageConfig,
    now: u64,
) -> Option<(u8, ToastNotice)> {
    if !cfg.alerts_enabled || cycle.is_empty() {
        return None;
    }
    let quota = limit.filter(|&q| q > 0)?;
    let history = &mut cfg.fired_alerts_by_cycle;
    // At midnight another selectable offset may still map to the adjacent cycle.
    if !history.is_empty() {
        let adjacent = (now > 0).then(|| {
            [-720, 840].map(|offset| BillingOffset::from(offset).cycle_key(now, cfg.reset_day))
        });
        history.retain(|k, v| {
            !v.is_empty() && (k == cycle || adjacent.as_ref().is_some_and(|keys| keys.contains(k)))
        });
    }
    let mut crossed = crossed_thresholds(used, quota, &cfg.alert_thresholds_pct).peekable();
    crossed.peek()?;
    let fired = match history.get_mut(cycle) {
        Some(fired) => fired,
        None => history.entry(cycle.to_owned()).or_default(),
    };
    let old_len = fired.len();
    for threshold in crossed {
        if !fired.contains(&threshold) {
            fired.push(threshold);
        }
    }
    let highest = *fired[old_len..].iter().max()?;
    fired.sort_unstable();
    fired.dedup();

    let (level, title) = if highest >= 100 && used > quota {
        (ToastLevel::Error, format!("{name} 已超出本周期套餐上限"))
    } else {
        (
            ToastLevel::Warning,
            format!("{name} 本周期用量已达 {highest}%"),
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
        Self {
            selected_subscription_id: Some("nebula".into()),
            split_by_range: BTreeMap::from([
                (StatsRange::Today, demo_split_today()),
                (StatsRange::Days7, demo_split_7d()),
                (StatsRange::Days30, demo_split_30d()),
                (StatsRange::Days90, demo_split_90d()),
            ]),
            usage_telemetry_by_sub: BTreeMap::from([
                ("nebula".into(), demo_usage_telemetry_nebula()),
                ("backup-local".into(), demo_usage_telemetry_backup()),
            ]),
            ..Default::default()
        }
    }
}

const GIB: u64 = 1_073_741_824;
const MIB: u64 = 1_048_576;

fn demo_period(
    unit: u64,
    samples: &[(&str, u64, u64)],
    unclassified: u64,
    new_connections: u64,
    blocked_connections: u64,
) -> SplitPeriodData {
    let buckets: Vec<_> = samples
        .iter()
        .map(|&(label, proxy, direct)| SplitBucket {
            label: label.into(),
            proxy_bytes: proxy * unit,
            direct_bytes: direct * unit,
        })
        .collect();
    let proxy_bytes: u64 = buckets.iter().map(|b| b.proxy_bytes).sum();
    let direct_bytes: u64 = buckets.iter().map(|b| b.direct_bytes).sum();
    let unclassified_bytes = unclassified * unit;
    SplitPeriodData {
        total_bytes: proxy_bytes + direct_bytes + unclassified_bytes,
        proxy_bytes,
        direct_bytes,
        unclassified_bytes,
        new_connections,
        blocked_connections,
        buckets,
        ..Default::default()
    }
}

type DemoLabel = (&'static str, &'static str, &'static str);
type DemoRank = (DemoLabel, [u64; 3], u64, u64);

fn demo_ranks<const UNIT: u64>(rows: &[DemoRank]) -> Vec<SplitRankItem> {
    rows.iter()
        .map(
            |&((name, subtitle, badge), [total, proxy, direct], connections, blocked_count)| {
                SplitRankItem {
                    name: name.into(),
                    subtitle: subtitle.into(),
                    badge: badge.into(),
                    bytes: total * UNIT,
                    proxy_bytes: proxy * UNIT,
                    direct_bytes: direct * UNIT,
                    connections,
                    blocked_count,
                }
            },
        )
        .collect()
}

const ARC: DemoLabel = ("Arc", "经代理 + 直连", "A");
const CURSOR: DemoLabel = ("Cursor", "经代理 · 东京 03", "C");
const DIRECT: DemoLabel = ("DIRECT", "直连出口", "CN");
const ANTHROPIC_RULE: DemoLabel = ("DOMAIN-SUFFIX,anthropic.com", "OpenAI", "DM");
const DISCORD: DemoLabel = ("Discord", "经代理 · 东京 03", "D");
const DOCKER: DemoLabel = ("Docker", "经代理 · 新加坡 01", "D");
const GEO_CN: DemoLabel = ("GEOIP,CN", "DIRECT", "CN");
const ADS: DemoLabel = ("GEOSITE,category-ads-all", "REJECT", "RJ");
const ABROAD: DemoLabel = ("GEOSITE,geolocation-!cn", "节点选择 · 东京 03", "GS");
const YOUTUBE: DemoLabel = ("GEOSITE,youtube", "流媒体", "YT");
const UNCLASSIFIED: DemoLabel = ("MATCH", "未归类 / 兜底", "MT");
const FALLBACK: DemoLabel = ("MATCH", "节点选择（兜底）", "MT");
const REJECT: DemoLabel = ("REJECT", "规则拦截", "RJ");
const WECHAT: DemoLabel = ("WeChat", "直连 · 中国大陆", "W");
const ANTHROPIC: DemoLabel = ("api.anthropic.com", "规则 · OpenAI / AI", "AI");
const CARGO: DemoLabel = ("cargo", "经代理 · 自动选择", "R");
const DOUBLECLICK: DemoLabel = ("doubleclick.net", "规则 · 广告拦截", "AD");
const GITHUB: DemoLabel = ("github.com", "规则 · 境外域名", "GH");
const GOOGLE_VIDEO: DemoLabel = ("googlevideo.com", "规则 · 流媒体", "YT");
const NPM: DemoLabel = ("registry.npmjs.org", "规则 · 开发镜像", "NP");
const BILIBILI: DemoLabel = ("www.bilibili.com", "规则 · 国内直连", "BL");
const TOKYO: DemoLabel = ("东京 03 · 1.5x", "VLESS · 38 ms", "JP");
const SINGAPORE: DemoLabel = ("新加坡 01 · 0.5x", "AnyTLS · 79 ms", "SG");
const LA: DemoLabel = ("洛杉矶 01", "Hysteria2 · 162 ms", "US");
const HONG_KONG: DemoLabel = ("香港 01 · 2x", "Shadowsocks · 62 ms", "HK");

fn demo_split_today() -> SplitPeriodData {
    SplitPeriodData {
        top_apps: demo_ranks::<MIB>(&[
            (CURSOR, [1_680, 1_620, 60], 642, 4),
            (ARC, [1_540, 1_090, 450], 1_120, 142),
            (WECHAT, [840, 40, 800], 412, 0),
            (DISCORD, [720, 720, 0], 286, 12),
            (CARGO, [490, 440, 50], 188, 0),
        ]),
        top_domains: demo_ranks::<MIB>(&[
            (ANTHROPIC, [1_140, 1_140, 0], 488, 0),
            (GITHUB, [890, 890, 0], 512, 0),
            (GOOGLE_VIDEO, [780, 780, 0], 210, 0),
            (BILIBILI, [620, 0, 620], 390, 0),
            (DOUBLECLICK, [18, 0, 0], 198, 198),
        ]),
        top_rules: demo_ranks::<MIB>(&[
            (ABROAD, [2_540, 2_540, 0], 1_310, 0),
            (GEO_CN, [1_510, 0, 1_510], 1_120, 0),
            (ANTHROPIC_RULE, [1_140, 1_140, 0], 488, 0),
            (FALLBACK, [285, 0, 0], 304, 0),
            (ADS, [18, 0, 0], 198, 198),
        ]),
        top_nodes: demo_ranks::<MIB>(&[
            (TOKYO, [2_460, 2_460, 0], 1_120, 0),
            (DIRECT, [1_785, 0, 1_785], 1_172, 0),
            (HONG_KONG, [1_180, 1_180, 0], 640, 0),
            (SINGAPORE, [610, 610, 0], 290, 0),
            (REJECT, [18, 0, 0], 198, 198),
        ]),
        ..demo_period(
            MIB,
            &[
                ("00:00", 210, 95),
                ("04:00", 120, 60),
                ("08:00", 640, 280),
                ("12:00", 1_120, 490),
                ("16:00", 1_480, 520),
                ("20:00", 960, 340),
            ],
            285,
            3_420,
            198,
        )
    }
}

fn demo_split_7d() -> SplitPeriodData {
    SplitPeriodData {
        top_apps: demo_ranks::<MIB>(&[
            (ARC, [16_820, 12_400, 4_420], 9_210, 892),
            (CURSOR, [11_640, 11_120, 520], 4_890, 28),
            (WECHAT, [6_920, 210, 6_710], 3_620, 0),
            (DISCORD, [5_410, 5_410, 0], 2_180, 64),
            (CARGO, [4_290, 3_910, 380], 1_410, 0),
            (DOCKER, [3_180, 3_180, 0], 980, 0),
        ]),
        top_domains: demo_ranks::<MIB>(&[
            (GOOGLE_VIDEO, [10_920, 10_920, 0], 1_840, 0),
            (ANTHROPIC, [8_640, 8_640, 0], 3_920, 0),
            (GITHUB, [7_180, 7_180, 0], 4_210, 0),
            (BILIBILI, [5_420, 0, 5_420], 2_890, 0),
            (NPM, [3_190, 2_690, 500], 1_640, 0),
            (DOUBLECLICK, [142, 0, 0], 1_284, 1_284),
        ]),
        top_rules: demo_ranks::<MIB>(&[
            (ABROAD, [21_480, 21_480, 0], 10_820, 0),
            (GEO_CN, [13_785, 0, 13_785], 8_410, 0),
            (ANTHROPIC_RULE, [8_640, 8_640, 0], 3_920, 0),
            (YOUTUBE, [6_550, 6_550, 0], 1_420, 0),
            (UNCLASSIFIED, [2_420, 0, 0], 626, 0),
            (ADS, [142, 0, 0], 1_284, 1_284),
        ]),
        top_nodes: demo_ranks::<MIB>(&[
            (TOKYO, [18_420, 18_420, 0], 8_420, 0),
            (DIRECT, [13_785, 0, 13_785], 7_946, 0),
            (HONG_KONG, [10_650, 10_650, 0], 4_910, 0),
            (SINGAPORE, [6_840, 6_840, 0], 2_610, 0),
            (LA, [3_760, 3_760, 0], 1_310, 0),
            (REJECT, [142, 0, 0], 1_284, 1_284),
        ]),
        ..demo_period(
            MIB,
            &[
                ("11/28", 5_100, 1_820),
                ("11/29", 4_350, 1_540),
                ("11/30", 6_240, 2_180),
                ("12/01", 5_820, 1_960),
                ("12/02", 7_150, 2_410),
                ("12/03", 6_480, 2_090),
                ("12/04", 4_530, 1_785),
            ],
            2_420,
            26_480,
            1_284,
        )
    }
}

fn demo_split_30d() -> SplitPeriodData {
    SplitPeriodData {
        top_apps: demo_ranks::<GIB>(&[
            (ARC, [68, 51, 17], 41_200, 4_120),
            (CURSOR, [46, 44, 2], 19_800, 120),
            (WECHAT, [29, 1, 28], 16_400, 0),
            (DISCORD, [21, 21, 0], 8_910, 240),
            (DOCKER, [16, 16, 0], 4_320, 0),
        ]),
        top_domains: demo_ranks::<MIB>(&[
            (GOOGLE_VIDEO, [44 * 1024, 44 * 1024, 0], 7_620, 0),
            (ANTHROPIC, [36 * 1024, 36 * 1024, 0], 16_400, 0),
            (GITHUB, [29 * 1024, 29 * 1024, 0], 18_120, 0),
            (BILIBILI, [24 * 1024, 0, 24 * 1024], 12_800, 0),
            (DOUBLECLICK, [620, 0, 0], 5_642, 5_642),
        ]),
        top_rules: demo_ranks::<MIB>(&[
            (ABROAD, [82 * 1024, 82 * 1024, 0], 46_200, 0),
            (GEO_CN, [51 * 1024, 0, 51 * 1024], 35_400, 0),
            (ANTHROPIC_RULE, [36 * 1024, 36 * 1024, 0], 16_400, 0),
            (UNCLASSIFIED, [9 * 1024, 0, 0], 3_198, 0),
            (ADS, [620, 0, 0], 5_642, 5_642),
        ]),
        top_nodes: demo_ranks::<GIB>(&[
            (TOKYO, [71, 71, 0], 36_400, 0),
            (DIRECT, [51, 0, 51], 35_400, 0),
            (HONG_KONG, [42, 42, 0], 19_200, 0),
            (SINGAPORE, [26, 26, 0], 11_400, 0),
            (LA, [12, 12, 0], 4_800, 0),
        ]),
        ..demo_period(
            GIB,
            &[
                ("11/05", 18, 6),
                ("11/10", 22, 7),
                ("11/15", 19, 8),
                ("11/20", 25, 9),
                ("11/25", 21, 7),
                ("11/30", 26, 8),
                ("12/04", 20, 6),
            ],
            9,
            112_840,
            5_642,
        )
    }
}

fn demo_split_90d() -> SplitPeriodData {
    SplitPeriodData {
        top_apps: demo_ranks::<GIB>(&[
            (ARC, [198, 148, 50], 124_000, 11_800),
            (CURSOR, [132, 126, 6], 58_400, 340),
            (WECHAT, [84, 3, 81], 49_200, 0),
            (DISCORD, [64, 64, 0], 26_100, 720),
            (DOCKER, [49, 49, 0], 13_900, 0),
        ]),
        top_domains: demo_ranks::<GIB>(&[
            (GOOGLE_VIDEO, [128, 128, 0], 22_400, 0),
            (ANTHROPIC, [104, 104, 0], 48_900, 0),
            (GITHUB, [86, 86, 0], 54_200, 0),
            (BILIBILI, [69, 0, 69], 38_100, 0),
            (DOUBLECLICK, [2, 0, 0], 16_920, 16_920),
        ]),
        top_rules: demo_ranks::<GIB>(&[
            (ABROAD, [236, 236, 0], 138_000, 0),
            (GEO_CN, [146, 0, 146], 104_000, 0),
            (ANTHROPIC_RULE, [104, 104, 0], 48_900, 0),
            (UNCLASSIFIED, [28, 0, 0], 9_400, 0),
            (ADS, [2, 0, 0], 16_920, 16_920),
        ]),
        top_nodes: demo_ranks::<GIB>(&[
            (TOKYO, [204, 204, 0], 108_000, 0),
            (DIRECT, [146, 0, 146], 104_000, 0),
            (HONG_KONG, [118, 118, 0], 56_000, 0),
            (SINGAPORE, [72, 72, 0], 34_000, 0),
            (LA, [36, 36, 0], 16_000, 0),
        ]),
        ..demo_period(
            GIB,
            &[
                ("09月下", 62, 21),
                ("10月上", 74, 24),
                ("10月下", 69, 26),
                ("11月上", 81, 28),
                ("11月下", 78, 25),
                ("12月初", 66, 22),
            ],
            28,
            334_920,
            16_920,
        )
    }
}
fn demo_usage_telemetry(daily: [u64; 18], nodes: [(&str, u64); 4]) -> UsageCycleTelemetry {
    UsageCycleTelemetry {
        cycle_key: "2026-12-01".into(),
        cycle_days: 30,
        elapsed_days: daily.len() as u16,
        daily_cumulative_raw_bytes: daily.into_iter().map(|g| g * GIB).collect(),
        node_raw_bytes: nodes
            .into_iter()
            .map(|(name, g)| (name.into(), g * GIB))
            .collect(),
    }
}

fn demo_usage_telemetry_nebula() -> UsageCycleTelemetry {
    demo_usage_telemetry(
        [
            3, 7, 11, 15, 19, 24, 28, 32, 36, 40, 44, 48, 52, 55, 59, 62, 65, 68,
        ],
        [
            (TOKYO.0, 26),
            (HONG_KONG.0, 11),
            (SINGAPORE.0, 14),
            (LA.0, 6),
        ],
    )
}

fn demo_usage_telemetry_backup() -> UsageCycleTelemetry {
    demo_usage_telemetry(
        [
            8, 17, 26, 35, 44, 54, 63, 72, 81, 91, 100, 109, 118, 127, 136, 145, 155, 164,
        ],
        [
            ("香港 IPLC · 2x", 38),
            (TOKYO.0, 42),
            (SINGAPORE.0, 28),
            (LA.0, 11),
        ],
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn live_rules_merge_display_keys_and_keep_the_first_policy_on_both_surfaces() {
        let mut connections = ConnectionsSnapshot::default();
        for (rule, payload, policy, upload) in [
            ("A,B", "C", "exit", u64::MAX),
            ("A", "B,C", "DIRECT", 6),
            ("A,B,C", "", "REJECT", 7),
            ("", "", "DNS", 1),
            ("MATCH", "", "REJECT", 5),
            ("", "payload", "PASS", 8),
        ] {
            connections.connections.push(ConnectionEntry {
                rule: rule.into(),
                rule_payload: payload.into(),
                chains: vec![policy.into()],
                upload,
                ..Default::default()
            });
        }
        let split = split_for_dimensions(
            StatsRange::Today,
            &Default::default(),
            &connections,
            &[StatsRankDimension::Rule],
        );
        assert_eq!(split.blocked_connections, 2);
        assert_eq!(split.top_rules.len(), 3);
        let first = &split.top_rules[0];
        assert_eq!(
            (first.name.as_str(), first.subtitle.as_str()),
            ("A,B,C", "exit")
        );
        assert_eq!(
            (first.bytes, first.direct_bytes, first.blocked_count),
            (u64::MAX, 6, 1)
        );
        assert_eq!(split.top_rules[1].name, ",payload");
        let hits = today_rule_hits(&connections, None);
        assert_eq!(hits.len(), 3);
        assert_eq!(
            (hits[0].policy.as_str(), hits[0].connections, hits[0].pct),
            ("exit", 3, 50)
        );
        assert_eq!(hits[1].rule_text, "MATCH");
        assert_eq!(hits[1].route, TrafficRoute::Reject);
        assert_eq!(hits[2].route, TrafficRoute::Direct);
        connections.connections = vec![ConnectionEntry {
            rule: "policy".into(),
            chains: vec!["exit".into(), "REJECT".into()],
            upload: 1,
            ..Default::default()
        }];
        let policy = today_rule_hits(&connections, None);
        assert_eq!(policy[0].route, TrafficRoute::Reject);
    }

    #[test]
    fn node_sources_preserve_empty_snapshots_and_never_mix_telemetry_and_fallback() {
        let cfg = StatsUsageConfig::default();
        let resolve = |snap: &ConnectionsSnapshot, telemetry: &UsageCycleTelemetry| {
            let nodes = aggregate_connection_node_bytes(snap);
            let live = resolve_usage_view(None, &cfg, Some(telemetry), None, Some(snap));
            let cached =
                resolve_usage_view_with_node_bytes(None, &cfg, Some(telemetry), None, Some(&nodes));
            assert_eq!(live, cached);
            (
                live.node_breakdown_scope,
                live.raw_proxy_bytes,
                live.weighted_proxy_bytes,
            )
        };
        use UsageNodeBreakdownScope::{ActiveConnections, BillingCycle};
        let mut snap = ConnectionsSnapshot::default();
        let mut telemetry = UsageCycleTelemetry::default();
        assert_eq!(resolve(&snap, &telemetry), (ActiveConnections, 0, 0));
        for (name, upload) in [
            ("A [0x]", u64::MAX),
            ("B [2x]", 9),
            ("B [2x]", 3),
            ("DIRECT", 50),
        ] {
            snap.connections.push(ConnectionEntry {
                chains: vec![name.into()],
                upload,
                ..Default::default()
            });
        }
        assert_eq!(
            resolve(&snap, &telemetry),
            (ActiveConnections, u64::MAX, 24)
        );
        telemetry.node_raw_bytes.push(("cycle [1.5x]".into(), 10));
        assert_eq!(resolve(&snap, &telemetry), (BillingCycle, 10, 15));
    }

    #[test]
    fn bounded_rank_selection_matches_full_order_for_every_cutoff_and_tie() {
        let mut entries = (0..83u64)
            .map(|id| {
                let bytes = if id % 11 == 0 { u64::MAX } else { id % 4 };
                (id, (bytes, id % 3))
            })
            .collect::<Vec<_>>();
        for rotation in 0..entries.len() {
            entries.rotate_left(1);
            for size in [0, 1, 5, 6, 7, 34, entries.len()] {
                let mut expected = entries[..size].to_vec();
                expected.sort_by_key(|&(id, score)| (Reverse(score), id));
                expected.truncate(6);
                let actual = top_six(entries[..size].iter().copied(), |&score| score);
                assert_eq!(
                    actual.collect::<Vec<_>>(),
                    expected,
                    "rotation {rotation}, size {size}"
                );
            }
        }
    }

    #[test]
    fn calendar_period_and_curve_agree_at_month_edges_and_saturated_epochs() {
        for now in [
            1,
            86_401,
            1_709_251_200,
            1_714_521_599,
            253_402_300_799,
            u64::MAX,
        ] {
            for minutes in [-720, -210, 0, 345, 840] {
                let zone = BillingOffset::from(minutes);
                for day in [0, 1, 28, 29, 30, 31, 255] {
                    let cycle = zone.cycle(now, day);
                    let today = zone.date(now);
                    let at = now.saturating_sub(3 * SECS_PER_DAY).max(1);
                    let cfg = StatsUsageConfig {
                        reset_day: day,
                        reset_offset: zone,
                        calibration: Some(UsageCalibration {
                            anchored_at_unix: at,
                            calibrated_used_bytes: 37,
                            ..Default::default()
                        }),
                        ..Default::default()
                    };
                    let acc = TrafficAccountingSummary {
                        as_of_unix: now,
                        ..Default::default()
                    };
                    let view = resolve_usage_view(None, &cfg, None, Some(&acc), None);
                    assert_eq!(view.cycle_key, cycle.start.to_string());
                    assert_eq!(u32::from(view.cycle_days), cycle.total_days());
                    assert_eq!(u32::from(view.elapsed_days), cycle.elapsed_days(today) + 1);
                    assert_eq!(view.curve.points.len(), usize::from(view.elapsed_days));
                    let anchor = cycle
                        .contains_date(zone.date(at))
                        .then(|| cycle.elapsed_days(zone.date(at)) as usize);
                    assert_eq!(view.curve.anchor_day_index, anchor);
                    assert_eq!(view.used_bytes, if anchor.is_some() { 37 } else { 0 });
                }
            }
        }
    }

    #[test]
    fn sparse_daily_bars_and_grouped_bars_use_the_same_window_and_saturate() {
        let mut acc = TrafficAccountingSummary {
            as_of_unix: 100 * SECS_PER_DAY,
            ..Default::default()
        };
        acc.last_30d.proxy_up = 9;
        let range = StatsRange::Days30;
        let bars = |a: &TrafficAccountingSummary| {
            build_split_period_from_accounting(range, a, &ConnectionsSnapshot::default()).buckets
        };
        for day_epoch in [70, 101, 71, 72, 76, 81, 86, 91, 96, 99, 100] {
            acc.daily_history.push(DailyTrafficBucket {
                day_epoch,
                date: crate::format::format_day_epoch_utc(day_epoch),
                split: TrafficSplitBytes {
                    proxy_up: if day_epoch == 71 { u64::MAX } else { 1 },
                    direct_down: 2,
                    ..Default::default()
                },
            });
            match day_epoch {
                101 => assert_eq!(
                    bars(&acc),
                    [SplitBucket {
                        label: range.label().into(),
                        proxy_bytes: 9,
                        direct_bytes: 0
                    }]
                ),
                99 => {
                    assert_eq!(range.days_per_bar(&acc), 1);
                    assert_eq!(bars(&acc).len(), 8);
                }
                100 => {
                    assert_eq!(range.days_per_bar(&acc), 5);
                    let grouped = bars(&acc);
                    assert_eq!(grouped.len(), 6);
                    assert_eq!(grouped[0].proxy_bytes, u64::MAX);
                    assert_eq!(grouped[0].direct_bytes, 4);
                    assert_eq!(grouped[5].direct_bytes, 6);
                }
                _ => {}
            }
        }
    }

    #[test]
    fn all_stats_choices_follow_display_order() {
        assert_eq!(StatsTab::ALL.map(StatsTab::label), ["分流", "订阅用量"]);
        assert_eq!(StatsRange::ALL.map(StatsRange::day_span), [1, 7, 30, 90]);
        assert_eq!(
            StatsRankDimension::ALL.map(StatsRankDimension::slug),
            ["app", "domain", "rule", "node"]
        );
        assert_eq!(
            MultiplierSource::ALL.map(MultiplierSource::label),
            ["覆写", "自动", "默认", "已关闭"]
        );
        assert_eq!(
            UsageSourceState::ALL.map(UsageSourceState::label),
            ["机场数据", "本地估算", "未设置"]
        );
    }

    #[test]
    fn route_rank_uses_rejections_then_byte_dominance_then_empty_fallbacks() {
        for (label, badge, proxy, direct, blocked, expected) in [
            ("", "", 0, 0, 0, TrafficRoute::Proxy),
            ("", "rJ", 2, 3, 1, TrafficRoute::Reject),
            ("dIrEcT", "", 0, 0, 1, TrafficRoute::Reject),
            ("dIrEcT", "", 0, 0, 0, TrafficRoute::Direct),
            ("", "CN", 2, 2, 0, TrafficRoute::Proxy),
            ("", "CN", 1, 2, 1, TrafficRoute::Direct),
            ("Reject", "CN", 0, 1, 0, TrafficRoute::Reject),
        ] {
            for (name, subtitle) in [(label, ""), ("", label)] {
                let row = SplitRankItem {
                    name: name.into(),
                    subtitle: subtitle.into(),
                    badge: badge.into(),
                    proxy_bytes: proxy,
                    direct_bytes: direct,
                    blocked_count: blocked,
                    ..Default::default()
                };
                assert_eq!(row.route(), expected, "{row:?}");
            }
        }
    }

    #[test]
    fn selecting_one_live_dimension_preserves_accounting_counts_and_order() {
        let mut state = crate::AppState::default();
        for i in 0..67 {
            let mut row = ConnectionEntry {
                rule: format!("Rule {}", i % 9),
                rule_payload: format!("addr-{}", i % 4),
                upload: i + 101,
                download: 500 - i,
                chains: vec![match i % 4 {
                    0 => "DIRECT".into(),
                    1 => "REJECT".into(),
                    _ => format!("Node {}", i % 5),
                }],
                ..Default::default()
            };
            row.metadata.host = format!("host{}", i % 13);
            row.metadata.process = format!("process{}", i % 15);
            state.connections.connections.push(row);
        }
        state.traffic_accounting.today.proxy_up = 77;
        for rank in std::iter::once(None).chain(StatsRankDimension::ALL.map(Some)) {
            let complete = state.resolved_today_split();
            let filtered = state.split_for_display(StatsRange::Today, rank);
            for dim in StatsRankDimension::ALL {
                assert_eq!(
                    filtered.ranking(dim),
                    if Some(dim) == rank {
                        complete.ranking(dim)
                    } else {
                        &[][..]
                    }
                );
            }
            assert_eq!(
                filtered,
                SplitPeriodData {
                    top_apps: filtered.top_apps.clone(),
                    top_domains: filtered.top_domains.clone(),
                    top_nodes: filtered.top_nodes.clone(),
                    top_rules: filtered.top_rules.clone(),
                    ..complete
                }
            );
        }
    }

    #[test]
    fn live_ranks_break_ties_by_count_then_name_and_keep_the_first_policy() {
        let mut snap = ConnectionsSnapshot::default();
        for name in ["z", "a", "e", "d", "f", "c", "b", "x", "x", "y", "y"] {
            let first = !snap.connections.iter().any(|c| c.rule == name);
            let chain = if first { "node" } else { "DIRECT" };
            snap.connections.push(ConnectionEntry {
                rule: name.into(),
                chains: vec![chain.into()],
                upload: if matches!(name, "x" | "y") { 5 } else { 10 },
                ..Default::default()
            });
        }
        let data =
            build_split_period_from_accounting(StatsRange::Today, &Default::default(), &snap);
        assert_eq!(
            data.top_rules
                .iter()
                .map(|r| r.name.as_str())
                .collect::<Vec<_>>(),
            ["x", "y", "a", "b", "c", "d"]
        );
        assert_eq!(data.top_rules[0].subtitle, "node");
        assert_eq!(data.top_rules[0].direct_bytes, 5);
        assert_eq!(data.top_rules[0].proxy_bytes, 5);
        snap.connections.push(ConnectionEntry {
            rule: "x".into(),
            upload: u64::MAX,
            download: 3,
            ..Default::default()
        });
        let data =
            build_split_period_from_accounting(StatsRange::Days7, &Default::default(), &snap);
        assert_eq!(data.top_rules[0].bytes, u64::MAX);
    }

    use super::*;
    use crate::settings::SubscriptionKind;
    use crate::traffic_ledger::{DailyTrafficBucket, SECS_PER_DAY, TrafficSplitBytes};
    use crate::traffic_stats::{CivilDate, days_in_month};

    #[test]
    fn calendar_labels_match_display_for_every_day_and_stay_shared() {
        for year in [1969, 1970, 2000, 2024, 2100, 9999, 10000] {
            for month in 1..=12 {
                for day in 1..=days_in_month(year, month) {
                    let date = CivilDate { year, month, day };
                    let label = month_day(date);
                    assert_eq!(label, format!("{month:02}/{day:02}"));
                    assert!(matches!(label, Cow::Borrowed(_)));
                    assert_eq!(cycle_key(date), date.to_string());
                }
            }
        }
    }

    #[test]
    fn telemetry_reuses_node_names_and_preserves_stable_equal_usage_order() {
        let t = UsageCycleTelemetry {
            node_raw_bytes: vec![
                ("香港 01 [2x]".into(), 5),
                ("HK 02 [1x]".into(), 10),
                ("US 03".into(), 20),
            ],
            ..Default::default()
        };
        let view = resolve_usage_view(None, &StatsUsageConfig::default(), Some(&t), None, None);
        assert_eq!(view.raw_proxy_bytes, 35);
        assert_eq!(view.weighted_proxy_bytes, 40);
        assert_eq!(view.node_breakdown.len(), 3);
        for (row, i) in view.node_breakdown.iter().zip([2, 0, 1]) {
            assert!(Arc::ptr_eq(&row.node_name, &t.node_raw_bytes[i].0));
        }
    }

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
        assert_eq!(
            view(164 * GIB + 120).budget_label().as_deref(),
            Some("不足 1 天 · 10 B/天")
        );
        assert_eq!(view(164 * GIB).budget_label().as_deref(), Some("已用完"));
        assert_eq!(
            view(164 * GIB - 1).budget_label().as_deref(),
            Some("已超额")
        );
        assert_eq!(view(164 * GIB).daily_budget_label(), None);
        assert_eq!(view(0).budget_label(), None);
        let clockless = StatsUsageConfig {
            quota_bytes: Some(500),
            ..Default::default()
        };
        assert_eq!(
            resolve_usage_view(None, &clockless, None, None, None).daily_budget_label(),
            None
        );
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
        assert!(empty.budget_label().unwrap().starts_with("样本不足 · "));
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
        assert!(
            resolve(&ledger, 20)
                .budget_label()
                .unwrap()
                .starts_with("预计够用 · ")
        );
        let last = resolve(&ledger, 27);
        assert_eq!(last.budget_label().as_deref(), Some("明日重置"));
        assert_eq!(last.daily_budget_label(), None);
        let first = resolve(&ledger, 28);
        assert_eq!(first.budget_outlook(), Some(UsageOutlook::ResetToday));
        assert_eq!(first.used_bytes, 0);
        assert_eq!(first.daily_budget_label().as_deref(), Some("4 GB"));
        assert_eq!(first.budget_label().as_deref(), Some("今日重置 · 4 GB/天"));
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
    fn equal_timestamp_prefers_ledger_and_only_uses_complete_post_anchor_days() {
        let first = CivilDate::try_new(2026, 12, 1).unwrap().to_unix_days() as u64;
        let ts = (first + 1) * SECS_PER_DAY;
        let sub = SubscriptionMeta {
            id: "a".into(),
            total_bytes: Some(500),
            used_bytes: Some(5),
            userinfo_synced_at_unix: Some(ts),
            ..Default::default()
        };
        let mut cfg = StatsUsageConfig {
            quota_bytes: Some(300),
            calibration: Some(UsageCalibration {
                calibrated_used_bytes: 70,
                baseline_weighted_bytes: 30,
                anchored_at_unix: ts,
                ..Default::default()
            }),
            ..Default::default()
        };
        let day = |offset, weighted_bytes| DailyWeightedBytes {
            day_epoch: first + offset,
            weighted_bytes,
        };
        let mut ledger = SubscriptionUsageSummary {
            calibration_in_current_cycle: true,
            calibration: crate::SubscriptionUsageCalibration {
                source: LedgerCalibrationSource::Manual,
                calibrated_at_unix: ts,
                baseline_used_bytes: 100,
                delta_since_calibration_bytes: 30,
                post_calibration_daily_weighted: vec![day(2, 7), day(1, 3), day(2, 5), day(4, 15)],
                ..Default::default()
            },
            cycle_weighted_proxy_bytes: 60,
            cycle_daily_weighted_bytes: vec![day(2, 8), day(1, 40), day(2, 2), day(4, 10)],
            ..Default::default()
        };
        let resolve = |ledger: &SubscriptionUsageSummary, cfg: &StatsUsageConfig| {
            let acc = TrafficAccountingSummary {
                as_of_unix: (first + 4) * SECS_PER_DAY,
                subscription_usages: [("a".into(), ledger.clone())].into(),
                ..Default::default()
            };
            resolve_usage_view(Some(&sub), cfg, None, Some(&acc), None)
        };
        let tied = resolve(&ledger, &cfg);
        assert_eq!(tied.source_state, UsageSourceState::ProviderData);
        assert_eq!(tied.quota_bytes, Some(500));
        assert!(tied.is_manual_calibrated());
        assert_eq!(
            tied.curve.points,
            [None, Some(103), Some(115), Some(115), Some(130)]
        );
        cfg.calibration.as_mut().unwrap().anchored_at_unix += 1;
        let newer = resolve(&ledger, &cfg);
        assert_eq!(
            newer.curve.points,
            [None, Some(80), Some(90), Some(90), Some(100)]
        );
        cfg.calibration = None;
        ledger.calibration.post_calibration_daily_weighted.pop();
        let partial = resolve(&ledger, &cfg);
        assert_eq!(
            partial.curve.points,
            [None, Some(110), Some(120), Some(120), Some(130)]
        );
    }

    #[test]
    fn weighted_days_saturate_at_the_epoch_and_ignore_out_of_range_buckets() {
        let cfg = StatsUsageConfig {
            reset_day: 31,
            ..Default::default()
        };
        let mut usage = SubscriptionUsageSummary {
            cycle_weighted_proxy_bytes: 100,
            ..Default::default()
        };
        for (day_epoch, weighted_bytes) in [(1, 3), (u64::MAX, 80), (0, 5), (1, 4), (4, u64::MAX)] {
            usage.cycle_daily_weighted_bytes.push(DailyWeightedBytes {
                day_epoch,
                weighted_bytes,
            });
        }
        let acc = TrafficAccountingSummary {
            as_of_unix: 2 * SECS_PER_DAY,
            active_subscription_usage: Some(usage),
            ..Default::default()
        };
        let v = resolve_usage_view(None, &cfg, None, Some(&acc), None);
        assert_eq!(v.cycle_key, "1969-12-31");
        assert_eq!(v.curve.points, [Some(5), Some(10), Some(17), Some(100)]);
    }

    #[test]
    fn failed_sync_distinguishes_an_absent_receipt_from_an_aging_provider_baseline() {
        let mut sub = SubscriptionMeta {
            id: "remote".into(),
            usage_sync_error: Some("offline".into()),
            ..Default::default()
        };
        let cfg = StatsUsageConfig {
            quota_bytes: Some(500),
            ..Default::default()
        };
        let now = 36 * SECS_PER_DAY;
        let mut ledger = crate::TrafficLedger::default();
        let resolve =
            |sub: &SubscriptionMeta, cfg: &StatsUsageConfig, ledger: &crate::TrafficLedger| {
                let accounting = ledger.summarize(now, std::slice::from_ref(sub), Some(&sub.id));
                resolve_usage_view(Some(sub), cfg, None, Some(&accounting), None)
            };
        let empty = resolve(&sub, &StatsUsageConfig::default(), &ledger);
        assert_eq!(empty.source_badge_label(), "未设置");
        let failed = resolve(&sub, &cfg, &ledger);
        assert_eq!(failed.source_badge_label(), "同步失败 · 本地估算");
        assert_eq!(
            failed.calibration_label.as_deref(),
            Some("远端同步失败 · 按本周期本地代理流量估算")
        );
        let receipt = now - SECS_PER_DAY;
        ledger.configure_subscription(&sub.id, cfg.to_ledger_config(), receipt);
        ledger.anchor_provider_subscription(&sub.id, 100, 1, receipt);
        let waiting = resolve(&sub, &cfg, &ledger);
        assert!(waiting.curve.has_pre_anchor_gap());
        assert!(
            waiting
                .calibration_label
                .unwrap()
                .ends_with("等待新代理流量累计")
        );
        ledger.record_delta(
            now,
            TrafficSplitBytes {
                proxy_up: 12,
                ..Default::default()
            },
            Some(&sub.id),
        );
        let updated = resolve(&sub, &cfg, &ledger);
        assert_eq!(updated.used_bytes, 112);
        let label = updated.calibration_label.unwrap();
        assert!(label.starts_with("沿用上次机场基准"));
        assert!(label.ends_with(" + 本地新增 12 B"));
        sub.usage_sync_error = None;
        sub.userinfo_synced_at_unix = Some(5 * SECS_PER_DAY);
        sub.used_bytes = Some(300);
        let stale = resolve(&sub, &cfg, &crate::TrafficLedger::default());
        assert_eq!(stale.source_badge_label(), "本地估算");
        assert_eq!(stale.used_bytes, 0);
        assert_eq!(
            stale.calibration_label.as_deref(),
            Some("已进入新计费周期，按本周期本地代理流量估算")
        );
    }

    #[test]
    fn adjacent_billing_clocks_cannot_replay_a_threshold_across_midnight() {
        let now = CivilDate::try_new(2026, 3, 1).unwrap().to_unix_days() as u64 * SECS_PER_DAY;
        let mut cfg = StatsUsageConfig::default();
        let mut alert =
            |cycle, at| evaluate_usage_alert_at("plan", cycle, 80, Some(100), &mut cfg, at);
        assert!(alert("2026-02-01", now).is_some());
        assert!(alert("2026-03-01", now).is_some());
        assert!(alert("2026-02-01", now).is_none());
        assert!(alert("2026-03-01", now + SECS_PER_DAY).is_none());
        assert_eq!(cfg.fired_alerts_by_cycle.len(), 1);
        assert_eq!(cfg.fired_alerts_by_cycle["2026-03-01"], [80]);
    }

    #[test]
    fn ninety_day_split_combines_ledger_totals_with_unlabeled_live_domains() {
        let mut state = StatsState {
            range: StatsRange::Days90,
            ..Default::default()
        };
        assert!(state.active_split().is_none());
        let mut accounting = TrafficAccountingSummary::default();
        accounting.last_90d.direct_down = 72;
        let mut snap = ConnectionsSnapshot::default();
        let mut conn = ConnectionEntry::default();
        conn.metadata.host = "live.example".into();
        snap.connections.push(conn);
        let split = build_split_period_from_accounting(state.range, &accounting, &snap);
        assert_eq!(split.total_bytes, 72);
        assert_eq!(split.top_domains[0].subtitle, "实时连接");
        state.split_by_range.insert(state.range, split);
        assert_eq!(state.active_split().unwrap().buckets[0].direct_bytes, 72);
    }

    #[test]
    fn telemetry_curve_keeps_a_monotonic_prefix_when_snapshots_are_missing() {
        let mut tel = UsageCycleTelemetry {
            cycle_days: 6,
            elapsed_days: 5,
            cycle_key: "demo".into(),
            daily_cumulative_raw_bytes: vec![10, 8, 20],
            node_raw_bytes: vec![("exit".into(), 25)],
        };
        let view = resolve_usage_view(None, &StatsUsageConfig::default(), Some(&tel), None, None);
        assert_eq!(
            view.curve.points,
            [Some(10), Some(10), Some(20), Some(20), Some(25)]
        );
        assert!(!view.curve.has_pre_anchor_gap());
        tel.daily_cumulative_raw_bytes.clear();
        let undated =
            resolve_usage_view(None, &StatsUsageConfig::default(), Some(&tel), None, None);
        assert_eq!(
            undated.curve.points,
            [Some(0), Some(0), Some(0), Some(0), Some(25)]
        );
    }

    #[test]
    fn preference_validation_is_atomic_and_rebases_the_anchor_on_the_new_clock() {
        let midnight = CivilDate::try_new(2024, 3, 1).unwrap().to_unix_days() as u64 * SECS_PER_DAY;
        let now = midnight + 3600;
        let mut cfg = StatsUsageConfig {
            reset_day: 255,
            calibration: Some(UsageCalibration {
                anchored_at_unix: now + SECS_PER_DAY,
                calibrated_used_bytes: 40,
                cycle_key: "old".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        cfg.clamp_reset_day();
        assert_eq!(cfg.reset_day, 31);
        let valid = UsagePreferences {
            quota_bytes: 500,
            reset_day: 1,
            reset_offset: (-210).into(),
            auto_parse_multiplier: false,
            alerts_enabled: false,
            system_notifications_enabled: true,
            alert_thresholds_pct: vec![90, 0, 70, 90, 101],
        };
        let original = cfg.clone();
        for (quota_bytes, reset_day) in [(0, 1), ((100_000 << 30) + 1, 1), (500, 0), (500, 32)] {
            let bad = UsagePreferences {
                quota_bytes,
                reset_day,
                ..valid.clone()
            };
            assert!(bad.apply_to(&mut cfg, now).is_err());
            assert_eq!(cfg, original);
        }
        valid.apply_to(&mut cfg, 0).unwrap();
        assert_eq!(cfg.calibration.as_ref().unwrap().cycle_key, "old");
        valid.apply_to(&mut cfg, now).unwrap();
        assert_eq!(cfg.alert_thresholds_pct, [70, 90]);
        let cal = cfg.calibration.unwrap();
        assert_eq!(cal.cycle_key, "2024-02-01");
        assert_eq!(cal.calibrated_used_bytes, 40);
        assert_eq!(cal.anchored_at_unix, now + SECS_PER_DAY);
    }

    #[test]
    fn legacy_anchors_infer_origin_only_in_the_matching_cycle() {
        let at = 2 * SECS_PER_DAY;
        let resolve = |remote: bool, quota_bytes, key: Option<&str>| {
            let sub = SubscriptionMeta {
                id: "old".into(),
                used_bytes: remote.then_some(7),
                total_bytes: remote.then_some(100),
                userinfo_synced_at_unix: remote.then_some(at - 1),
                ..Default::default()
            };
            let usage = SubscriptionUsageSummary {
                calibration: crate::SubscriptionUsageCalibration {
                    calibrated_at_unix: at,
                    baseline_used_bytes: 45,
                    delta_since_calibration_bytes: 5,
                    cycle_key: key.map(str::to_owned),
                    ..Default::default()
                },
                cycle_weighted_proxy_bytes: 12,
                ..Default::default()
            };
            let acc = TrafficAccountingSummary {
                as_of_unix: at + SECS_PER_DAY,
                subscription_usages: [("old".into(), usage)].into(),
                ..Default::default()
            };
            let cfg = StatsUsageConfig {
                quota_bytes,
                ..Default::default()
            };
            resolve_usage_view(Some(&sub), &cfg, None, Some(&acc), None)
        };
        let local = resolve(false, Some(200), Some("1970-01-01"));
        assert!(local.is_manual_calibrated());
        assert_eq!(local.curve.anchor_day_index, Some(2));
        let provider = resolve(true, None, None);
        assert_eq!(provider.anchor_source, UsageAnchorSource::ProviderSync);
        assert_eq!(provider.used_bytes, 50);
        let unknown = resolve(false, None, None);
        assert_eq!(unknown.used_bytes, 50);
        assert_eq!(unknown.anchor_source, UsageAnchorSource::None);
        assert_eq!(unknown.curve.anchor_day_index, None);
        assert_eq!(unknown.calibration_label, None);
        let expired = resolve(false, Some(200), Some("1969-12-01"));
        assert_eq!(expired.anchor_baseline_bytes, None);
        assert_eq!(expired.used_bytes, 12);
    }

    #[test]
    fn unprintable_anchor_dates_fall_back_only_to_a_trusted_receipt() {
        let receipt = crate::traffic_stats::MAX_UTC_DAY * SECS_PER_DAY;
        let anchor = receipt + SECS_PER_DAY;
        let cfg = StatsUsageConfig {
            calibration: Some(UsageCalibration {
                anchored_at_unix: anchor,
                calibrated_used_bytes: 42,
                ..Default::default()
            }),
            ..Default::default()
        };
        let acc = TrafficAccountingSummary {
            as_of_unix: u64::MAX,
            ..Default::default()
        };
        for failed in [false, true] {
            let sub = SubscriptionMeta {
                used_bytes: Some(8),
                total_bytes: Some(80),
                userinfo_synced_at_unix: Some(receipt),
                usage_sync_error: failed.then(|| "offline".into()),
                ..Default::default()
            };
            let view = resolve_usage_view(Some(&sub), &cfg, None, Some(&acc), None);
            assert!(view.is_manual_calibrated());
            assert_eq!(view.used_bytes, 42);
            assert_eq!(view.anchor_updated_at_unix, Some(anchor));
            assert_eq!(
                view.anchor_updated_label.as_deref(),
                (!failed).then_some("9999-12-31")
            );
        }
    }

    #[test]
    fn disabled_or_clockless_alerts_preserve_existing_deduplication_history() {
        for (alerts_enabled, cycle) in [(false, "2026-05-01"), (true, "")] {
            let mut cfg = StatsUsageConfig {
                alerts_enabled,
                fired_alerts_by_cycle: [("2026-04-01".into(), vec![90])].into(),
                ..Default::default()
            };
            let before = cfg.clone();
            assert!(evaluate_usage_alert("Main", cycle, 120, Some(100), &mut cfg).is_none());
            assert_eq!(cfg, before);
        }
    }

    #[test]
    fn legacy_usage_settings_inherit_reset_multiplier_and_alert_defaults() {
        use serde::de::value::{Error, MapDeserializer};
        let fields = [("system_notifications_enabled", true)];
        let cfg =
            StatsUsageConfig::deserialize(MapDeserializer::<_, Error>::new(fields.into_iter()))
                .unwrap();
        assert!(cfg.system_notifications_enabled);
        assert_eq!(cfg.reset_day, 1);
        assert_eq!(cfg.reset_offset, BillingOffset::default());
        assert!(cfg.auto_parse_multiplier && cfg.alerts_enabled);
        assert_eq!(cfg.alert_thresholds_pct, [80, 90, 100]);
    }

    #[test]
    fn alert_reports_highest_new_threshold_without_replaying_a_higher_one() {
        let mut cfg = StatsUsageConfig {
            alert_thresholds_pct: vec![90, 0, 80, 90, 255, 100, 80],
            fired_alerts_by_cycle: [("one".into(), vec![100])].into(),
            ..Default::default()
        };
        let view = resolve_usage_view(
            Some(&SubscriptionMeta {
                used_bytes: Some(u64::MAX),
                total_bytes: Some(u64::MAX),
                ..Default::default()
            }),
            &cfg,
            Some(&UsageCycleTelemetry {
                cycle_key: "one".into(),
                ..Default::default()
            }),
            None,
            None,
        );
        assert_eq!(
            view.alert_level,
            UsageAlertLevel::Critical { threshold_pct: 100 }
        );
        let (highest, notice) = view.take_usage_alert(&mut cfg).unwrap();
        assert_eq!(highest, 90);
        assert_eq!(notice.title, "流量提醒 本周期用量已达 90%");
        assert_eq!(cfg.fired_alerts_by_cycle["one"], [80, 90, 100]);
        assert!(view.take_usage_alert(&mut cfg).is_none());
    }

    #[test]
    fn scoped_history_isolates_released_totals_and_rejects_a_pending_clock() {
        let sub = SubscriptionMeta {
            id: "a".into(),
            ..Default::default()
        };
        let bucket = DailyTrafficBucket {
            day_epoch: 2,
            split: TrafficSplitBytes {
                proxy_up: 20,
                ..Default::default()
            },
            ..Default::default()
        };
        let acc = TrafficAccountingSummary {
            as_of_unix: 2 * SECS_PER_DAY,
            daily_history: vec![bucket.clone()],
            subscription_daily_history: [("a".into(), vec![bucket.clone(), bucket])].into(),
            subscription_usages: [(
                "a".into(),
                SubscriptionUsageSummary {
                    config: SubscriptionUsageConfig {
                        reset_day: Some(1),
                        ..Default::default()
                    },
                    cycle_weighted_proxy_bytes: 12,
                    ..Default::default()
                },
            )]
            .into(),
            ..Default::default()
        };
        let resolve = |reset_day| {
            resolve_usage_view_with_totals(
                Some(&sub),
                &StatsUsageConfig {
                    reset_day,
                    ..Default::default()
                },
                None,
                Some(&acc),
                None,
                Some((900, 700)),
            )
        };
        let scoped = resolve(1);
        assert_eq!((scoped.raw_proxy_bytes, scoped.used_bytes), (40, 12));
        assert!(!scoped.has_usage_history);
        assert_eq!(scoped.curve.points, [Some(0), Some(0), Some(12)]);
        let pending = resolve(2);
        assert_eq!((pending.raw_proxy_bytes, pending.used_bytes), (900, 700));
        assert!(pending.cycle_key.is_empty());
        assert_eq!(pending.node_breakdown_scope, UsageNodeBreakdownScope::None);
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
