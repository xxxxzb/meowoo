//! Pure 90-day traffic-split ledger, `/connections` delta sampler,
//! and per-subscription usage estimation/calibration state.

mod persistence;
mod ranks;

use std::collections::{BTreeMap, BTreeSet};

pub use persistence::QuarterHourSnapshot;
use ranks::SampleRanks;
pub use ranks::{DAILY_RANK_LIMIT, PeriodRankings, SampledRanking};

use serde::{Deserialize, Serialize};

use crate::api::{ConnectionEntry, ConnectionsSnapshot, StatisticsSnapshot};
use crate::format::format_day_epoch_utc;
use crate::settings::{AppSettings, SubscriptionMeta};
use crate::stats::{StatsRange, StatsUsageConfig, resolve_node_multiplier};
use crate::subscription_usage::{BillingCycle, BillingOffset};
use crate::traffic_stats::{
    MULTIPLIER_SCALE, NodeMultiplier, TrafficCategory, classify_chain_leaf, classify_chains,
};
use crate::types::OutboundMode;

/// Current serialized schema version of `traffic_ledger.json`.
pub const TRAFFIC_LEDGER_SCHEMA_VERSION: u32 = 3;

const SLOT: u64 = 900;

/// Number of calendar days retained in the local traffic ledger.
pub const TRAFFIC_RETENTION_DAYS: u64 = StatsRange::Days90.day_span();

/// Nominal duration. Local calendar days can span more or fewer than 24 hours.
pub const TRAFFIC_RETENTION_HOURS: u64 = TRAFFIC_RETENTION_DAYS * 24;

/// Seconds per UTC hour.
pub const SECS_PER_HOUR: u64 = 3_600;

/// Seconds per UTC day.
pub const SECS_PER_DAY: u64 = 86_400;

/// Routing disposition of a connection or proxy statistics bucket.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TrafficRoute {
    Proxy,
    Direct,
    Reject,
}

/// Classifies an active `/connections` entry using the unified leaf-first chain classifier.
#[must_use]
pub fn classify_connection_route(conn: &ConnectionEntry) -> TrafficCategory {
    classify_chains(&conn.chains).0
}

/// Classifies a proxy name from `/statistics` (`DIRECT`/`PASS*`/`COMPATIBLE`, `REJECT*`/`BLOCK`,
/// `DNS`/`GLOBAL`/empty, or a proxy node).
#[must_use]
pub fn classify_proxy_name(name: &str) -> TrafficCategory {
    classify_chain_leaf(name)
}

/// Cumulative upload/download byte counts split between proxy and direct traffic.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TrafficSplitBytes {
    pub proxy_up: u64,
    pub proxy_down: u64,
    pub direct_up: u64,
    pub direct_down: u64,
}

impl TrafficSplitBytes {
    #[must_use]
    pub const fn proxy_total(self) -> u64 {
        self.proxy_up.saturating_add(self.proxy_down)
    }

    #[must_use]
    pub const fn direct_total(self) -> u64 {
        self.direct_up.saturating_add(self.direct_down)
    }

    #[must_use]
    pub const fn total_up(self) -> u64 {
        self.proxy_up.saturating_add(self.direct_up)
    }

    #[must_use]
    pub const fn total_down(self) -> u64 {
        self.proxy_down.saturating_add(self.direct_down)
    }

    #[must_use]
    pub const fn total_bytes(self) -> u64 {
        self.proxy_total().saturating_add(self.direct_total())
    }

    #[must_use]
    pub const fn is_zero(self) -> bool {
        self.proxy_up == 0 && self.proxy_down == 0 && self.direct_up == 0 && self.direct_down == 0
    }

    #[must_use]
    pub const fn saturating_add(self, other: Self) -> Self {
        Self {
            proxy_up: self.proxy_up.saturating_add(other.proxy_up),
            proxy_down: self.proxy_down.saturating_add(other.proxy_down),
            direct_up: self.direct_up.saturating_add(other.direct_up),
            direct_down: self.direct_down.saturating_add(other.direct_down),
        }
    }

    pub fn add_assign(&mut self, other: Self) {
        *self = self.saturating_add(other);
    }

    pub fn add_route(&mut self, route: TrafficRoute, up: u64, down: u64) {
        match route {
            TrafficRoute::Proxy => {
                self.proxy_up = self.proxy_up.saturating_add(up);
                self.proxy_down = self.proxy_down.saturating_add(down);
            }
            TrafficRoute::Direct => {
                self.direct_up = self.direct_up.saturating_add(up);
                self.direct_down = self.direct_down.saturating_add(down);
            }
            TrafficRoute::Reject => {}
        }
    }

    /// Fraction of total traffic routed via proxy (`0.0..=1.0`), or `None` when total is zero.
    #[must_use]
    pub fn proxy_ratio(self) -> Option<f64> {
        let total = self.total_bytes();
        if total == 0 {
            None
        } else {
            Some(self.proxy_total() as f64 / total as f64)
        }
    }
}

/// User-editable usage estimation settings for a subscription.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SubscriptionUsageConfig {
    /// Whether local usage estimation is enabled for this subscription.
    pub enabled: bool,
    /// Optional manual quota override in bytes (`None` or `Some(0)` falls back to provider metadata).
    pub quota_bytes: Option<u64>,
    /// Optional monthly billing reset day (`1..=31`).
    pub reset_day: Option<u8>,
    #[serde(rename = "reset_offset_minutes")]
    pub reset_offset: BillingOffset,
}

impl SubscriptionUsageConfig {
    /// Normalizes out-of-range fields (`quota_bytes == Some(0)` and `reset_day` outside `1..=31`).
    #[must_use]
    pub fn normalized(self) -> Self {
        Self {
            enabled: self.enabled,
            reset_offset: self.reset_offset,
            quota_bytes: self.quota_bytes.filter(|&b| b > 0),
            reset_day: self.reset_day.filter(|&d| (1..=31).contains(&d)),
        }
    }
}

/// Origin of a persisted calibration anchor in [`TrafficLedger`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LedgerCalibrationSource {
    #[default]
    None,
    /// Anchored automatically from an authoritative `subscription-userinfo` HTTP header.
    ProviderHeader,
    /// Anchored manually by the user (or preserved during sync-failure fallback).
    Manual,
}

/// Formats the UTC billing-cycle start date (`YYYY-MM-DD`) containing `unix_secs` for `reset_day`.
#[must_use]
pub fn billing_cycle_key_utc(unix_secs: u64, reset_day: u8) -> String {
    BillingOffset::default().cycle_key(unix_secs, reset_day)
}

/// Per-billing-day multiplier-weighted proxy byte total (sorted ascending by `day_epoch`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DailyWeightedBytes {
    /// Civil days since 1970-01-01 in this series' time zone.
    pub day_epoch: u64,
    /// Multiplier-weighted proxy bytes recorded on `day_epoch`.
    pub weighted_bytes: u64,
}

fn add_daily_weighted(series: &mut Vec<DailyWeightedBytes>, day_epoch: u64, bytes: u64) {
    if bytes == 0 {
        return;
    }
    match series.binary_search_by_key(&day_epoch, |entry| entry.day_epoch) {
        Ok(idx) => {
            series[idx].weighted_bytes = series[idx].weighted_bytes.saturating_add(bytes);
        }
        Err(idx) => {
            series.insert(
                idx,
                DailyWeightedBytes {
                    day_epoch,
                    weighted_bytes: bytes,
                },
            );
        }
    }
}

/// Persisted calibration baseline and local post-calibration proxy delta for a subscription.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SubscriptionUsageCalibration {
    /// Known provider-reported or user-entered used bytes at `calibrated_at_unix`.
    pub baseline_used_bytes: u64,
    /// Unix timestamp (seconds) when `baseline_used_bytes` was anchored (`0` if never calibrated).
    pub calibrated_at_unix: u64,
    /// Local multiplier-weighted proxy bytes accumulated for this subscription strictly AFTER calibration
    /// within the anchored billing cycle.
    pub delta_since_calibration_bytes: u64,
    /// Billing cycle start key (`YYYY-MM-DD`) in which this calibration anchor was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cycle_key: Option<String>,
    /// Origin of this calibration baseline (`ProviderHeader` vs `Manual`).
    #[serde(default)]
    pub source: LedgerCalibrationSource,
    /// Per-billing-day multiplier-weighted proxy bytes accumulated strictly after
    /// `calibrated_at_unix` within the anchored billing cycle (sorted by `day_epoch`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub post_calibration_daily_weighted: Vec<DailyWeightedBytes>,
}

/// Combined per-subscription estimation config and calibration state stored in [`TrafficLedger`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(from = "persistence::UsageFile<'static>")]
pub struct SubscriptionUsageRecord {
    pub config: SubscriptionUsageConfig,
    pub calibration: SubscriptionUsageCalibration,
    hourly: BTreeMap<u64, SubscriptionHour>,
    intervals: BTreeMap<u64, SubscriptionHour>,
    anchor_slot_delta: Option<u64>,
    weighted_carry: Option<u32>,
    // A delayed response can split a quarter-hour already sampled in this process.
    recent_weighted: BTreeMap<u64, u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct SubscriptionHour {
    upload: u64,
    download: u64,
    weighted: u64,
}

/// Daily aggregated split-traffic bucket used for charts and multi-day summaries.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DailyTrafficBucket {
    /// Civil days since 1970-01-01 in this series' time zone.
    pub day_epoch: u64,
    /// Calendar date formatted as `"YYYY-MM-DD"`.
    pub date: String,
    pub split: TrafficSplitBytes,
}

/// Computed usage estimation snapshot for one subscription.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SubscriptionUsageSummary {
    pub subscription_id: String,
    pub config: SubscriptionUsageConfig,
    pub calibration: SubscriptionUsageCalibration,
    pub effective_quota_bytes: Option<u64>,
    pub estimated_used_bytes: u64,
    pub remaining_bytes: Option<u64>,
    pub usage_ratio: Option<f64>,
    pub avg_daily_proxy_bytes: u64,
    pub estimated_days_remaining: Option<u64>,
    /// Current billing cycle start key (`YYYY-MM-DD`) against which `calibration` was evaluated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_cycle_key: Option<String>,
    /// Multiplier-weighted proxy bytes accumulated in the current billing cycle.
    #[serde(default)]
    pub cycle_weighted_proxy_bytes: u64,
    /// Per-billing-day multiplier-weighted proxy bytes in the current cycle (sorted by `day_epoch`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cycle_daily_weighted_bytes: Vec<DailyWeightedBytes>,
    /// `true` iff `calibration` has a non-zero timestamp belonging to `current_cycle_key`.
    #[serde(default)]
    pub calibration_in_current_cycle: bool,
}

/// Aggregated traffic-accounting snapshot pushed from the backend to the UI.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TrafficAccountingSummary {
    /// Snapshot generation timestamp (Unix seconds).
    pub as_of_unix: u64,
    pub local_offset_seconds: i32,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unclassified_by_day: Vec<(u64, u64)>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub sampled_rankings: BTreeMap<StatsRange, PeriodRankings>,
    pub domain_history_enabled: bool,
    /// Today's accumulated proxy vs direct traffic in the system time zone.
    pub today: TrafficSplitBytes,
    /// Trailing 7-day accumulated proxy vs direct traffic (inclusive of today).
    pub last_7d: TrafficSplitBytes,
    /// Trailing 30-day accumulated proxy vs direct traffic (inclusive of today).
    pub last_30d: TrafficSplitBytes,
    /// Full retained 90-day accumulated proxy vs direct traffic (inclusive of today).
    pub last_90d: TrafficSplitBytes,
    /// Number of retained hourly buckets currently stored in the ledger.
    pub hourly_bucket_count: usize,
    /// Non-zero daily rollup points ordered oldest to newest (at most 90 days).
    pub daily_history: Vec<DailyTrafficBucket>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub subscription_daily_history: BTreeMap<String, Vec<DailyTrafficBucket>>,
    /// Computed usage estimate for the active subscription, if any.
    pub active_subscription_usage: Option<SubscriptionUsageSummary>,
    /// Computed usage estimates for every configured/calibrated or active subscription.
    pub subscription_usages: BTreeMap<String, SubscriptionUsageSummary>,
}

impl TrafficAccountingSummary {
    #[must_use]
    pub fn local_day_epoch(&self) -> u64 {
        local_day(self.as_of_unix, self.local_offset_seconds)
    }
}

fn local_day(unix: u64, offset_seconds: i32) -> u64 {
    unix.saturating_add_signed(i64::from(offset_seconds)) / SECS_PER_DAY
}

fn first_retained_day(today: u64) -> u64 {
    today.saturating_sub(TRAFFIC_RETENTION_DAYS - 1)
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct TrafficInterval {
    split: TrafficSplitBytes,
    unclassified_bytes: u64,
}

/// The v1 UTC hours remain readable. New samples use UTC quarter-hours so
/// offset changes can re-bin bytes without rewriting the original data.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(from = "persistence::LedgerFile<'static>")]
pub struct TrafficLedger {
    pub schema_version: u32,
    /// Hourly split-traffic buckets keyed by UTC hour epoch (`unix_secs / 3600`).
    pub hourly_buckets: BTreeMap<u64, TrafficSplitBytes>,
    intervals: BTreeMap<u64, TrafficInterval>,
    daily_ranks: BTreeMap<u64, SampleRanks>,
    domain_history_enabled: bool,
    /// Per-subscription estimation config and calibration baseline/delta.
    pub subscription_usage: BTreeMap<String, SubscriptionUsageRecord>,
    /// Unix timestamp (seconds) of the last recorded sample or configuration mutation.
    pub updated_at_unix: u64,
}

impl Default for TrafficLedger {
    fn default() -> Self {
        Self {
            schema_version: TRAFFIC_LEDGER_SCHEMA_VERSION,
            hourly_buckets: BTreeMap::new(),
            intervals: BTreeMap::new(),
            daily_ranks: BTreeMap::new(),
            domain_history_enabled: false,
            subscription_usage: BTreeMap::new(),
            updated_at_unix: 0,
        }
    }
}

fn prune_while<T>(items: &mut BTreeMap<u64, T>, expired: impl Fn(u64) -> bool) -> usize {
    let before = items.len();
    while items.first_key_value().is_some_and(|(&ts, _)| expired(ts)) {
        items.pop_first();
    }
    before - items.len()
}

impl SubscriptionUsageRecord {
    fn bill_sample(&mut self, now: u64, bytes: u64, correction_milli: i64) -> u64 {
        if self.weighted_carry.is_none() && correction_milli == 0 {
            return bytes;
        }
        let zone = self.config.reset_offset;
        let cycle =
            BillingCycle::for_monthly_reset(zone.date(now), self.config.reset_day.unwrap_or(1));
        let carry = self
            .weighted_carry
            .filter(|_| {
                self.intervals.last_key_value().is_some_and(|(&slot, _)| {
                    cycle.contains_date(zone.date(slot.saturating_mul(SLOT)))
                })
            })
            .unwrap_or_else(NodeMultiplier::initial_carry);
        let scale = i64::from(MULTIPLIER_SCALE);
        let adjusted = i64::from(carry % MULTIPLIER_SCALE) + correction_milli;
        let remainder = adjusted.rem_euclid(scale) as u32;
        self.weighted_carry = (remainder != NodeMultiplier::initial_carry()).then_some(remainder);
        bytes.saturating_add_signed(adjusted.div_euclid(scale))
    }

    fn samples(&self, now: u64) -> impl Iterator<Item = (u64, &SubscriptionHour)> {
        let start = now.saturating_sub(TRAFFIC_RETENTION_DAYS * SECS_PER_DAY);
        self.hourly
            .range(start / SECS_PER_HOUR..=now / SECS_PER_HOUR)
            .map(|(&h, bucket)| (h * SECS_PER_HOUR, bucket))
            .chain(
                self.intervals
                    .range(start / SLOT..=now / SLOT)
                    .map(|(&q, bucket)| (q * SLOT, bucket)),
            )
    }

    // An anchor can split one bucket. Preserve its exact post-anchor part even
    // when a different reset offset brings a previously expired anchor back.
    fn anchor_remainder(&self, now: u64) -> u64 {
        self.anchor_slot_delta.unwrap_or_else(|| {
            let anchor = self.calibration.calibrated_at_unix;
            let zone = self.config.reset_offset;
            let cycle = BillingCycle::for_monthly_reset(
                zone.date(anchor),
                self.config.reset_day.unwrap_or(1),
            );
            let later = self
                .samples(now)
                .filter(|(ts, _)| ts / SLOT > anchor / SLOT && cycle.contains_date(zone.date(*ts)))
                .fold(0u64, |sum, (_, b)| sum.saturating_add(b.weighted));
            self.calibration
                .delta_since_calibration_bytes
                .saturating_sub(later)
        })
    }

    fn calibration_for(
        &self,
        now: u64,
        reset_day: u8,
        zone: BillingOffset,
    ) -> SubscriptionUsageCalibration {
        let mut cal = self.calibration.clone();
        let anchor = cal.calibrated_at_unix;
        if anchor == 0 {
            return SubscriptionUsageCalibration::default();
        }
        let cycle = BillingCycle::for_monthly_reset(zone.date(anchor), reset_day);
        cal.cycle_key = Some(cycle.start.to_string());
        cal.post_calibration_daily_weighted.clear();
        if !cycle.contains_date(zone.date(now)) {
            return cal;
        }
        let remainder = self.anchor_remainder(now);
        cal.delta_since_calibration_bytes = remainder;
        if self.anchor_slot_delta.is_some() {
            add_daily_weighted(
                &mut cal.post_calibration_daily_weighted,
                zone.day_epoch(anchor),
                remainder,
            );
        }
        for (ts, bucket) in self
            .samples(now)
            .filter(|(ts, _)| ts / SLOT > anchor / SLOT)
        {
            cal.delta_since_calibration_bytes = cal
                .delta_since_calibration_bytes
                .saturating_add(bucket.weighted);
            add_daily_weighted(
                &mut cal.post_calibration_daily_weighted,
                zone.day_epoch(ts),
                bucket.weighted,
            );
        }
        cal
    }

    fn restore_settings_anchor(&mut self, cfg: &StatsUsageConfig, now: u64) -> bool {
        let Some(cal) = &cfg.calibration else {
            return false;
        };
        let anchor = cal.anchored_at_unix;
        if self.calibration.calibrated_at_unix > 0 || anchor == 0 || anchor > now {
            return false;
        }
        // The saved baseline belongs to the clock in effect before migration.
        let zone = self.config.reset_offset;
        let day = self.config.reset_day.unwrap_or(cfg.reset_day);
        let cycle = BillingCycle::for_monthly_reset(zone.date(anchor), day);
        let through_slot = self
            .samples(anchor)
            .filter(|(ts, _)| cycle.contains_date(zone.date(*ts)))
            .fold(0u64, |sum, (_, bucket)| sum.saturating_add(bucket.weighted));
        self.anchor_slot_delta = Some(through_slot.saturating_sub(cal.baseline_weighted_bytes));
        self.calibration = SubscriptionUsageCalibration {
            baseline_used_bytes: cal.calibrated_used_bytes,
            calibrated_at_unix: anchor,
            source: LedgerCalibrationSource::Manual,
            ..Default::default()
        };
        self.calibration = self.calibration_for(now, day, zone);
        true
    }

    fn update_clock(&mut self, reset_day: u8, zone: BillingOffset, now: u64) {
        let reset_day = reset_day.clamp(1, 31);
        if self.calibration.calibrated_at_unix > 0 {
            if self.anchor_slot_delta.is_none() {
                self.anchor_slot_delta = Some(self.anchor_remainder(now));
            }
            if self.config.reset_day != Some(reset_day) || self.config.reset_offset != zone {
                self.calibration = self.calibration_for(now, reset_day, zone);
            }
        }
        self.config.reset_day = Some(reset_day);
        self.config.reset_offset = zone;
    }
}

impl TrafficLedger {
    #[must_use]
    pub fn domain_history_enabled(&self) -> bool {
        self.domain_history_enabled
    }

    pub fn set_domain_history(&mut self, enabled: bool) {
        self.domain_history_enabled = enabled;
        if !enabled {
            for day in self.daily_ranks.values_mut() {
                day.clear_domains();
            }
        }
    }

    /// Resolves the effective billing reset day (`1..=31`) for `subscription_id`:
    /// an explicit usage estimate wins over persisted `record.config.reset_day`,
    /// defaulting to `1` only when neither specifies a reset day.
    #[must_use]
    pub fn effective_reset_day(&self, subscription_id: &str, settings: &AppSettings) -> u8 {
        let scope = AppSettings::rule_scope_key(Some(subscription_id));
        settings
            .usage_estimate(scope)
            .map(|c| c.reset_day)
            .or_else(|| {
                self.subscription_usage
                    .get(scope)
                    .and_then(|r| r.config.reset_day)
            })
            .unwrap_or(1)
            .clamp(1, 31)
    }

    #[must_use]
    pub fn effective_reset_offset(
        &self,
        subscription_id: &str,
        settings: &AppSettings,
    ) -> BillingOffset {
        let scope = AppSettings::rule_scope_key(Some(subscription_id));
        settings
            .usage_estimate(scope)
            .map(|cfg| cfg.reset_offset)
            .or_else(|| {
                self.subscription_usage
                    .get(scope)
                    .map(|rec| rec.config.reset_offset)
            })
            .unwrap_or_default()
    }

    pub fn sync_subscription_clocks(&mut self, settings: &AppSettings, now_unix: u64) -> bool {
        let mut changed = false;
        for (id, cfg) in settings.usage_estimates() {
            let reset_day = cfg.reset_day.clamp(1, 31);
            let record = self.subscription_usage.entry(id.to_owned()).or_default();
            changed |= record.restore_settings_anchor(cfg, now_unix);
            if record.config.reset_day != Some(reset_day)
                || record.config.reset_offset != cfg.reset_offset
            {
                record.update_clock(reset_day, cfg.reset_offset, now_unix);
                changed = true;
            }
        }
        if changed {
            self.schema_version = TRAFFIC_LEDGER_SCHEMA_VERSION;
            self.updated_at_unix = now_unix;
        }
        changed
    }

    /// Records a non-zero traffic delta into the UTC interval containing `now_unix`,
    /// updates the active subscription's post-calibration proxy delta when tracked, and
    /// prunes buckets exceeding 90 days. Returns `true` if the ledger changed.
    pub fn record_delta(
        &mut self,
        now_unix: u64,
        delta: TrafficSplitBytes,
        active_subscription_id: Option<&str>,
    ) -> bool {
        let reset_day = active_subscription_id
            .map(|id| AppSettings::rule_scope_key(Some(id)))
            .and_then(|scope| self.subscription_usage.get(scope))
            .and_then(|r| r.config.reset_day)
            .unwrap_or(1);
        self.record_delta_weighted(
            now_unix,
            delta,
            delta.proxy_total(),
            active_subscription_id,
            reset_day,
        )
    }

    /// Records a non-zero traffic delta together with its multiplier-weighted proxy byte delta.
    ///
    /// Direct, Reject, and Unattributed traffic contribute `0` to `proxy_weighted_bytes` and
    /// therefore never inflate subscription usage. Post-anchor delta only accumulates when a
    /// calibration anchor is set (`calibrated_at_unix > 0`) and `now_unix` remains in the
    /// anchored billing cycle under the caller-provided `reset_day`.
    pub fn record_delta_weighted(
        &mut self,
        now_unix: u64,
        delta: TrafficSplitBytes,
        proxy_weighted_bytes: u64,
        active_subscription_id: Option<&str>,
        reset_day: u8,
    ) -> bool {
        let offset = active_subscription_id
            .and_then(|id| {
                self.subscription_usage
                    .get(AppSettings::rule_scope_key(Some(id)))
            })
            .map(|record| record.config.reset_offset)
            .unwrap_or_default();
        self.record_sample(
            now_unix,
            SampledTrafficDelta {
                split: delta,
                proxy_weighted_bytes,
                ..Default::default()
            },
            active_subscription_id,
            reset_day,
            offset,
            0,
        )
    }

    pub fn record_sample(
        &mut self,
        now_unix: u64,
        sample: SampledTrafficDelta,
        active_subscription_id: Option<&str>,
        reset_day: u8,
        reset_offset: BillingOffset,
        local_offset_seconds: i32,
    ) -> bool {
        self.record_sample_with_local_time(
            now_unix,
            sample,
            active_subscription_id,
            reset_day,
            reset_offset,
            |_| local_offset_seconds,
        )
    }

    pub fn record_sample_with_local_time(
        &mut self,
        now_unix: u64,
        sample: SampledTrafficDelta,
        active_subscription_id: Option<&str>,
        reset_day: u8,
        reset_offset: BillingOffset,
        offset_at: impl Fn(u64) -> i32,
    ) -> bool {
        let pruned = self.prune_with_local_time(now_unix, &offset_at);
        let SampledTrafficDelta {
            split,
            proxy_weighted_bytes,
            correction_milli,
            unclassified_bytes,
            mut ranks,
        } = sample;
        if !self.domain_history_enabled {
            ranks.clear_domains();
        }
        if split.is_zero() && proxy_weighted_bytes == 0 && unclassified_bytes == 0 {
            return pruned > 0;
        }
        let slot = now_unix / SLOT;
        if !split.is_zero() || unclassified_bytes > 0 {
            let bucket = self.intervals.entry(slot).or_default();
            bucket.split.add_assign(split);
            bucket.unclassified_bytes =
                bucket.unclassified_bytes.saturating_add(unclassified_bytes);
        }
        if !ranks.is_empty() {
            let day = local_day(now_unix, offset_at(now_unix));
            self.daily_ranks
                .entry(day)
                .or_default()
                .merge_sample(&ranks);
        }
        if (proxy_weighted_bytes > 0 || split.proxy_total() > 0)
            && let Some(raw_sub_id) = active_subscription_id
        {
            let scope = AppSettings::rule_scope_key(Some(raw_sub_id));
            let record = self.subscription_usage.entry(scope.to_owned()).or_default();
            record.update_clock(reset_day, reset_offset, now_unix);
            let proxy_weighted_bytes =
                record.bill_sample(now_unix, proxy_weighted_bytes, correction_milli);
            let bucket = record.intervals.entry(slot).or_default();
            bucket.upload = bucket.upload.saturating_add(split.proxy_up);
            bucket.download = bucket.download.saturating_add(split.proxy_down);
            bucket.weighted = bucket.weighted.saturating_add(proxy_weighted_bytes);
            if proxy_weighted_bytes > 0 {
                let bytes = record.recent_weighted.entry(now_unix).or_default();
                *bytes = bytes.saturating_add(proxy_weighted_bytes);
            }
            let cal = &mut record.calibration;
            let anchor = cal.calibrated_at_unix;
            if anchor == 0 {
                cal.delta_since_calibration_bytes = 0;
                cal.post_calibration_daily_weighted.clear();
            } else if now_unix >= anchor
                && BillingCycle::for_monthly_reset(reset_offset.date(now_unix), reset_day)
                    .contains_date(reset_offset.date(anchor))
            {
                if slot == anchor / SLOT {
                    let delta = record.anchor_slot_delta.get_or_insert(0);
                    *delta = delta.saturating_add(proxy_weighted_bytes);
                }
                cal.delta_since_calibration_bytes = cal
                    .delta_since_calibration_bytes
                    .saturating_add(proxy_weighted_bytes);
                add_daily_weighted(
                    &mut cal.post_calibration_daily_weighted,
                    reset_offset.day_epoch(now_unix),
                    proxy_weighted_bytes,
                );
            }
        }
        self.schema_version = TRAFFIC_LEDGER_SCHEMA_VERSION;
        self.updated_at_unix = now_unix;
        true
    }

    pub fn prune_older_than_retention(&mut self, now_unix: u64) -> usize {
        self.prune_with_local_time(now_unix, |_| 0)
    }

    pub fn prune_with_local_time(
        &mut self,
        now_unix: u64,
        offset_at: impl Fn(u64) -> i32,
    ) -> usize {
        let first_day = first_retained_day(local_day(now_unix, offset_at(now_unix)));
        let expired = |ts| local_day(ts, offset_at(ts)) < first_day;
        let old_hour = |h: u64| expired(h.saturating_mul(SECS_PER_HOUR));
        let old_slot = |q: u64| expired(q.saturating_mul(SLOT));
        let mut removed = prune_while(&mut self.hourly_buckets, old_hour);
        removed += prune_while(&mut self.intervals, old_slot);
        removed += prune_while(&mut self.daily_ranks, |day| day < first_day);
        for record in self.subscription_usage.values_mut() {
            prune_while(&mut record.recent_weighted, |ts| {
                ts < now_unix.saturating_sub(SLOT)
            });
            removed += prune_while(&mut record.hourly, old_hour);
            removed += prune_while(&mut record.intervals, old_slot);
        }
        removed
    }

    /// Updates usage estimation config for `subscription_id` and clears manual calibration when disabled.
    pub fn configure_subscription(
        &mut self,
        subscription_id: &str,
        config: SubscriptionUsageConfig,
        now_unix: u64,
    ) {
        let record = self
            .subscription_usage
            .entry(subscription_id.to_string())
            .or_default();
        let config = config.normalized();
        record.update_clock(config.reset_day.unwrap_or(1), config.reset_offset, now_unix);
        record.config = config;
        if !record.config.enabled && record.calibration.source == LedgerCalibrationSource::Manual {
            record.calibration = SubscriptionUsageCalibration::default();
            record.anchor_slot_delta = None;
        }
        self.schema_version = TRAFFIC_LEDGER_SCHEMA_VERSION;
        self.updated_at_unix = now_unix;
    }

    /// Anchors a new manual calibration baseline for `subscription_id` at `now_unix`, resetting
    /// `delta_since_calibration_bytes` to `0` and enabling estimation while preserving quota/reset config.
    pub fn calibrate_subscription(
        &mut self,
        subscription_id: &str,
        used_bytes: u64,
        now_unix: u64,
    ) {
        let record = self
            .subscription_usage
            .entry(subscription_id.to_string())
            .or_default();
        let reset_day = record.config.reset_day.unwrap_or(1);
        record.config.enabled = true;
        record.anchor_slot_delta = Some(0);
        record.calibration = SubscriptionUsageCalibration {
            baseline_used_bytes: used_bytes,
            calibrated_at_unix: now_unix,
            delta_since_calibration_bytes: 0,
            cycle_key: Some(record.config.reset_offset.cycle_key(now_unix, reset_day)),
            source: LedgerCalibrationSource::Manual,
            post_calibration_daily_weighted: Vec::new(),
        };
        self.schema_version = TRAFFIC_LEDGER_SCHEMA_VERSION;
        self.updated_at_unix = now_unix;
    }

    /// The provider baseline includes samples through the second the header arrived.
    pub fn anchor_provider_subscription(
        &mut self,
        subscription_id: &str,
        used_bytes: u64,
        reset_day: u8,
        now_unix: u64,
    ) {
        let effective_reset = reset_day.clamp(1, 31);
        let record = self
            .subscription_usage
            .entry(subscription_id.to_string())
            .or_default();
        record.config.enabled = true;
        record.config.reset_day = Some(effective_reset);
        let after_header = record
            .recent_weighted
            .range(now_unix..)
            .take_while(|(ts, _)| **ts / SLOT == now_unix / SLOT)
            .filter(|(ts, _)| **ts > now_unix)
            .fold(0u64, |sum, (_, bytes)| sum.saturating_add(*bytes));
        record.anchor_slot_delta = Some(after_header);
        record.calibration = SubscriptionUsageCalibration {
            baseline_used_bytes: used_bytes,
            calibrated_at_unix: now_unix,
            source: LedgerCalibrationSource::ProviderHeader,
            ..Default::default()
        };
        let updated = self.updated_at_unix.max(now_unix);
        record.calibration =
            record.calibration_for(updated, effective_reset, record.config.reset_offset);
        self.schema_version = TRAFFIC_LEDGER_SCHEMA_VERSION;
        self.updated_at_unix = updated;
    }

    /// Settings may have committed a newer snapshot just before a failed ledger write.
    pub fn reconcile_provider_anchor(
        &mut self,
        sub: &SubscriptionMeta,
        reset_day: u8,
        now_unix: u64,
    ) -> bool {
        let Some(used) = sub.used_bytes else {
            return false;
        };
        let received = sub.userinfo_synced_at_unix.filter(|ts| *ts > 0);
        if let Some(record) = self.subscription_usage.get(&sub.id) {
            let cal = &record.calibration;
            if cal.calibrated_at_unix > 0
                && (cal.source != LedgerCalibrationSource::ProviderHeader
                    || received.is_none_or(|ts| {
                        ts < cal.calibrated_at_unix
                            || (ts == cal.calibrated_at_unix && used == cal.baseline_used_bytes)
                    }))
            {
                return false;
            }
        }
        self.anchor_provider_subscription(&sub.id, used, reset_day, received.unwrap_or(now_unix));
        self.updated_at_unix = now_unix;
        true
    }

    /// Removes persisted usage estimation config/calibration for a deleted subscription.
    pub fn remove_subscription(&mut self, subscription_id: &str) -> bool {
        self.subscription_usage.remove(subscription_id).is_some()
    }

    /// Clears persisted calibration anchors when a subscription's source is replaced,
    /// preserving any user-configured estimation settings (`config`).
    pub fn reset_subscription_calibration(&mut self, subscription_id: &str, now_unix: u64) -> bool {
        let Some(record) = self.subscription_usage.get_mut(subscription_id) else {
            return false;
        };
        record.calibration = SubscriptionUsageCalibration::default();
        record.anchor_slot_delta = None;
        self.schema_version = TRAFFIC_LEDGER_SCHEMA_VERSION;
        self.updated_at_unix = now_unix;
        true
    }

    /// Builds a compact UI-ready aggregation at `now_unix` over retained intervals and subscription configs.
    #[must_use]
    pub fn summarize(
        &self,
        now_unix: u64,
        subscriptions: &[SubscriptionMeta],
        active_subscription_id: Option<&str>,
    ) -> TrafficAccountingSummary {
        self.summarize_inner(now_unix, subscriptions, active_subscription_id, None, |_| 0)
    }

    /// Builds a compact UI-ready aggregation at `now_unix`, honoring per-subscription `reset_day`
    /// from settings.
    #[must_use]
    pub fn summarize_with_settings(
        &self,
        now_unix: u64,
        settings: &AppSettings,
    ) -> TrafficAccountingSummary {
        self.summarize_with_local_time(now_unix, settings, |_| 0)
    }

    #[must_use]
    pub fn summarize_with_local_time(
        &self,
        now_unix: u64,
        settings: &AppSettings,
        offset_at: impl Fn(u64) -> i32,
    ) -> TrafficAccountingSummary {
        self.summarize_inner(
            now_unix,
            &settings.subscriptions,
            settings.active_subscription_id.as_deref(),
            Some(settings),
            offset_at,
        )
    }

    fn summarize_inner(
        &self,
        now_unix: u64,
        subscriptions: &[SubscriptionMeta],
        active_subscription_id: Option<&str>,
        settings: Option<&AppSettings>,
        offset_at: impl Fn(u64) -> i32,
    ) -> TrafficAccountingSummary {
        let local_offset_seconds = offset_at(now_unix);
        let today_day = local_day(now_unix, local_offset_seconds);
        let first_day = first_retained_day(today_day);
        let day_7d_start = today_day.saturating_sub(6);
        let day_30d_start = today_day.saturating_sub(29);

        let mut today = TrafficSplitBytes::default();
        let mut last_7d = TrafficSplitBytes::default();
        let mut last_30d = TrafficSplitBytes::default();
        let mut last_90d = TrafficSplitBytes::default();
        let mut daily_map: BTreeMap<u64, TrafficSplitBytes> = BTreeMap::new();
        let mut retained_hours = BTreeSet::new();
        let mut unclassified_by_day = BTreeMap::new();
        let hourly = self
            .hourly_buckets
            .range(..=now_unix / SECS_PER_HOUR)
            .map(|(&h, &split)| (h * SECS_PER_HOUR, split, 0));
        let intervals = self
            .intervals
            .range(..=now_unix / SLOT)
            .map(|(&q, bucket)| (q * SLOT, bucket.split, bucket.unclassified_bytes));

        for (ts, split, unclassified) in hourly.chain(intervals) {
            let day = local_day(ts, offset_at(ts));
            if day > today_day || day < first_day {
                continue;
            }
            retained_hours.insert(ts / SECS_PER_HOUR);
            if unclassified > 0 {
                let bytes = unclassified_by_day.entry(day).or_insert(0u64);
                *bytes = bytes.saturating_add(unclassified);
            }
            if split.is_zero() {
                continue;
            }
            if day == today_day {
                today.add_assign(split);
            }
            if day >= day_7d_start {
                last_7d.add_assign(split);
            }
            if day >= day_30d_start {
                last_30d.add_assign(split);
            }
            last_90d.add_assign(split);
            daily_map.entry(day).or_default().add_assign(split);
        }

        let daily_history: Vec<DailyTrafficBucket> = daily_map
            .into_iter()
            .map(|(day_epoch, split)| DailyTrafficBucket {
                day_epoch,
                date: format_day_epoch_utc(day_epoch),
                split,
            })
            .collect();

        TrafficAccountingSummary {
            as_of_unix: now_unix,
            today,
            last_7d,
            last_30d,
            last_90d,
            hourly_bucket_count: retained_hours.len(),
            local_offset_seconds,
            unclassified_by_day: unclassified_by_day.into_iter().collect(),
            sampled_rankings: PeriodRankings::summarize(&self.daily_ranks, today_day),
            domain_history_enabled: self.domain_history_enabled,
            daily_history,
            ..self.summarize_plans(now_unix, subscriptions, active_subscription_id, settings)
        }
    }

    #[must_use]
    pub fn summarize_plans_with_settings(
        &self,
        now_unix: u64,
        settings: &AppSettings,
    ) -> TrafficAccountingSummary {
        self.summarize_plans(
            now_unix,
            &settings.subscriptions,
            settings.active_subscription_id.as_deref(),
            Some(settings),
        )
    }

    fn summarize_plans(
        &self,
        now_unix: u64,
        subscriptions: &[SubscriptionMeta],
        active_subscription_id: Option<&str>,
        settings: Option<&AppSettings>,
    ) -> TrafficAccountingSummary {
        let meta_by_id: BTreeMap<&str, &SubscriptionMeta> = subscriptions
            .iter()
            .map(|sub| (sub.id.as_str(), sub))
            .collect();

        let mut subscription_usages = BTreeMap::new();
        let mut subscription_daily_history = BTreeMap::new();
        let empty = SubscriptionUsageRecord::default();
        let ids = self
            .subscription_usage
            .keys()
            .map(String::as_str)
            .chain(meta_by_id.keys().copied())
            .chain(
                settings
                    .into_iter()
                    .flat_map(AppSettings::usage_estimates)
                    .map(|(scope, _)| scope),
            )
            .collect::<std::collections::BTreeSet<_>>();
        for sub_id in ids {
            let record = self.subscription_usage.get(sub_id).unwrap_or(&empty);
            let meta = meta_by_id.get(sub_id).copied();
            let cfg = settings.and_then(|s| s.usage_estimate(sub_id));
            let reset_day = cfg
                .map(|c| c.reset_day)
                .or(record.config.reset_day)
                .unwrap_or(1)
                .clamp(1, 31);
            let zone = cfg.map_or(record.config.reset_offset, |c| c.reset_offset);
            let sub_today = zone.day_epoch(now_unix);
            let cycle = BillingCycle::for_monthly_reset(zone.date(now_unix), reset_day);
            let start = cycle.start.to_unix_days().max(0) as u64;
            let mut cycle_weighted = CycleWeightedBreakdown::default();
            let mut days = BTreeMap::<u64, TrafficSplitBytes>::new();
            let mut first_day = sub_today;
            let mut weekly = 0u64;
            for (ts, bucket) in record.samples(now_unix) {
                let day = zone.day_epoch(ts);
                if day < sub_today.saturating_sub(TRAFFIC_RETENTION_DAYS - 1) {
                    continue;
                }
                days.entry(day).or_default().add_route(
                    TrafficRoute::Proxy,
                    bucket.upload,
                    bucket.download,
                );
                if day >= start {
                    cycle_weighted.total_bytes =
                        cycle_weighted.total_bytes.saturating_add(bucket.weighted);
                    add_daily_weighted(&mut cycle_weighted.daily_bytes, day, bucket.weighted);
                }
                if day >= sub_today.saturating_sub(6) {
                    first_day = first_day.min(day);
                    weekly = weekly.saturating_add(bucket.weighted);
                }
            }
            let avg_daily_proxy_bytes = weekly / (sub_today - first_day + 1);
            subscription_daily_history.insert(
                sub_id.to_owned(),
                days.into_iter()
                    .map(|(day_epoch, split)| DailyTrafficBucket {
                        day_epoch,
                        date: format_day_epoch_utc(day_epoch),
                        split,
                    })
                    .collect(),
            );
            let summary = build_subscription_usage_summary(
                sub_id,
                record,
                meta,
                avg_daily_proxy_bytes,
                now_unix,
                (reset_day, zone),
                cycle_weighted,
            );
            subscription_usages.insert(sub_id.to_owned(), summary);
        }

        let active_scope = AppSettings::rule_scope_key(active_subscription_id);
        let active_subscription_usage = subscription_usages.get(active_scope).cloned();

        TrafficAccountingSummary {
            as_of_unix: now_unix,
            domain_history_enabled: self.domain_history_enabled,
            subscription_daily_history,
            active_subscription_usage,
            subscription_usages,
            ..Default::default()
        }
    }
}

#[derive(Default)]
struct CycleWeightedBreakdown {
    total_bytes: u64,
    daily_bytes: Vec<DailyWeightedBytes>,
}

fn build_subscription_usage_summary(
    subscription_id: &str,
    record: &SubscriptionUsageRecord,
    meta: Option<&SubscriptionMeta>,
    avg_daily_proxy_bytes: u64,
    now_unix: u64,
    (reset_day, zone): (u8, BillingOffset),
    cycle_weighted: CycleWeightedBreakdown,
) -> SubscriptionUsageSummary {
    let CycleWeightedBreakdown {
        total_bytes: cycle_weighted_proxy_bytes,
        daily_bytes: cycle_daily_weighted_bytes,
    } = cycle_weighted;
    let mut config = record.config.clone().normalized();
    config.reset_day = Some(reset_day);
    config.reset_offset = zone;
    let current_cycle_key = zone.cycle_key(now_unix, reset_day);
    let calibration = record.calibration_for(now_unix, reset_day, zone);
    let calibration_in_current_cycle = calibration.cycle_key.as_ref() == Some(&current_cycle_key);

    let effective_quota_bytes = config
        .quota_bytes
        .or_else(|| meta.and_then(|m| m.total_bytes).filter(|&b| b > 0));
    let estimated_used_bytes = if calibration_in_current_cycle {
        calibration
            .baseline_used_bytes
            .saturating_add(calibration.delta_since_calibration_bytes)
    } else if calibration.calibrated_at_unix > 0 {
        cycle_weighted_proxy_bytes
    } else {
        let meta_stale_cycle = meta
            .and_then(|m| m.userinfo_synced_at_unix)
            .is_some_and(|ts| zone.cycle_key(ts, reset_day) != current_cycle_key);
        if meta_stale_cycle {
            cycle_weighted_proxy_bytes
        } else {
            meta.and_then(|m| m.used_bytes)
                .unwrap_or(cycle_weighted_proxy_bytes)
        }
    };
    let remaining_bytes =
        effective_quota_bytes.map(|quota| quota.saturating_sub(estimated_used_bytes));
    let usage_ratio = effective_quota_bytes.map(|quota| estimated_used_bytes as f64 / quota as f64);
    let estimated_days_remaining = remaining_bytes.and_then(|rem| {
        if rem == 0 {
            Some(0)
        } else {
            rem.checked_div(avg_daily_proxy_bytes)
        }
    });

    SubscriptionUsageSummary {
        subscription_id: subscription_id.to_string(),
        config,
        calibration,
        effective_quota_bytes,
        estimated_used_bytes,
        remaining_bytes,
        usage_ratio,
        avg_daily_proxy_bytes,
        estimated_days_remaining,
        current_cycle_key: Some(current_cycle_key),
        cycle_weighted_proxy_bytes,
        cycle_daily_weighted_bytes,
        calibration_in_current_cycle,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ConnCursor {
    upload: u64,
    download: u64,
    category: TrafficCategory,
}

/// Pending fallback when short-lived connections closed between two `/connections` polls
/// in `Rule` mode without an unambiguous disappeared-connection route.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PendingStatisticsFallback {
    base_delta: TrafficSplitBytes,
    unattributed_up: u64,
    unattributed_down: u64,
    fallback_category: TrafficCategory,
}

/// Split traffic bytes paired with the multiplier-weighted proxy bytes for the same sample.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SampledTrafficDelta {
    pub split: TrafficSplitBytes,
    pub proxy_weighted_bytes: u64,
    // Exact sample = whole bytes + this signed fraction, independent of the sampler's prior polls.
    correction_milli: i64,
    pub unclassified_bytes: u64,
    ranks: SampleRanks,
}

/// Pending fallback carrying both raw split bytes and already-computed weighted proxy bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WeightedPendingStatisticsFallback {
    pending: PendingStatisticsFallback,
    sampled: SampledTrafficDelta,
}

/// Weighted output of sampling one `/connections` snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WeightedConnectionSampleOutcome {
    Complete(SampledTrafficDelta),
    NeedsStatisticsFallback(WeightedPendingStatisticsFallback),
}

/// Output of sampling one `/connections` snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionSampleOutcome {
    /// Attribution completed directly from `/connections` (zero extra RPCs needed).
    Complete(TrafficSplitBytes),
    /// Short-lived traffic closed between polls in `Rule` mode; caller may optionally query
    /// `GET /statistics` and pass the result to [`TrafficSampler::resolve_with_statistics`].
    NeedsStatisticsFallback(PendingStatisticsFallback),
}

/// Stateful per-core-process sampler converting `/connections` snapshots into exact
/// proxy/direct byte deltas without double-counting across polls or core restarts.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TrafficSampler {
    prev_totals: Option<(u64, u64)>,
    prev_conns: BTreeMap<String, ConnCursor>,
    #[serde(default)]
    weighted_carry: Option<u32>,
    /// Cumulative bytes attributed for the current core lifetime, used to diff `/statistics`.
    core_attributed_direct: (u64, u64),
    core_attributed_reject: (u64, u64),
    core_attributed_dns: (u64, u64),
    /// Per-tick over-attributed bytes when active connection counters temporarily run ahead
    /// of global totals; canceled by subsequent global catch-up instead of leaking to proxy.
    skew_debt: (u64, u64),
}

impl TrafficSampler {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Resets live per-process cursors when the supervised `meow` core stops or restarts.
    pub fn reset_for_core_restart(&mut self) {
        self.prev_totals = None;
        self.prev_conns.clear();
        self.weighted_carry = None;
        self.core_attributed_direct = (0, 0);
        self.core_attributed_reject = (0, 0);
        self.core_attributed_dns = (0, 0);
        self.skew_debt = (0, 0);
    }

    /// Ingests one `/connections` snapshot under `mode`.
    ///
    /// Automatically detects core counter resets (`upload_total` or `download_total` decreasing)
    /// so traffic after an unexpected restart is never lost or underflowed.
    pub fn sample_connections(
        &mut self,
        snap: &ConnectionsSnapshot,
        mode: OutboundMode,
    ) -> ConnectionSampleOutcome {
        match self.sample_connections_weighted(snap, mode, None) {
            WeightedConnectionSampleOutcome::Complete(d) => {
                ConnectionSampleOutcome::Complete(d.split)
            }
            WeightedConnectionSampleOutcome::NeedsStatisticsFallback(p) => {
                ConnectionSampleOutcome::NeedsStatisticsFallback(p.pending)
            }
        }
    }

    /// Ingests one `/connections` snapshot under `mode` and computes both raw proxy/direct deltas
    /// and multiplier-weighted proxy bytes (strictly excluding `Direct`, `Reject`, and `Unattributed`).
    pub fn sample_connections_weighted(
        &mut self,
        snap: &ConnectionsSnapshot,
        mode: OutboundMode,
        usage_cfg: Option<&StatsUsageConfig>,
    ) -> WeightedConnectionSampleOutcome {
        self.sample_with_history(snap, mode, usage_cfg, false)
    }

    pub fn sample_with_history(
        &mut self,
        snap: &ConnectionsSnapshot,
        mode: OutboundMode,
        usage_cfg: Option<&StatsUsageConfig>,
        include_domains: bool,
    ) -> WeightedConnectionSampleOutcome {
        if let Some((prev_u, prev_d)) = self.prev_totals
            && (snap.upload_total < prev_u || snap.download_total < prev_d)
        {
            self.reset_for_core_restart();
        }

        let (prev_total_u, prev_total_d) = self.prev_totals.unwrap_or((0, 0));
        let total_du = snap.upload_total.saturating_sub(prev_total_u);
        let total_dd = snap.download_total.saturating_sub(prev_total_d);

        let mut deduped: BTreeMap<&str, (&ConnectionEntry, u64, u64)> = BTreeMap::new();
        for conn in &snap.connections {
            let id = conn.id.trim();
            if id.is_empty() {
                continue;
            }
            deduped
                .entry(id)
                .and_modify(|(entry, up, down)| {
                    *up = (*up).max(conn.upload);
                    *down = (*down).max(conn.download);
                    if entry.chains.is_empty() && !conn.chains.is_empty() {
                        *entry = conn;
                    }
                })
                .or_insert((conn, conn.upload, conn.download));
        }

        let mut next_conns = BTreeMap::new();
        let mut base_delta = TrafficSplitBytes::default();
        let mut base_proxy_weighted_bytes = 0u64;
        let initial_carry = self
            .weighted_carry
            .unwrap_or_else(NodeMultiplier::initial_carry)
            % MULTIPLIER_SCALE;
        let mut carry = initial_carry;
        let mut active_reject_up = 0u64;
        let mut active_reject_down = 0u64;
        let mut active_unattributed_up = 0u64;
        let mut active_unattributed_down = 0u64;
        let mut active_dns_up = 0u64;
        let mut active_dns_down = 0u64;
        let mut active_routes = RouteAccumulator::default();

        let mut ranks = SampleRanks::default();
        for (id, (conn, upload, download)) in deduped {
            let chains = conn.chains.as_slice();
            let (category, leaf_node) = classify_chains(chains);
            let (du, dd) = match self.prev_conns.get(id) {
                Some(prev) if upload < prev.upload || download < prev.download => {
                    (upload, download)
                }
                Some(prev) => (upload - prev.upload, download - prev.download),
                None => (upload, download),
            };
            if du > 0 || dd > 0 {
                ranks.observe(
                    conn,
                    category,
                    leaf_node,
                    du.saturating_add(dd),
                    include_domains,
                );
                match category {
                    TrafficCategory::Proxy => {
                        base_delta.add_route(TrafficRoute::Proxy, du, dd);
                        let raw_total = du.saturating_add(dd);
                        let mult = match (usage_cfg, leaf_node) {
                            (Some(cfg), Some(leaf)) => resolve_node_multiplier(leaf, cfg).0,
                            _ => NodeMultiplier::ONE,
                        };
                        let (billed, remainder) = mult.apply_bytes_with_carry(raw_total, carry);
                        carry = remainder;
                        base_proxy_weighted_bytes =
                            base_proxy_weighted_bytes.saturating_add(billed);
                        active_routes.observe(TrafficCategory::Proxy);
                    }
                    TrafficCategory::Direct => {
                        base_delta.add_route(TrafficRoute::Direct, du, dd);
                        active_routes.observe(TrafficCategory::Direct);
                    }
                    TrafficCategory::Reject => {
                        active_reject_up = active_reject_up.saturating_add(du);
                        active_reject_down = active_reject_down.saturating_add(dd);
                        active_routes.observe(TrafficCategory::Reject);
                    }
                    TrafficCategory::Unattributed => {
                        active_unattributed_up = active_unattributed_up.saturating_add(du);
                        active_unattributed_down = active_unattributed_down.saturating_add(dd);
                        if chains
                            .iter()
                            .map(|h| h.trim())
                            .find(|h| !h.is_empty())
                            .is_some_and(|leaf| leaf.eq_ignore_ascii_case("DNS"))
                        {
                            active_dns_up = active_dns_up.saturating_add(du);
                            active_dns_down = active_dns_down.saturating_add(dd);
                        }
                        active_routes.observe(TrafficCategory::Unattributed);
                    }
                }
            }
            next_conns.insert(
                id.to_owned(),
                ConnCursor {
                    upload,
                    download,
                    category,
                },
            );
        }

        let mut disappeared_routes = RouteAccumulator::default();
        for (id, prev) in &self.prev_conns {
            if !next_conns.contains_key(id) {
                disappeared_routes.observe(prev.category);
            }
        }

        self.prev_totals = Some((snap.upload_total, snap.download_total));
        self.prev_conns = next_conns;

        let accounted_du = base_delta
            .total_up()
            .saturating_add(active_reject_up)
            .saturating_add(active_unattributed_up);
        let accounted_dd = base_delta
            .total_down()
            .saturating_add(active_reject_down)
            .saturating_add(active_unattributed_down);
        let unattributed_up = reconcile_skew(total_du, accounted_du, &mut self.skew_debt.0);
        let unattributed_down = reconcile_skew(total_dd, accounted_dd, &mut self.skew_debt.1);

        self.core_attributed_direct.0 = self
            .core_attributed_direct
            .0
            .saturating_add(base_delta.direct_up);
        self.core_attributed_direct.1 = self
            .core_attributed_direct
            .1
            .saturating_add(base_delta.direct_down);
        self.core_attributed_reject.0 = self
            .core_attributed_reject
            .0
            .saturating_add(active_reject_up);
        self.core_attributed_reject.1 = self
            .core_attributed_reject
            .1
            .saturating_add(active_reject_down);
        self.core_attributed_dns.0 = self.core_attributed_dns.0.saturating_add(active_dns_up);
        self.core_attributed_dns.1 = self.core_attributed_dns.1.saturating_add(active_dns_down);

        self.weighted_carry = Some(carry);
        let mut sampled = SampledTrafficDelta {
            split: base_delta,
            proxy_weighted_bytes: base_proxy_weighted_bytes,
            correction_milli: i64::from(carry) - i64::from(initial_carry),
            unclassified_bytes: active_unattributed_up.saturating_add(active_unattributed_down),
            ranks,
        };
        if unattributed_up == 0 && unattributed_down == 0 {
            return WeightedConnectionSampleOutcome::Complete(sampled);
        }

        match mode {
            OutboundMode::Direct => {
                sampled
                    .split
                    .add_route(TrafficRoute::Direct, unattributed_up, unattributed_down);
                self.core_attributed_direct.0 = self
                    .core_attributed_direct
                    .0
                    .saturating_add(unattributed_up);
                self.core_attributed_direct.1 = self
                    .core_attributed_direct
                    .1
                    .saturating_add(unattributed_down);
                WeightedConnectionSampleOutcome::Complete(sampled)
            }
            OutboundMode::Global => {
                sampled
                    .split
                    .add_route(TrafficRoute::Proxy, unattributed_up, unattributed_down);
                let extra = unattributed_up.saturating_add(unattributed_down);
                sampled.proxy_weighted_bytes = base_proxy_weighted_bytes.saturating_add(extra);
                WeightedConnectionSampleOutcome::Complete(sampled)
            }
            OutboundMode::Rule => {
                let fallback_category = disappeared_routes
                    .single_category()
                    .or_else(|| active_routes.single_category())
                    .unwrap_or(TrafficCategory::Proxy);
                WeightedConnectionSampleOutcome::NeedsStatisticsFallback(
                    WeightedPendingStatisticsFallback {
                        pending: PendingStatisticsFallback {
                            base_delta,
                            unattributed_up,
                            unattributed_down,
                            fallback_category,
                        },
                        sampled,
                    },
                )
            }
        }
    }

    /// Completes weighted attribution for short-lived connections using `/statistics`.
    pub fn resolve_with_statistics_weighted(
        &mut self,
        pending: WeightedPendingStatisticsFallback,
        stats: Option<&StatisticsSnapshot>,
    ) -> SampledTrafficDelta {
        let mut sample = pending.sampled;
        let base_proxy_raw = sample.split.proxy_total();
        let before = self.core_attributed_dns;
        sample.split = self.resolve_with_statistics(pending.pending, stats);
        let extra_proxy_raw = sample.split.proxy_total().saturating_sub(base_proxy_raw);
        sample.proxy_weighted_bytes = sample.proxy_weighted_bytes.saturating_add(extra_proxy_raw);
        let extra = if stats.is_none_or(|s| s.proxies.is_empty())
            && pending.pending.fallback_category == TrafficCategory::Unattributed
        {
            pending
                .pending
                .unattributed_up
                .saturating_add(pending.pending.unattributed_down)
        } else {
            self.core_attributed_dns
                .0
                .saturating_sub(before.0)
                .saturating_add(self.core_attributed_dns.1.saturating_sub(before.1))
        };
        sample.unclassified_bytes = sample.unclassified_bytes.saturating_add(extra);
        sample
    }

    /// Completes attribution for short-lived connections using an optional `/statistics` snapshot.
    ///
    /// Uses the unique `DIRECT`/`PASS*`/`COMPATIBLE`, `REJECT*`/`BLOCK`, and `DNS` keys in
    /// `stats.proxies` rather than summing all proxy groups so group+leaf chains can never double-count.
    pub fn resolve_with_statistics(
        &mut self,
        pending: PendingStatisticsFallback,
        stats: Option<&StatisticsSnapshot>,
    ) -> TrafficSplitBytes {
        let mut delta = pending.base_delta;
        if let Some(stats) = stats
            && !stats.proxies.is_empty()
        {
            let mut stats_direct_up = 0u64;
            let mut stats_direct_down = 0u64;
            let mut stats_reject_up = 0u64;
            let mut stats_reject_down = 0u64;
            let mut stats_dns_up = 0u64;
            let mut stats_dns_down = 0u64;
            for (name, totals) in &stats.proxies {
                match classify_proxy_name(name) {
                    TrafficCategory::Direct => {
                        stats_direct_up = stats_direct_up.saturating_add(totals.upload);
                        stats_direct_down = stats_direct_down.saturating_add(totals.download);
                    }
                    TrafficCategory::Reject => {
                        stats_reject_up = stats_reject_up.saturating_add(totals.upload);
                        stats_reject_down = stats_reject_down.saturating_add(totals.download);
                    }
                    TrafficCategory::Unattributed if name.trim().eq_ignore_ascii_case("DNS") => {
                        stats_dns_up = stats_dns_up.saturating_add(totals.upload);
                        stats_dns_down = stats_dns_down.saturating_add(totals.download);
                    }
                    TrafficCategory::Proxy | TrafficCategory::Unattributed => {}
                }
            }

            let direct_up = stats_direct_up
                .saturating_sub(self.core_attributed_direct.0)
                .min(pending.unattributed_up);
            let direct_down = stats_direct_down
                .saturating_sub(self.core_attributed_direct.1)
                .min(pending.unattributed_down);

            let rem_after_direct_up = pending.unattributed_up.saturating_sub(direct_up);
            let rem_after_direct_down = pending.unattributed_down.saturating_sub(direct_down);

            let reject_up = stats_reject_up
                .saturating_sub(self.core_attributed_reject.0)
                .min(rem_after_direct_up);
            let reject_down = stats_reject_down
                .saturating_sub(self.core_attributed_reject.1)
                .min(rem_after_direct_down);

            let rem_after_reject_up = rem_after_direct_up.saturating_sub(reject_up);
            let rem_after_reject_down = rem_after_direct_down.saturating_sub(reject_down);

            let dns_up = stats_dns_up
                .saturating_sub(self.core_attributed_dns.0)
                .min(rem_after_reject_up);
            let dns_down = stats_dns_down
                .saturating_sub(self.core_attributed_dns.1)
                .min(rem_after_reject_down);

            let proxy_up = rem_after_reject_up.saturating_sub(dns_up);
            let proxy_down = rem_after_reject_down.saturating_sub(dns_down);

            delta.add_route(TrafficRoute::Direct, direct_up, direct_down);
            delta.add_route(TrafficRoute::Proxy, proxy_up, proxy_down);
            self.core_attributed_direct.0 = self.core_attributed_direct.0.saturating_add(direct_up);
            self.core_attributed_direct.1 =
                self.core_attributed_direct.1.saturating_add(direct_down);
            self.core_attributed_reject.0 = self.core_attributed_reject.0.saturating_add(reject_up);
            self.core_attributed_reject.1 =
                self.core_attributed_reject.1.saturating_add(reject_down);
            self.core_attributed_dns.0 = self.core_attributed_dns.0.saturating_add(dns_up);
            self.core_attributed_dns.1 = self.core_attributed_dns.1.saturating_add(dns_down);
            return delta;
        }

        self.apply_unattributed(
            &mut delta,
            pending.fallback_category,
            pending.unattributed_up,
            pending.unattributed_down,
        );
        delta
    }

    fn apply_unattributed(
        &mut self,
        delta: &mut TrafficSplitBytes,
        category: TrafficCategory,
        up: u64,
        down: u64,
    ) {
        match category {
            TrafficCategory::Proxy => delta.add_route(TrafficRoute::Proxy, up, down),
            TrafficCategory::Direct => {
                delta.add_route(TrafficRoute::Direct, up, down);
                self.core_attributed_direct.0 = self.core_attributed_direct.0.saturating_add(up);
                self.core_attributed_direct.1 = self.core_attributed_direct.1.saturating_add(down);
            }
            TrafficCategory::Reject => {
                self.core_attributed_reject.0 = self.core_attributed_reject.0.saturating_add(up);
                self.core_attributed_reject.1 = self.core_attributed_reject.1.saturating_add(down);
            }
            TrafficCategory::Unattributed => {}
        }
    }
}

fn reconcile_skew(global_delta: u64, accounted_delta: u64, debt: &mut u64) -> u64 {
    if accounted_delta > global_delta {
        *debt = debt.saturating_add(accounted_delta - global_delta);
        0
    } else {
        let surplus = global_delta - accounted_delta;
        let canceled = surplus.min(*debt);
        *debt -= canceled;
        surplus - canceled
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct RouteAccumulator {
    seen_proxy: bool,
    seen_direct: bool,
    seen_reject: bool,
    seen_unattributed: bool,
}

impl RouteAccumulator {
    fn observe(&mut self, category: TrafficCategory) {
        match category {
            TrafficCategory::Proxy => self.seen_proxy = true,
            TrafficCategory::Direct => self.seen_direct = true,
            TrafficCategory::Reject => self.seen_reject = true,
            TrafficCategory::Unattributed => self.seen_unattributed = true,
        }
    }

    const fn single_category(self) -> Option<TrafficCategory> {
        match (
            self.seen_proxy,
            self.seen_direct,
            self.seen_reject,
            self.seen_unattributed,
        ) {
            (true, false, false, false) => Some(TrafficCategory::Proxy),
            (false, true, false, false) => Some(TrafficCategory::Direct),
            (false, false, true, false) => Some(TrafficCategory::Reject),
            (false, false, false, true) => Some(TrafficCategory::Unattributed),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{ConnectionMetadata, ProxyTrafficTotals};

    fn make_conn(id: &str, chains: &[&str], upload: u64, download: u64) -> ConnectionEntry {
        ConnectionEntry {
            id: id.into(),
            metadata: ConnectionMetadata::default(),
            upload,
            download,
            start: String::new(),
            chains: chains.iter().map(|s| (*s).to_string()).collect(),
            rule: String::new(),
            rule_payload: String::new(),
            down_speed: 0,
            up_speed: 0,
        }
    }

    #[test]
    fn sampler_fractional_multiplier_keeps_remainder_across_idle_polls() {
        let cfg = StatsUsageConfig::default();
        for (node, counters, expected) in [
            ("香港 0.5倍率 2号", [511, 511, 1_024], 512),
            ("东京 0.25x", [1, 2, 3], 1),
        ] {
            let mut sampler = TrafficSampler::new();
            let mut raw = 0;
            let mut billed = 0;
            for download in counters {
                let chains = if download == raw { vec![] } else { vec![node] };
                let snap = ConnectionsSnapshot {
                    rates_sampled: false,
                    upload_total: 0,
                    download_total: download,
                    memory: 0,
                    connections: vec![make_conn("proxy", &chains, 0, download)],
                };
                let WeightedConnectionSampleOutcome::Complete(sample) =
                    sampler.sample_connections_weighted(&snap, OutboundMode::Rule, Some(&cfg))
                else {
                    panic!("all bytes belong to the open connection");
                };
                raw += sample.split.proxy_total();
                billed += sample.proxy_weighted_bytes;
                assert_eq!(raw, download);
                assert_eq!(
                    billed,
                    resolve_node_multiplier(node, &cfg).0.apply_bytes(raw)
                );
            }
            assert_eq!(billed, expected);
        }
    }

    #[test]
    fn sampler_fractional_multiplier_counts_new_bytes_after_connection_id_reuse() {
        let cfg = StatsUsageConfig::default();
        let mut sampler = TrafficSampler::new();
        for (total, download, expected) in [(3, 3, 2), (4, 1, 0), (5, 2, 1)] {
            let snap = ConnectionsSnapshot {
                rates_sampled: false,
                upload_total: 0,
                download_total: total,
                memory: 0,
                connections: vec![make_conn("reused", &["香港 0.5x"], 0, download)],
            };
            let WeightedConnectionSampleOutcome::Complete(sample) =
                sampler.sample_connections_weighted(&snap, OutboundMode::Rule, Some(&cfg))
            else {
                panic!("all bytes belong to the open connection");
            };
            assert_eq!(sample.proxy_weighted_bytes, expected);
        }
    }

    #[test]
    fn sampler_fractional_multiplier_rounds_short_connections_together() {
        let snapshot = ConnectionsSnapshot {
            download_total: 1024,
            connections: (0..1024)
                .map(|i| make_conn(&i.to_string(), &["香港 0.5x"], 0, 1))
                .collect(),
            ..Default::default()
        };
        let WeightedConnectionSampleOutcome::Complete(sample) = TrafficSampler::new()
            .sample_connections_weighted(
                &snapshot,
                OutboundMode::Rule,
                Some(&StatsUsageConfig::default()),
            )
        else {
            panic!("all bytes belong to open connections");
        };
        assert_eq!(sample.split.proxy_total(), 1024);
        assert_eq!(sample.proxy_weighted_bytes, 512);
    }

    #[test]
    fn sampler_fractional_multiplier_starts_each_billing_cycle_independently() {
        let mut ledger = TrafficLedger::default();
        let mut sampler = TrafficSampler::new();
        let sub = SubscriptionMeta {
            id: "sub".into(),
            ..Default::default()
        };
        let cfg = StatsUsageConfig::default();
        let reset = 1_767_225_600; // 2026-01-01 UTC
        for (now, total) in [(reset - 1, 1), (reset, 2), (reset + 1, 3)] {
            let snap = ConnectionsSnapshot {
                download_total: total,
                connections: vec![make_conn("node", &["香港 0.5x"], 0, total)],
                ..Default::default()
            };
            let WeightedConnectionSampleOutcome::Complete(sample) =
                sampler.sample_connections_weighted(&snap, OutboundMode::Rule, Some(&cfg))
            else {
                panic!("no closed connections");
            };
            ledger.record_sample(now, sample, Some(&sub.id), 1, BillingOffset::default(), 0);
            let summary = ledger.summarize(now, std::slice::from_ref(&sub), Some(&sub.id));
            assert_eq!(
                summary.subscription_usages["sub"].cycle_weighted_proxy_bytes,
                1
            );
        }
    }

    #[test]
    fn sampler_splits_active_proxy_and_direct_deltas_and_handles_core_restart() {
        let mut sampler = TrafficSampler::new();

        // Poll 1: one proxy connection + one direct connection.
        let snap1 = ConnectionsSnapshot {
            rates_sampled: false,
            upload_total: 400,
            download_total: 1_500,
            memory: 0,
            connections: vec![
                make_conn("c-proxy", &["HK-01", "PROXY"], 300, 1_000),
                make_conn("c-direct", &["DIRECT"], 100, 500),
            ],
        };
        let out1 = sampler.sample_connections(&snap1, OutboundMode::Rule);
        assert_eq!(
            out1,
            ConnectionSampleOutcome::Complete(TrafficSplitBytes {
                proxy_up: 300,
                proxy_down: 1_000,
                direct_up: 100,
                direct_down: 500,
            })
        );

        // Poll 2: both connections advance; only incremental deltas are emitted.
        let snap2 = ConnectionsSnapshot {
            rates_sampled: false,
            upload_total: 900,
            download_total: 2_600,
            memory: 0,
            connections: vec![
                make_conn("c-proxy", &["HK-01", "PROXY"], 700, 1_900),
                make_conn("c-direct", &["DIRECT"], 200, 700),
            ],
        };
        let out2 = sampler.sample_connections(&snap2, OutboundMode::Rule);
        assert_eq!(
            out2,
            ConnectionSampleOutcome::Complete(TrafficSplitBytes {
                proxy_up: 400,
                proxy_down: 900,
                direct_up: 100,
                direct_down: 200,
            })
        );

        // Poll 3: core restarted unexpectedly (totals dropped below previous snapshot).
        let snap3 = ConnectionsSnapshot {
            rates_sampled: false,
            upload_total: 50,
            download_total: 250,
            memory: 0,
            connections: vec![make_conn("c-new", &["JP-01", "PROXY"], 50, 250)],
        };
        let out3 = sampler.sample_connections(&snap3, OutboundMode::Rule);
        assert_eq!(
            out3,
            ConnectionSampleOutcome::Complete(TrafficSplitBytes {
                proxy_up: 50,
                proxy_down: 250,
                direct_up: 0,
                direct_down: 0,
            })
        );
    }

    #[test]
    fn sampler_attributes_short_lived_connections_via_statistics_fallback() {
        let mut sampler = TrafficSampler::new();

        // Short-lived DIRECT + Proxy traffic both opened & closed between polls.
        let snap = ConnectionsSnapshot {
            rates_sampled: false,
            upload_total: 1_500,
            download_total: 5_000,
            memory: 0,
            connections: vec![],
        };
        let pending = match sampler.sample_connections(&snap, OutboundMode::Rule) {
            ConnectionSampleOutcome::NeedsStatisticsFallback(p) => p,
            other => panic!("expected NeedsStatisticsFallback, got {other:?}"),
        };

        let mut proxies = BTreeMap::new();
        proxies.insert(
            "DIRECT".into(),
            ProxyTrafficTotals {
                upload: 500,
                download: 1_000,
            },
        );
        // Even if stats lists both group + leaf for proxy, DIRECT subtraction avoids double counting.
        proxies.insert(
            "HK-01".into(),
            ProxyTrafficTotals {
                upload: 1_000,
                download: 4_000,
            },
        );
        proxies.insert(
            "PROXY".into(),
            ProxyTrafficTotals {
                upload: 1_000,
                download: 4_000,
            },
        );
        let stats = StatisticsSnapshot {
            upload_total: 1_500,
            download_total: 5_000,
            proxies,
        };

        let delta = sampler.resolve_with_statistics(pending, Some(&stats));
        assert_eq!(
            delta,
            TrafficSplitBytes {
                proxy_up: 1_000,
                proxy_down: 4_000,
                direct_up: 500,
                direct_down: 1_000,
            }
        );
    }

    #[test]
    fn sampler_does_not_misattribute_short_lived_direct_traffic_when_proxy_conn_just_closed() {
        let mut sampler = TrafficSampler::new();

        // Poll 1: active proxy connection visible.
        let snap1 = ConnectionsSnapshot {
            rates_sampled: false,
            upload_total: 2_048,
            download_total: 4_096,
            memory: 0,
            connections: vec![make_conn(
                "c-proxy",
                &["Local-Proxy-Node", "PROXY"],
                2_048,
                4_096,
            )],
        };
        assert_eq!(
            sampler.sample_connections(&snap1, OutboundMode::Rule),
            ConnectionSampleOutcome::Complete(TrafficSplitBytes {
                proxy_up: 2_048,
                proxy_down: 4_096,
                direct_up: 0,
                direct_down: 0,
            })
        );

        // Poll 2: proxy connection closed (0 extra bytes), while a short-lived DIRECT connection
        // opened and closed between polls with 1024 up / 4096 down.
        let snap2 = ConnectionsSnapshot {
            rates_sampled: false,
            upload_total: 3_072,
            download_total: 8_192,
            memory: 0,
            connections: vec![],
        };
        let pending = match sampler.sample_connections(&snap2, OutboundMode::Rule) {
            ConnectionSampleOutcome::NeedsStatisticsFallback(p) => p,
            other => panic!(
                "must request statistics fallback instead of guessing disappeared proxy route: {other:?}"
            ),
        };

        let mut proxies = BTreeMap::new();
        proxies.insert(
            "Local-Proxy-Node".into(),
            ProxyTrafficTotals {
                upload: 2_048,
                download: 4_096,
            },
        );
        proxies.insert(
            "DIRECT".into(),
            ProxyTrafficTotals {
                upload: 1_024,
                download: 4_096,
            },
        );
        let stats = StatisticsSnapshot {
            upload_total: 3_072,
            download_total: 8_192,
            proxies,
        };
        let delta = sampler.resolve_with_statistics(pending, Some(&stats));
        assert_eq!(
            delta,
            TrafficSplitBytes {
                proxy_up: 0,
                proxy_down: 0,
                direct_up: 1_024,
                direct_down: 4_096,
            }
        );
    }

    #[test]
    fn ranks_and_time_buckets_expire_at_the_same_local_midnight() {
        for (then, now) in [(19_800, 19_800), (-14_400, -18_000)] {
            let first_day = 20_000;
            let start = (first_day * SECS_PER_DAY).saturating_add_signed(-i64::from(then));
            let end = ((first_day + 90) * SECS_PER_DAY).saturating_add_signed(-i64::from(now));
            let offset = |ts| if ts < start + SECS_PER_DAY { then } else { now };
            let mut ledger = TrafficLedger::default();
            ledger.set_domain_history(true);
            let mut conn = make_conn("conn", &["proxy"], 0, 100);
            conn.metadata.host = "edge.example".into();
            let snap = ConnectionsSnapshot {
                connections: vec![conn],
                download_total: 100,
                ..Default::default()
            };
            let WeightedConnectionSampleOutcome::Complete(sample) =
                TrafficSampler::new().sample_with_history(&snap, OutboundMode::Rule, None, true)
            else {
                panic!("unexpected fallback");
            };
            ledger.record_sample_with_local_time(
                start,
                sample,
                Some("sub"),
                1,
                Default::default(),
                offset,
            );
            ledger.hourly_buckets.insert(
                start.div_ceil(SECS_PER_HOUR),
                TrafficSplitBytes {
                    direct_down: 20,
                    ..Default::default()
                },
            );
            assert_eq!(ledger.prune_with_local_time(end - 1, offset), 0);
            let summary =
                ledger.summarize_with_local_time(end - 1, &AppSettings::default(), offset);
            let rank = &summary.sampled_rankings[&StatsRange::Days90].domains;
            assert_eq!(rank.items[0].name, "edge.example");
            assert_eq!(summary.last_90d.proxy_down, 100);
            assert_eq!(summary.last_90d.direct_down, 20);
            assert_eq!(ledger.prune_with_local_time(end, offset), 4);
            assert!(ledger.daily_ranks.is_empty());
            assert!(ledger.hourly_buckets.is_empty());
            assert!(ledger.intervals.is_empty());
            assert!(ledger.subscription_usage["sub"].intervals.is_empty());
        }
    }

    #[test]
    fn ledger_prunes_buckets_older_than_90_days_and_preserves_calibration_and_deltas() {
        let now_unix = 1_796_390_400; // 2026-12-04T12:00:00Z
        let now_hour = now_unix / SECS_PER_HOUR;

        let mut ledger = TrafficLedger::default();
        ledger.hourly_buckets.insert(
            now_hour - TRAFFIC_RETENTION_HOURS - 1,
            TrafficSplitBytes {
                proxy_up: 9_999,
                proxy_down: 9_999,
                direct_up: 1_111,
                direct_down: 1_111,
            },
        );
        ledger.hourly_buckets.insert(
            now_hour - 10 * 24,
            TrafficSplitBytes {
                proxy_up: 1_000,
                proxy_down: 2_000,
                direct_up: 500,
                direct_down: 500,
            },
        );

        ledger.configure_subscription(
            "sub-1",
            SubscriptionUsageConfig {
                enabled: true,
                quota_bytes: Some(100_000),
                reset_day: Some(15),
                reset_offset: Default::default(),
            },
            now_unix,
        );
        ledger.calibrate_subscription("sub-1", 40_000, now_unix);

        // Record today's split traffic: only proxy bytes increment calibration delta.
        let changed = ledger.record_delta(
            now_unix + 60,
            TrafficSplitBytes {
                proxy_up: 2_000,
                proxy_down: 8_000,
                direct_up: 3_000,
                direct_down: 7_000,
            },
            Some("sub-1"),
        );
        assert!(changed);
        assert!(
            !ledger
                .hourly_buckets
                .contains_key(&(now_hour - TRAFFIC_RETENTION_HOURS - 1)),
            "bucket older than 90 days must be pruned"
        );
        assert!(
            ledger.hourly_buckets.contains_key(&(now_hour - 10 * 24)),
            "bucket within 90 days must be retained"
        );

        let subs = vec![SubscriptionMeta {
            id: "sub-1".into(),
            name: "Main".into(),
            total_bytes: Some(200_000),
            ..SubscriptionMeta::default()
        }];
        let summary = ledger.summarize(now_unix + 60, &subs, Some("sub-1"));

        assert_eq!(summary.hourly_bucket_count, 2);
        assert_eq!(summary.today.proxy_total(), 10_000);
        assert_eq!(summary.today.direct_total(), 10_000);
        assert_eq!(summary.last_7d.proxy_total(), 10_000);
        assert_eq!(summary.last_30d.proxy_total(), 13_000);
        assert_eq!(summary.last_90d.proxy_total(), 13_000);
        assert_eq!(summary.daily_history.len(), 2);

        let active = summary
            .active_subscription_usage
            .expect("active subscription summary");
        assert_eq!(active.effective_quota_bytes, Some(100_000));
        assert_eq!(active.calibration.baseline_used_bytes, 40_000);
        assert_eq!(active.calibration.delta_since_calibration_bytes, 10_000);
        assert_eq!(active.estimated_used_bytes, 50_000);
        assert_eq!(active.remaining_bytes, Some(50_000));
        assert_eq!(active.usage_ratio, Some(0.5));
        assert_eq!(active.avg_daily_proxy_bytes, 10_000);
        assert_eq!(active.estimated_days_remaining, Some(5));
    }

    #[test]
    fn subscription_cycles_do_not_share_buckets_after_reset_or_deletion() {
        let mut ledger = TrafficLedger::default();
        let now = 1_796_390_400;
        let subs = ["first", "second"].map(|id| SubscriptionMeta {
            id: id.into(),
            ..Default::default()
        });
        let raw = TrafficSplitBytes {
            proxy_down: 1024,
            ..Default::default()
        };
        ledger.record_delta_weighted(now, raw, 2048, Some("first"), 1);
        let initial = ledger.summarize(now, &subs, Some("first"));
        assert_eq!(
            initial.subscription_usages["first"].cycle_weighted_proxy_bytes,
            2048
        );
        assert_eq!(
            initial.subscription_usages["second"].estimated_used_bytes,
            0
        );
        assert!(initial.subscription_daily_history["second"].is_empty());
        ledger.record_delta_weighted(now, raw, 512, Some("second"), 1);
        let summary = ledger.summarize(now, &subs, Some("second"));
        assert_eq!(summary.today.proxy_total(), 2048);
        assert_eq!(
            summary.subscription_usages["first"].avg_daily_proxy_bytes,
            2048
        );
        assert_eq!(
            summary.subscription_usages["second"].estimated_used_bytes,
            512
        );
        let next = now + 31 * SECS_PER_DAY;
        ledger.record_delta_weighted(next, raw, 10, Some("second"), 1);
        let summary = ledger.summarize(next, &subs, Some("first"));
        assert_eq!(summary.subscription_usages["first"].estimated_used_bytes, 0);
        assert_eq!(
            summary.subscription_usages["second"].estimated_used_bytes,
            10
        );
        assert!(ledger.remove_subscription("second"));
        assert_eq!(
            ledger.summarize(next, &subs, None).subscription_usages["second"].estimated_used_bytes,
            0
        );
        ledger.prune_older_than_retention(next + 91 * SECS_PER_DAY);
        assert!(ledger.subscription_usage["first"].hourly.is_empty());
    }

    #[test]
    fn configure_preserves_calibration_and_normalizes_invalid_fields() {
        let mut ledger = TrafficLedger::default();
        ledger.calibrate_subscription("sub-1", 12_345, 1_800_000_000);
        ledger.configure_subscription(
            "sub-1",
            SubscriptionUsageConfig {
                enabled: true,
                quota_bytes: Some(0),
                reset_day: Some(32),
                reset_offset: Default::default(),
            },
            1_800_000_060,
        );
        let rec = ledger.subscription_usage.get("sub-1").expect("record");
        assert_eq!(rec.config.quota_bytes, None);
        assert_eq!(rec.config.reset_day, None);
        assert_eq!(rec.calibration.baseline_used_bytes, 12_345);
        assert_eq!(rec.calibration.calibrated_at_unix, 1_800_000_000);

        let now = 1_800_000_120;
        ledger.configure_subscription("sub-1", SubscriptionUsageConfig::default(), now);
        assert_eq!(
            ledger.subscription_usage["sub-1"].calibration,
            SubscriptionUsageCalibration::default()
        );
        ledger.anchor_provider_subscription("sub-1", 42, 1, now);
        ledger.configure_subscription("sub-1", SubscriptionUsageConfig::default(), now);
        assert_eq!(
            ledger.subscription_usage["sub-1"]
                .calibration
                .baseline_used_bytes,
            42
        );
    }
}
