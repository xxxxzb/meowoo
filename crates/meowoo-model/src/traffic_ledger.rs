//! Pure 90-day traffic-split ledger, `/connections` delta sampler,
//! and per-subscription usage estimation/calibration state.

mod persistence;
mod ranks;

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ops::Bound::{Excluded, Unbounded};
use std::sync::Arc;

pub use persistence::QuarterHourSnapshot;
use ranks::SampleRanks;
pub use ranks::{DAILY_RANK_LIMIT, PeriodRankings, SampledRanking};

use serde::{Deserialize, Serialize};

use crate::api::{ConnectionEntry, ConnectionsSnapshot, StatisticsSnapshot};
use crate::settings::{AppSettings, SubscriptionMeta};
use crate::stats::{StatsRange, StatsUsageConfig, resolve_node_multiplier};
use crate::subscription_usage::{BillingCycle, BillingOffset};
use crate::traffic_stats::{
    CivilDate, MAX_UTC_DAY, MULTIPLIER_SCALE, NodeMultiplier, TrafficCategory, chain_leaf,
    classify_chains, classify_leaf, cycle_key,
};
use crate::types::OutboundMode;

/// Current serialized schema version of `traffic_ledger.json`.
pub const TRAFFIC_LEDGER_SCHEMA_VERSION: u32 = 3;

type Buckets<T> = BTreeMap<u64, T>;
const SLOT: u64 = 900;
const DAYS: usize = TRAFFIC_RETENTION_DAYS as usize;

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
    classify_leaf(name.trim())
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
        let (upload, download) = match route {
            TrafficRoute::Proxy => (&mut self.proxy_up, &mut self.proxy_down),
            TrafficRoute::Direct => (&mut self.direct_up, &mut self.direct_down),
            TrafficRoute::Reject => return,
        };
        *upload = upload.saturating_add(up);
        *download = download.saturating_add(down);
    }

    /// Fraction of total traffic routed via proxy (`0.0..=1.0`), or `None` when total is zero.
    #[must_use]
    pub fn proxy_ratio(self) -> Option<f64> {
        let total = self.total_bytes();
        (total != 0).then(|| self.proxy_total() as f64 / total as f64)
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
    pub(crate) fn clock(&self, cfg: Option<&StatsUsageConfig>) -> (u8, BillingOffset) {
        match cfg {
            Some(c) => c.clock(),
            None => (self.reset_day.unwrap_or(1).clamp(1, 31), self.reset_offset),
        }
    }

    fn cycle(&self, at: u64) -> BillingCycle {
        self.reset_offset.cycle(at, self.reset_day.unwrap_or(1))
    }

    /// Normalizes out-of-range fields (`quota_bytes == Some(0)` and `reset_day` outside `1..=31`).
    #[must_use]
    pub fn normalized(self) -> Self {
        Self {
            quota_bytes: self.quota_bytes.filter(|&b| b > 0),
            reset_day: self.reset_day.filter(|&d| (1..=31).contains(&d)),
            ..self
        }
    }
}

/// Changes which can be reverted without copying traffic history.
pub enum UsageEdit {
    Configure(SubscriptionUsageConfig),
    Calibrate(u64),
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cycle_key: Option<String>,
    /// Origin of this calibration baseline (`ProviderHeader` vs `Manual`).
    pub source: LedgerCalibrationSource,
    /// Per-billing-day multiplier-weighted proxy bytes accumulated strictly after
    /// `calibrated_at_unix` within the anchored billing cycle (sorted by `day_epoch`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub post_calibration_daily_weighted: Vec<DailyWeightedBytes>,
}

impl SubscriptionUsageCalibration {
    fn add(&mut self, day_epoch: u64, bytes: u64) {
        if bytes == 0 {
            return;
        }
        self.delta_since_calibration_bytes =
            self.delta_since_calibration_bytes.saturating_add(bytes);
        let days = &mut self.post_calibration_daily_weighted;
        let index = if days.last().is_some_and(|d| d.day_epoch == day_epoch) {
            Ok(days.len() - 1)
        } else {
            days.binary_search_by_key(&day_epoch, |d| d.day_epoch)
        };
        let entry = DailyWeightedBytes {
            day_epoch,
            weighted_bytes: bytes,
        };
        match index {
            Ok(i) => days[i].weighted_bytes = days[i].weighted_bytes.saturating_add(bytes),
            Err(i) => days.insert(i, entry),
        }
    }
}

/// Combined per-subscription estimation config and calibration state stored in [`TrafficLedger`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(from = "persistence::UsageFile<'static>")]
pub struct SubscriptionUsageRecord {
    pub config: SubscriptionUsageConfig,
    pub calibration: SubscriptionUsageCalibration,
    hourly: Buckets<SubscriptionHour>,
    intervals: Buckets<SubscriptionHour>,
    anchor_slot_delta: Option<u64>,
    weighted_carry: Option<u32>,
    // A delayed response can split a quarter-hour already sampled in this process.
    recent_weighted: BTreeMap<u64, u64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct SubscriptionHour {
    upload: u64,
    download: u64,
    weighted: u64,
}

fn daily_bucket(day_epoch: u64, split: TrafficSplitBytes) -> DailyTrafficBucket {
    DailyTrafficBucket {
        day_epoch,
        date: cycle_key(CivilDate::from_unix_days(day_epoch.min(MAX_UTC_DAY) as i64)),
        split,
    }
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_cycle_key: Option<String>,
    /// Multiplier-weighted proxy bytes accumulated in the current billing cycle.
    pub cycle_weighted_proxy_bytes: u64,
    /// Per-billing-day multiplier-weighted proxy bytes in the current cycle (sorted by `day_epoch`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub cycle_daily_weighted_bytes: Vec<DailyWeightedBytes>,
    /// `true` iff `calibration` has a non-zero timestamp belonging to `current_cycle_key`.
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
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct TrafficInterval {
    split: TrafficSplitBytes,
    unclassified_bytes: u64,
}

impl std::ops::AddAssign for TrafficInterval {
    fn add_assign(&mut self, other: Self) {
        self.split.add_assign(other.split);
        self.unclassified_bytes = self
            .unclassified_bytes
            .saturating_add(other.unclassified_bytes);
    }
}

/// The v1 UTC hours remain readable. New samples use UTC quarter-hours so
/// offset changes can re-bin bytes without rewriting the original data.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(from = "persistence::LedgerFile<'static>")]
pub struct TrafficLedger {
    pub schema_version: u32,
    /// Hourly split-traffic buckets keyed by UTC hour epoch (`unix_secs / 3600`).
    pub hourly_buckets: BTreeMap<u64, TrafficSplitBytes>,
    intervals: Buckets<TrafficInterval>,
    daily_ranks: Buckets<SampleRanks>,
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
            ..persistence::LedgerFile::default().into()
        }
    }
}

fn prune_while<T>(items: &mut Buckets<T>, expired: impl Fn(u64) -> bool) -> usize {
    let before = items.len();
    // Evict isolated samples directly. Split once for a backlog after sleep.
    while items.first_key_value().is_some_and(|(&ts, _)| expired(ts)) {
        if before - items.len() == 8 {
            match items.keys().skip(1).copied().find(|&ts| !expired(ts)) {
                Some(first) => *items = items.split_off(&first),
                None => items.clear(),
            }
            break;
        }
        items.pop_first();
    }
    before - items.len()
}

fn timed<T>(
    buckets: &Buckets<T>,
    span: u64,
    start: u64,
    now: u64,
) -> impl Iterator<Item = (u64, &T)> {
    buckets
        .range(start / span..=now / span)
        .map(move |(&key, value)| (key * span, value))
}

impl SubscriptionUsageRecord {
    fn anchor(&mut self, source: LedgerCalibrationSource, used: u64, at: u64, remainder: u64) {
        self.anchor_slot_delta = Some(remainder);
        self.calibration = SubscriptionUsageCalibration {
            baseline_used_bytes: used,
            calibrated_at_unix: at,
            source,
            ..Default::default()
        };
    }

    fn clear_anchor(&mut self) {
        self.calibration = SubscriptionUsageCalibration::default();
        self.anchor_slot_delta = None;
    }

    fn record_proxy(&mut self, now: u64, sample: &SampledTrafficDelta) {
        let (day, zone) = self.config.clock(None);
        let current = |ts| zone.same_cycle(now, ts, day);
        let mut weighted = sample.proxy_weighted_bytes;
        if self.weighted_carry.is_some() || sample.correction_milli != 0 {
            let carry = self
                .intervals
                .last_key_value()
                .filter(|(slot, _)| current(slot.saturating_mul(SLOT)))
                .and(self.weighted_carry)
                .unwrap_or_else(NodeMultiplier::initial_carry);
            let scale = i64::from(MULTIPLIER_SCALE);
            let adjusted = i64::from(carry % MULTIPLIER_SCALE) + sample.correction_milli;
            let remainder = adjusted.rem_euclid(scale) as u32;
            self.weighted_carry =
                (remainder != NodeMultiplier::initial_carry()).then_some(remainder);
            weighted = weighted.saturating_add_signed(adjusted.div_euclid(scale));
        }
        let slot = now / SLOT;
        *self.intervals.entry(slot).or_default() += SubscriptionHour {
            upload: sample.split.proxy_up,
            download: sample.split.proxy_down,
            weighted,
        };
        if weighted != 0 {
            let bytes = self.recent_weighted.entry(now).or_default();
            *bytes = bytes.saturating_add(weighted);
        }
        let cal = &mut self.calibration;
        let anchor = cal.calibrated_at_unix;
        if anchor == 0 {
            cal.delta_since_calibration_bytes = 0;
            cal.post_calibration_daily_weighted.clear();
        } else if now >= anchor && current(anchor) {
            if slot == anchor / SLOT {
                let delta = self.anchor_slot_delta.get_or_insert(0);
                *delta = delta.saturating_add(weighted);
            }
            cal.add(zone.day_epoch(now), weighted);
        }
    }

    fn samples(&self, now: u64, since: u64) -> impl Iterator<Item = (u64, &SubscriptionHour)> {
        let start = now
            .saturating_sub(TRAFFIC_RETENTION_DAYS * SECS_PER_DAY)
            .max(since.min(now));
        let slots = timed(&self.intervals, SLOT, start, now);
        timed(&self.hourly, SECS_PER_HOUR, start, now).chain(slots)
    }

    // An anchor can split one bucket. Preserve its exact post-anchor part even
    // when a different reset offset brings a previously expired anchor back.
    fn anchor_remainder(&self, now: u64) -> u64 {
        if let Some(delta) = self.anchor_slot_delta {
            return delta;
        }
        let cal = &self.calibration;
        let anchor = cal.calibrated_at_unix;
        let cycle = self.config.cycle(anchor);
        let zone = self.config.reset_offset;
        self.samples(now, anchor)
            .filter(|(ts, _)| ts / SLOT > anchor / SLOT && cycle.contains_unix(zone, *ts))
            .fold(cal.delta_since_calibration_bytes, |left, (_, b)| {
                left.saturating_sub(b.weighted)
            })
    }

    // Fold raw, billed and post-anchor bytes together. Only the anchor slot
    // needs second-level precision. Legacy remainders lack a known day.
    fn rollup(
        &self,
        now: u64,
        (day, zone): (u8, BillingOffset),
        mut days: Option<&mut [Option<SubscriptionHour>; DAYS]>,
    ) -> SubscriptionUsageCalibration {
        let anchor = self.calibration.calibrated_at_unix;
        let cycle = (anchor != 0).then(|| zone.cycle(anchor, day));
        let mut cal = cycle.map_or_else(SubscriptionUsageCalibration::default, |cycle| {
            SubscriptionUsageCalibration {
                cycle_key: Some(cycle_key(cycle.start)),
                post_calibration_daily_weighted: Vec::new(),
                ..self.calibration
            }
        });
        let active = cycle.is_some_and(|c| c.contains_unix(zone, now));
        if active {
            cal.delta_since_calibration_bytes = 0;
            match self.anchor_slot_delta {
                Some(bytes) => cal.add(zone.day_epoch(anchor), bytes),
                None => cal.delta_since_calibration_bytes = self.anchor_remainder(now),
            }
        } else if days.is_none() {
            return cal;
        }
        let today = zone.day_epoch(now);
        let since = if days.is_some() { 0 } else { anchor };
        self.samples(now, since).for_each(|(ts, bucket)| {
            let epoch = zone.day_epoch(ts);
            if let Some(days) = &mut days
                && let Some(day) = days.get_mut((today - epoch) as usize)
            {
                *day.get_or_insert_default() += *bucket;
            }
            if active && ts / SLOT > anchor / SLOT {
                cal.add(epoch, bucket.weighted);
            }
        });
        cal
    }

    fn restore_settings_anchor(&mut self, cfg: &StatsUsageConfig, now: u64) -> bool {
        let Some(cal) = cfg.calibration.as_ref().filter(|cal| {
            self.calibration.calibrated_at_unix == 0 && (1..=now).contains(&cal.anchored_at_unix)
        }) else {
            return false;
        };
        let anchor = cal.anchored_at_unix;
        // The saved baseline belongs to the clock in effect before migration.
        let zone = self.config.reset_offset;
        let day = self.config.reset_day.unwrap_or(cfg.reset_day);
        let cycle = zone.cycle(anchor, day);
        let through_slot = self
            .samples(anchor, 0)
            .filter(|(ts, _)| cycle.contains_unix(zone, *ts))
            .fold(0u64, |sum, (_, bucket)| sum.saturating_add(bucket.weighted));
        let remainder = through_slot.saturating_sub(cal.baseline_weighted_bytes);
        self.anchor(
            LedgerCalibrationSource::Manual,
            cal.calibrated_used_bytes,
            anchor,
            remainder,
        );
        self.calibration = self.rollup(now, (day, zone), None);
        true
    }

    fn clock_changed(&self, day: u8, zone: BillingOffset) -> bool {
        self.config.reset_day != Some(day) || self.config.reset_offset != zone
    }

    fn update_clock(&mut self, reset_day: u8, zone: BillingOffset, now: u64) {
        let reset_day = reset_day.clamp(1, 31);
        if self.calibration.calibrated_at_unix > 0 {
            self.anchor_slot_delta = Some(self.anchor_remainder(now));
            if self.clock_changed(reset_day, zone) {
                self.calibration = self.rollup(now, (reset_day, zone), None);
            }
        }
        self.config.reset_day = Some(reset_day);
        self.config.reset_offset = zone;
    }
}

impl TrafficLedger {
    fn touch(&mut self, now: u64) {
        self.schema_version = TRAFFIC_LEDGER_SCHEMA_VERSION;
        self.updated_at_unix = now;
    }

    fn edit_record(&mut self, id: &str, now: u64) -> &mut SubscriptionUsageRecord {
        self.touch(now);
        self.subscription_usage.entry(id.to_owned()).or_default()
    }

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

    fn clock(&self, id: Option<&str>, settings: Option<&AppSettings>) -> (u8, BillingOffset) {
        let scope = AppSettings::rule_scope_key(id);
        let config = self.subscription_usage.get(scope).map(|r| &r.config);
        config
            .unwrap_or(&SubscriptionUsageConfig::default())
            .clock(settings.and_then(|s| s.usage_estimate(scope)))
    }

    #[must_use]
    pub fn effective_reset_day(&self, id: &str, settings: &AppSettings) -> u8 {
        self.clock(Some(id), Some(settings)).0
    }

    #[must_use]
    pub fn effective_reset_offset(&self, id: &str, settings: &AppSettings) -> BillingOffset {
        self.clock(Some(id), Some(settings)).1
    }

    /// Use the same saved clock as summaries when a plan has no settings yet.
    #[must_use]
    pub fn effective_usage<'a>(
        &self,
        id: Option<&str>,
        settings: &'a AppSettings,
    ) -> Cow<'a, StatsUsageConfig> {
        let scope = AppSettings::rule_scope_key(id);
        let config = settings.usage_estimate(scope);
        let mut usage = Cow::Borrowed(config.unwrap_or_else(|| &crate::stats::DEFAULT_USAGE));
        if id.is_some() {
            let clock = config.map_or_else(|| self.clock(id, None), StatsUsageConfig::clock);
            if (usage.reset_day, usage.reset_offset) != clock {
                let cfg = usage.to_mut();
                (cfg.reset_day, cfg.reset_offset) = clock;
            }
        }
        usage
    }

    pub fn sync_subscription_clocks(&mut self, settings: &AppSettings, now_unix: u64) -> bool {
        let mut changed = false;
        // Older versions dated cached usage at startup or retry. Remove it before restoring manual entries.
        for sub in &settings.subscriptions {
            if sub.synced_usage().is_none()
                && let Some(record) = self.subscription_usage.get_mut(&sub.id)
                && record.calibration.source == LedgerCalibrationSource::ProviderHeader
                && sub.used_bytes == Some(record.calibration.baseline_used_bytes)
            {
                record.clear_anchor();
                changed = true;
            }
        }
        for (id, cfg) in settings.usage_estimates() {
            let record = self.subscription_usage.entry(id.to_owned()).or_default();
            changed |= record.restore_settings_anchor(cfg, now_unix);
            let (day, zone) = cfg.clock();
            if record.clock_changed(day, zone) {
                record.update_clock(day, zone, now_unix);
                changed = true;
            }
        }
        if changed {
            self.touch(now_unix);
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
        let (day, zone) = self.clock(active_subscription_id, None);
        let sample = SampledTrafficDelta::new(delta, delta.proxy_total());
        self.record_sample(now_unix, sample, active_subscription_id, day, zone, 0)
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
        let (_, zone) = self.clock(active_subscription_id, None);
        let sample = SampledTrafficDelta::new(delta, proxy_weighted_bytes);
        self.record_sample(now_unix, sample, active_subscription_id, reset_day, zone, 0)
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
        mut sample: SampledTrafficDelta,
        active_subscription_id: Option<&str>,
        reset_day: u8,
        reset_offset: BillingOffset,
        offset_at: impl Fn(u64) -> i32,
    ) -> bool {
        let pruned = self.prune_with_local_time(now_unix, &offset_at);
        let split = sample.split;
        let unclassified_bytes = sample.unclassified_bytes;
        if !split.is_zero() || unclassified_bytes != 0 {
            *self.intervals.entry(now_unix / SLOT).or_default() += TrafficInterval {
                split,
                unclassified_bytes,
            };
        } else if sample.proxy_weighted_bytes == 0 {
            return pruned > 0;
        }
        if !self.domain_history_enabled {
            sample.ranks.clear_domains();
        }
        if !sample.ranks.is_empty() {
            let day = local_day(now_unix, offset_at(now_unix));
            let ranks = self.daily_ranks.entry(day).or_default();
            ranks.merge_sample(&sample.ranks);
        }
        self.touch(now_unix);
        if active_subscription_id.is_some()
            && (sample.proxy_weighted_bytes > 0 || split.proxy_total() > 0)
        {
            let scope = AppSettings::rule_scope_key(active_subscription_id);
            let record = match self.subscription_usage.get_mut(scope) {
                Some(r) => r,
                None => self.subscription_usage.entry(scope.to_owned()).or_default(),
            };
            record.update_clock(reset_day, reset_offset, now_unix);
            record.record_proxy(now_unix, &sample);
        }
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
        let oldest_sample = now_unix.saturating_sub(SLOT);
        let mut removed = prune_while(&mut self.hourly_buckets, old_hour);
        removed += prune_while(&mut self.intervals, old_slot);
        removed += prune_while(&mut self.daily_ranks, |day| day < first_day);
        for record in self.subscription_usage.values_mut() {
            prune_while(&mut record.recent_weighted, |ts| ts < oldest_sample);
            removed += prune_while(&mut record.hourly, old_hour);
            removed += prune_while(&mut record.intervals, old_slot);
        }
        removed
    }

    /// Undo a rejected write without cloning 90 days of immutable samples.
    pub fn try_save_usage<E>(
        &mut self,
        id: &str,
        now: u64,
        edit: UsageEdit,
        save: impl FnOnce(&Self) -> Result<(), E>,
    ) -> Result<(), E> {
        let stamp = (self.schema_version, self.updated_at_unix);
        let prior = self
            .subscription_usage
            .get(id)
            .map(|r| (r.config.clone(), r.calibration.clone(), r.anchor_slot_delta));
        match edit {
            UsageEdit::Configure(config) => self.configure_subscription(id, config, now),
            UsageEdit::Calibrate(bytes) => self.calibrate_subscription(id, bytes, now),
        }
        save(self).inspect_err(|_| {
            (self.schema_version, self.updated_at_unix) = stamp;
            if let Some(previous) = prior {
                let record = self.subscription_usage.entry(id.to_owned()).or_default();
                (record.config, record.calibration, record.anchor_slot_delta) = previous;
            } else {
                self.remove_subscription(id);
            }
        })
    }

    /// Updates usage estimation config for `subscription_id` and clears manual calibration when disabled.
    pub fn configure_subscription(
        &mut self,
        subscription_id: &str,
        config: SubscriptionUsageConfig,
        now_unix: u64,
    ) {
        let record = self.edit_record(subscription_id, now_unix);
        let config = config.normalized();
        record.update_clock(config.reset_day.unwrap_or(1), config.reset_offset, now_unix);
        record.config = config;
        if !record.config.enabled && record.calibration.source == LedgerCalibrationSource::Manual {
            record.clear_anchor();
        }
    }

    /// Anchors a new manual calibration baseline for `subscription_id` at `now_unix`, resetting
    /// `delta_since_calibration_bytes` to `0` and enabling estimation while preserving quota/reset config.
    pub fn calibrate_subscription(
        &mut self,
        subscription_id: &str,
        used_bytes: u64,
        now_unix: u64,
    ) {
        let record = self.edit_record(subscription_id, now_unix);
        record.config.enabled = true;
        record.anchor(LedgerCalibrationSource::Manual, used_bytes, now_unix, 0);
        record.calibration.cycle_key = Some(cycle_key(record.config.cycle(now_unix).start));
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
        let updated = self.updated_at_unix.max(now_unix);
        let record = self.edit_record(subscription_id, updated);
        record.config.enabled = true;
        record.config.reset_day = Some(effective_reset);
        let after_header = record
            .recent_weighted
            .range((Excluded(now_unix), Unbounded))
            .take_while(|(ts, _)| **ts / SLOT == now_unix / SLOT)
            .fold(0u64, |sum, (_, bytes)| sum.saturating_add(*bytes));
        record.anchor(
            LedgerCalibrationSource::ProviderHeader,
            used_bytes,
            now_unix,
            after_header,
        );
        record.calibration = record.rollup(updated, record.config.clock(None), None);
    }

    /// Settings may have committed a newer snapshot just before a failed ledger write.
    pub fn reconcile_provider_anchor(
        &mut self,
        sub: &SubscriptionMeta,
        reset_day: u8,
        now_unix: u64,
    ) -> bool {
        let Some((used, synced)) = sub.synced_usage() else {
            return false;
        };
        if let Some(record) = self.subscription_usage.get(&sub.id) {
            let cal = &record.calibration;
            let at = cal.calibrated_at_unix;
            if synced < at
                || (synced == at
                    && (cal.source != LedgerCalibrationSource::ProviderHeader
                        || used == cal.baseline_used_bytes))
            {
                return false;
            }
        }
        self.anchor_provider_subscription(&sub.id, used, reset_day, synced);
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
        record.clear_anchor();
        self.touch(now_unix);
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
        let plans = self.summarize_plans(now_unix, subscriptions, active_subscription_id, None);
        self.with_history(plans, |_| 0)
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
        self.with_history(
            self.summarize_plans_with_settings(now_unix, settings),
            offset_at,
        )
    }

    fn with_history(
        &self,
        mut summary: TrafficAccountingSummary,
        offset_at: impl Fn(u64) -> i32,
    ) -> TrafficAccountingSummary {
        let now_unix = summary.as_of_unix;
        summary.local_offset_seconds = offset_at(now_unix);
        let today_day = summary.local_day_epoch();
        summary.sampled_rankings = PeriodRankings::summarize(&self.daily_ranks, today_day);
        let mut days = [TrafficInterval::default(); DAYS];
        let mut last_hour = None;
        let mut add = |ts, split, unclassified_bytes| {
            let day = local_day(ts, offset_at(ts));
            if let Some(age) = today_day.checked_sub(day)
                && let Some(total) = days.get_mut(age as usize)
            {
                let hour = ts / SECS_PER_HOUR;
                summary.hourly_bucket_count += usize::from(last_hour.replace(hour) != Some(hour));
                *total += TrafficInterval {
                    split,
                    unclassified_bytes,
                };
            }
        };
        // Interleave legacy hours and quarters so each retained hour is counted once.
        let mut slots = timed(&self.intervals, SLOT, 0, now_unix).peekable();
        for (ts, &split) in timed(&self.hourly_buckets, SECS_PER_HOUR, 0, now_unix) {
            while let Some((at, bucket)) = slots.next_if(|&(at, _)| at < ts) {
                add(at, bucket.split, bucket.unclassified_bytes);
            }
            add(ts, split, 0);
        }
        for (ts, bucket) in slots {
            add(ts, bucket.split, bucket.unclassified_bytes);
        }
        summary.today = days[0].split;
        for (age, bucket) in days.iter().enumerate().rev() {
            let split = bucket.split;
            let day = today_day.saturating_sub(age as u64);
            if bucket.unclassified_bytes > 0 {
                summary
                    .unclassified_by_day
                    .push((day, bucket.unclassified_bytes));
            }
            if split.is_zero() {
                continue;
            }
            if age < StatsRange::Days7.day_span() as usize {
                summary.last_7d.add_assign(split);
            }
            if age < StatsRange::Days30.day_span() as usize {
                summary.last_30d.add_assign(split);
            }
            summary.last_90d.add_assign(split);
            summary.daily_history.push(daily_bucket(day, split));
        }
        summary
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
        let empty = SubscriptionUsageRecord::default();
        // Last metadata wins for duplicate IDs, including records from imported settings.
        let providers = subscriptions.iter().rev().map(|s| (s.id.as_str(), Some(s)));
        let configured = settings
            .into_iter()
            .flat_map(AppSettings::usage_estimates)
            .map(|(id, _)| id);
        let recorded = self.subscription_usage.keys().map(String::as_str);
        let local = configured.chain(recorded).map(|id| (id, None));
        let mut summary = TrafficAccountingSummary {
            as_of_unix: now_unix,
            domain_history_enabled: self.domain_history_enabled,
            ..Default::default()
        };
        for (id, meta) in providers.chain(local) {
            if summary.subscription_usages.contains_key(id) {
                continue;
            }
            let record = self.subscription_usage.get(id).unwrap_or(&empty);
            let cfg = settings.and_then(|s| s.usage_estimate(id));
            let (usage, history) = record.summary(id, meta, now_unix, cfg);
            summary
                .subscription_daily_history
                .insert(id.to_owned(), history);
            summary.subscription_usages.insert(id.to_owned(), usage);
        }
        let scope = AppSettings::rule_scope_key(active_subscription_id);
        summary.active_subscription_usage = summary.subscription_usages.get(scope).cloned();
        summary
    }
}

impl SubscriptionUsageRecord {
    fn summary(
        &self,
        id: &str,
        meta: Option<&SubscriptionMeta>,
        now: u64,
        cfg: Option<&StatsUsageConfig>,
    ) -> (SubscriptionUsageSummary, Vec<DailyTrafficBucket>) {
        let (day, zone) = self.config.clock(cfg);
        let mut config = self.config.clone().normalized();
        config.reset_day = Some(day);
        config.reset_offset = zone;
        let today = zone.day_epoch(now);
        let cycle = zone.cycle(now, day);
        let start = cycle.start.to_unix_days().max(0) as u64;
        let current_cycle_key = Some(cycle_key(cycle.start));
        let provider_quota = meta.and_then(|sub| sub.total_bytes).filter(|&q| q > 0);
        let mut days = [None::<SubscriptionHour>; DAYS];
        let calibration = self.rollup(now, (day, zone), Some(&mut days));
        let mut usage = SubscriptionUsageSummary {
            subscription_id: id.to_owned(),
            effective_quota_bytes: config.quota_bytes.or(provider_quota),
            calibration_in_current_cycle: calibration.cycle_key == current_cycle_key,
            current_cycle_key,
            config,
            calibration,
            ..Default::default()
        };
        let mut history = Vec::new();
        let (mut week_days, mut weekly) = (1, 0u64);
        for (age, bucket) in days.iter().enumerate().rev() {
            let Some(bucket) = bucket else { continue };
            let day_epoch = today - age as u64;
            let mut split = TrafficSplitBytes::default();
            split.add_route(TrafficRoute::Proxy, bucket.upload, bucket.download);
            history.push(daily_bucket(day_epoch, split));
            let weighted_bytes = bucket.weighted;
            if day_epoch >= start && weighted_bytes != 0 {
                let total = &mut usage.cycle_weighted_proxy_bytes;
                *total = total.saturating_add(weighted_bytes);
                usage.cycle_daily_weighted_bytes.push(DailyWeightedBytes {
                    day_epoch,
                    weighted_bytes,
                });
            }
            if age < StatsRange::Days7.day_span() as usize {
                week_days = week_days.max(age as u64 + 1);
                weekly = weekly.saturating_add(bucket.weighted);
            }
        }
        usage.avg_daily_proxy_bytes = weekly / week_days;
        let cal = &usage.calibration;
        let used = if usage.calibration_in_current_cycle {
            cal.baseline_used_bytes
                .saturating_add(cal.delta_since_calibration_bytes)
        } else {
            meta.filter(|_| cal.calibrated_at_unix == 0)
                .and_then(|s| cycle.provider_usage(zone, s))
                .unwrap_or(usage.cycle_weighted_proxy_bytes)
        };
        usage.estimated_used_bytes = used;
        if let Some(quota) = usage.effective_quota_bytes {
            let remaining = quota.saturating_sub(used);
            usage.remaining_bytes = Some(remaining);
            usage.usage_ratio = Some(used as f64 / quota as f64);
            usage.estimated_days_remaining = match remaining {
                0 => Some(0),
                _ => remaining.checked_div(usage.avg_daily_proxy_bytes),
            };
        }
        (usage, history)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ConnCursor {
    upload: u64,
    download: u64,
    category: TrafficCategory,
}

// Keep the checkpoint map format while walking consecutive polls as sorted slices.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(from = "BTreeMap<Arc<str>, ConnCursor>")]
struct Cursors(Arc<Vec<(Arc<str>, ConnCursor)>>);

impl From<BTreeMap<Arc<str>, ConnCursor>> for Cursors {
    fn from(map: BTreeMap<Arc<str>, ConnCursor>) -> Self {
        Self(Arc::new(map.into_iter().collect()))
    }
}

impl Serialize for Cursors {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(self.0.iter().map(|(key, value)| (key, value)))
    }
}

/// Pending fallback when short-lived connections closed between two `/connections` polls
/// in `Rule` mode without an unambiguous disappeared-connection route.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PendingStatisticsFallback {
    base_delta: TrafficSplitBytes,
    up: u64,
    down: u64,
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

impl SampledTrafficDelta {
    fn new(split: TrafficSplitBytes, proxy_weighted_bytes: u64) -> Self {
        Self {
            split,
            proxy_weighted_bytes,
            ..Default::default()
        }
    }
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
    prev_conns: Cursors,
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
        *self = Self::default();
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
        let totals = (snap.upload_total, snap.download_total);
        if let Some((up, down)) = self.prev_totals
            && (totals.0 < up || totals.1 < down)
        {
            self.reset_for_core_restart();
        }
        let (prev_up, prev_down) = self.prev_totals.replace(totals).unwrap_or_default();

        // Stable ID order preserves duplicate selection, rank eviction and fractional carry.
        let mut rows: Vec<_> = snap
            .connections
            .iter()
            .map(|c| (c.id.trim(), c))
            .filter(|(id, _)| !id.is_empty())
            .collect();
        rows.sort_by_key(|&(id, _)| id);
        let cursors = Arc::clone(&self.prev_conns.0);
        let mut previous = cursors.iter().peekable();
        let mut next_conns = Vec::with_capacity(rows.len());
        let mut disappeared_routes = RouteAccumulator::default();
        let mut multipliers = BTreeMap::new();
        let mut sample = SampledTrafficDelta::default();
        let mut accounted = (0, 0);
        let initial_carry = self
            .weighted_carry
            .unwrap_or(NodeMultiplier::initial_carry())
            % MULTIPLIER_SCALE;
        let mut carry = initial_carry;
        let mut active_routes = RouteAccumulator::default();

        for group in rows.chunk_by(|a, b| a.0 == b.0) {
            let (id, mut conn) = group[0];
            let (mut upload, mut download) = (conn.upload, conn.download);
            for &(_, other) in &group[1..] {
                upload = upload.max(other.upload);
                download = download.max(other.download);
                if conn.chains.is_empty() && !other.chains.is_empty() {
                    conn = other;
                }
            }
            while let Some((_, cursor)) = previous.next_if(|(key, _)| key.as_ref() < id) {
                disappeared_routes.observe(cursor.category);
            }
            let old = previous.next_if(|(key, _)| key.as_ref() == id);
            let (category, leaf) = chain_leaf(&conn.chains);
            let (du, dd) = match old {
                Some((_, prev)) if upload >= prev.upload && download >= prev.download => {
                    (upload - prev.upload, download - prev.download)
                }
                _ => (upload, download),
            };
            let key = old.map_or_else(|| Arc::from(id), |(key, _)| Arc::clone(key));
            let cursor = ConnCursor {
                upload,
                download,
                category,
            };
            next_conns.push((key, cursor));
            let bytes = du.saturating_add(dd);
            if bytes == 0 {
                continue;
            }
            add_bytes(&mut accounted, du, dd);
            active_routes.observe(category);
            sample
                .ranks
                .observe(conn, category, leaf, bytes, include_domains);
            let unknown = self.attribute(&mut sample.split, category, du, dd);
            sample.unclassified_bytes = sample.unclassified_bytes.saturating_add(unknown);
            if category == TrafficCategory::Proxy {
                let multiplier = usage_cfg.map_or(NodeMultiplier::ONE, |cfg| {
                    let resolve = || resolve_node_multiplier(leaf, cfg).0;
                    if multipliers.len() < DAILY_RANK_LIMIT {
                        *multipliers.entry(leaf).or_insert_with(resolve)
                    } else {
                        multipliers.get(leaf).copied().unwrap_or_else(resolve)
                    }
                });
                let (billed, remainder) = multiplier.apply_bytes_with_carry(bytes, carry);
                carry = remainder;
                sample.proxy_weighted_bytes = sample.proxy_weighted_bytes.saturating_add(billed);
            } else if unknown != 0 && leaf.eq_ignore_ascii_case("DNS") {
                add_bytes(&mut self.core_attributed_dns, du, dd);
            }
        }
        for (_, cursor) in previous {
            disappeared_routes.observe(cursor.category);
        }
        next_conns.shrink_to_fit();
        self.prev_conns.0 = Arc::new(next_conns);
        self.weighted_carry = Some(carry);
        sample.correction_milli = i64::from(carry) - i64::from(initial_carry);
        let up = reconcile_skew(totals.0 - prev_up, accounted.0, &mut self.skew_debt.0);
        let down = reconcile_skew(totals.1 - prev_down, accounted.1, &mut self.skew_debt.1);
        if up == 0 && down == 0 {
            return WeightedConnectionSampleOutcome::Complete(sample);
        }
        match mode {
            OutboundMode::Rule => {
                let pending = PendingStatisticsFallback {
                    base_delta: sample.split,
                    up,
                    down,
                    fallback_category: disappeared_routes
                        .unique()
                        .or_else(|| active_routes.unique())
                        .unwrap_or(TrafficCategory::Proxy),
                };
                let fallback = WeightedPendingStatisticsFallback {
                    pending,
                    sampled: sample,
                };
                return WeightedConnectionSampleOutcome::NeedsStatisticsFallback(fallback);
            }
            OutboundMode::Direct => {
                self.attribute(&mut sample.split, TrafficCategory::Direct, up, down);
            }
            OutboundMode::Global => {
                sample.split.add_route(TrafficRoute::Proxy, up, down);
                let extra = up.saturating_add(down);
                sample.proxy_weighted_bytes = sample.proxy_weighted_bytes.saturating_add(extra);
            }
        }
        WeightedConnectionSampleOutcome::Complete(sample)
    }

    fn attribute(
        &mut self,
        split: &mut TrafficSplitBytes,
        route: TrafficCategory,
        up: u64,
        down: u64,
    ) -> u64 {
        match route {
            TrafficCategory::Proxy => split.add_route(TrafficRoute::Proxy, up, down),
            TrafficCategory::Direct => {
                split.add_route(TrafficRoute::Direct, up, down);
                add_bytes(&mut self.core_attributed_direct, up, down);
            }
            TrafficCategory::Reject => add_bytes(&mut self.core_attributed_reject, up, down),
            TrafficCategory::Unattributed => return up.saturating_add(down),
        }
        0
    }

    /// Completes weighted attribution for short-lived connections using `/statistics`.
    pub fn resolve_with_statistics_weighted(
        &mut self,
        pending: WeightedPendingStatisticsFallback,
        stats: Option<&StatisticsSnapshot>,
    ) -> SampledTrafficDelta {
        let mut sample = pending.sampled;
        let (split, unknown) = self.resolve(pending.pending, stats);
        let extra = split
            .proxy_total()
            .saturating_sub(sample.split.proxy_total());
        sample.split = split;
        sample.proxy_weighted_bytes = sample.proxy_weighted_bytes.saturating_add(extra);
        sample.unclassified_bytes = sample.unclassified_bytes.saturating_add(unknown);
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
        self.resolve(pending, stats).0
    }

    fn resolve(
        &mut self,
        pending: PendingStatisticsFallback,
        stats: Option<&StatisticsSnapshot>,
    ) -> (TrafficSplitBytes, u64) {
        let mut delta = pending.base_delta;
        let (mut up, mut down) = (pending.up, pending.down);
        let Some(stats) = stats.filter(|s| !s.proxies.is_empty()) else {
            let unknown = self.attribute(&mut delta, pending.fallback_category, up, down);
            return (delta, unknown);
        };
        let (mut direct, mut reject, mut dns) = ((0, 0), (0, 0), (0, 0));
        for (name, totals) in &stats.proxies {
            let bucket = match classify_proxy_name(name) {
                TrafficCategory::Direct => &mut direct,
                TrafficCategory::Reject => &mut reject,
                TrafficCategory::Unattributed if name.trim().eq_ignore_ascii_case("DNS") => {
                    &mut dns
                }
                _ => continue,
            };
            add_bytes(bucket, totals.upload, totals.download);
        }
        let mut account = |totals: (u64, u64), seen: &mut (u64, u64)| {
            let u = totals.0.saturating_sub(seen.0).min(up);
            let d = totals.1.saturating_sub(seen.1).min(down);
            up -= u;
            down -= d;
            add_bytes(seen, u, d);
            (u, d)
        };
        let (direct_up, direct_down) = account(direct, &mut self.core_attributed_direct);
        account(reject, &mut self.core_attributed_reject);
        let (dns_up, dns_down) = account(dns, &mut self.core_attributed_dns);
        delta.add_route(TrafficRoute::Direct, direct_up, direct_down);
        delta.add_route(TrafficRoute::Proxy, up, down);
        (delta, dns_up.saturating_add(dns_down))
    }
}

fn add_bytes(totals: &mut (u64, u64), up: u64, down: u64) {
    totals.0 = totals.0.saturating_add(up);
    totals.1 = totals.1.saturating_add(down);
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

#[derive(Default)]
struct RouteAccumulator {
    first: Option<TrafficCategory>,
    mixed: bool,
}

impl RouteAccumulator {
    fn observe(&mut self, category: TrafficCategory) {
        self.mixed |= *self.first.get_or_insert(category) != category;
    }

    fn unique(self) -> Option<TrafficCategory> {
        self.first.filter(|_| !self.mixed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{ConnectionMetadata, ProxyTrafficTotals};

    #[test]
    fn retained_quarters_can_straddle_local_midnight_inside_one_legacy_utc_hour() {
        let midnight = 200 * SECS_PER_DAY;
        let hour = midnight / SECS_PER_HOUR - 1;
        let mut ledger = TrafficLedger::default();
        ledger.hourly_buckets.insert(
            hour,
            TrafficSplitBytes {
                proxy_up: 9,
                ..Default::default()
            },
        );
        for slot in 0..4 {
            ledger.intervals.insert(
                hour * 4 + slot,
                TrafficInterval {
                    unclassified_bytes: slot + 1,
                    ..Default::default()
                },
            );
        }
        let offset = |ts| if ts < midnight { 1800 } else { 5400 };
        let summary =
            |l: &TrafficLedger, now| l.summarize_with_local_time(now, &Default::default(), offset);
        let both = summary(&ledger, midnight);
        assert_eq!(both.hourly_bucket_count, 1);
        assert_eq!(both.today.proxy_up, 0);
        assert_eq!(both.last_7d.proxy_up, 9);
        assert_eq!(both.unclassified_by_day, [(199, 3), (200, 7)]);
        let now = midnight + 89 * SECS_PER_DAY;
        let last = summary(&ledger, now);
        assert_eq!(last.hourly_bucket_count, 1);
        assert!(last.daily_history.is_empty());
        assert_eq!(last.unclassified_by_day, [(200, 7)]);
        assert_eq!(ledger.prune_with_local_time(now, offset), 3);
        assert_eq!(summary(&ledger, now), last);
    }

    #[test]
    fn plan_union_uses_last_metadata_without_losing_setting_or_ledger_only_scopes() {
        let mut settings = AppSettings::default();
        let mut ledger = TrafficLedger::default();
        let now = SECS_PER_DAY;
        let plan = |id: &str, total| SubscriptionMeta {
            id: id.into(),
            total_bytes: Some(total),
            ..Default::default()
        };
        settings.active_subscription_id = Some("all".into());
        settings.subscriptions = vec![plan("all", 1), plan("remote", 2), plan("all", 3)];
        for id in ["all", "configured"] {
            settings.usage_estimate_mut(Some(id)).reset_day = 27;
        }
        for id in ["all", "recorded"] {
            ledger.record_delta(
                now,
                TrafficSplitBytes {
                    proxy_down: 19,
                    ..Default::default()
                },
                Some(id),
            );
        }
        let summary = ledger.summarize_plans_with_settings(now, &settings);
        let usages = &summary.subscription_usages;
        let keys = usages.keys().map(String::as_str).collect::<Vec<_>>();
        assert_eq!(keys, ["all", "configured", "recorded", "remote"]);
        assert!(usages.keys().eq(summary.subscription_daily_history.keys()));
        assert_eq!(usages["all"].effective_quota_bytes, Some(3));
        assert_eq!(usages["remote"].effective_quota_bytes, Some(2));
        assert_eq!(usages["all"].config.reset_day, Some(27));
        assert_eq!(usages["configured"].config.reset_day, Some(27));
        assert_eq!(usages["recorded"].cycle_weighted_proxy_bytes, 19);
        assert_eq!(usages["all"].cycle_weighted_proxy_bytes, 19);
        assert_eq!(
            summary.active_subscription_usage.as_ref(),
            Some(&usages["all"])
        );
    }

    #[test]
    fn trimmed_leaf_keeps_dns_distinct_and_private_nodes_out_of_history() {
        let mut sampler = TrafficSampler::default();
        let mut snap = ConnectionsSnapshot::default();
        for leaf in [
            " dns ",
            " GLOBAL ",
            " DIRECT ",
            " node@secret ",
            " node://secret ",
            " 東京 2x ",
        ] {
            let mut conn = make_conn(leaf, &["  ", leaf, "Group"], 1, 2);
            conn.metadata.host = "private.example.org".into();
            assert_eq!(classify_connection_route(&conn), classify_proxy_name(leaf));
            snap.connections.push(conn);
            snap.upload_total += 1;
            snap.download_total += 2;
        }
        let WeightedConnectionSampleOutcome::Complete(sample) = sampler.sample_with_history(
            &snap,
            OutboundMode::Rule,
            Some(&StatsUsageConfig::default()),
            true,
        ) else {
            panic!("poll should be fully attributed")
        };
        assert_eq!(sampler.core_attributed_dns, (1, 2));
        assert_eq!(sample.unclassified_bytes, 6);
        assert_eq!(sample.split.proxy_total(), 9);
        assert_eq!(sample.proxy_weighted_bytes, 12);
        let mut ledger = TrafficLedger::default();
        ledger.record_sample(3600, sample, Some("plan"), 1, BillingOffset::default(), 0);
        let summary = ledger.summarize(3600, &[], Some("plan"));
        let ranks = &summary.sampled_rankings[&StatsRange::Today];
        assert_eq!(ranks.domains, SampledRanking::default());
        let nodes = &ranks.nodes;
        assert_eq!(nodes.sampled_bytes, 6);
        assert_eq!(
            nodes
                .items
                .iter()
                .map(|r| r.name.as_str())
                .collect::<Vec<_>>(),
            ["DIRECT", "東京 2x"]
        );
    }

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
    fn fixed_modes_keep_exact_residuals_when_the_combined_proxy_counter_saturates() {
        let mut config = StatsUsageConfig::default();
        config
            .node_multiplier_overrides
            .insert("free".into(), NodeMultiplier::ZERO);
        let snap = ConnectionsSnapshot {
            upload_total: u64::MAX,
            download_total: 5,
            connections: vec![make_conn("open", &["free"], u64::MAX - 1, 0)],
            ..Default::default()
        };
        for mode in [OutboundMode::Direct, OutboundMode::Global] {
            let mut sampler = TrafficSampler::new();
            let WeightedConnectionSampleOutcome::Complete(sample) =
                sampler.sample_connections_weighted(&snap, mode, Some(&config))
            else {
                panic!("fixed mode cannot require statistics")
            };
            assert_eq!(sample.split.total_up(), u64::MAX);
            assert_eq!(sample.split.total_down(), 5);
            if mode == OutboundMode::Global {
                assert_eq!(sample.proxy_weighted_bytes, 6);
                assert_eq!(sampler.core_attributed_direct, (0, 0));
            } else {
                assert_eq!(sample.proxy_weighted_bytes, 0);
                assert_eq!(sampler.core_attributed_direct, (1, 5));
            }
            assert_eq!(
                sampler.sample_connections(&snap, mode),
                ConnectionSampleOutcome::Complete(TrafficSplitBytes::default())
            );
        }
    }

    #[test]
    fn skew_and_statistics_reconcile_both_directions_after_cursor_fork() {
        let mut sampler = TrafficSampler::default();
        let snap = ConnectionsSnapshot {
            upload_total: 9,
            download_total: 10,
            connections: vec![
                make_conn("a", &["  ", " DNS ", "proxy"], 1, 2),
                make_conn("b", &["GLOBAL"], 3, 4),
                make_conn("c", &["PASS"], 4, 3),
                make_conn("d", &["REJECT"], 2, 2),
            ],
            ..Default::default()
        };
        let mode = OutboundMode::Rule;
        let WeightedConnectionSampleOutcome::Complete(first) =
            sampler.sample_connections_weighted(&snap, mode, None)
        else {
            panic!("all bytes accounted");
        };
        assert_eq!(first.unclassified_bytes, 10);
        assert_eq!(sampler.skew_debt, (1, 1));
        let mut fork = sampler.clone();
        assert!(Arc::ptr_eq(&fork.prev_conns.0, &sampler.prev_conns.0));
        let closed = ConnectionsSnapshot {
            upload_total: 20,
            download_total: 21,
            ..Default::default()
        };
        let WeightedConnectionSampleOutcome::NeedsStatisticsFallback(pending) =
            fork.sample_connections_weighted(&closed, mode, None)
        else {
            panic!("missing fallback");
        };
        assert_eq!(sampler.prev_conns.0.len(), 4);
        assert_eq!(fork.skew_debt, (0, 0));
        let mut stats = StatisticsSnapshot::default();
        for (name, upload, download) in [
            ("DIRECT", 6, 4),
            ("BLOCK", 3, 5),
            ("DNS", 4, 5),
            ("group", 100, 100),
        ] {
            stats
                .proxies
                .insert(name.into(), ProxyTrafficTotals { upload, download });
        }
        let d = fork.resolve_with_statistics_weighted(pending, Some(&stats));
        assert_eq!((d.split.direct_up, d.split.direct_down), (2, 1));
        assert_eq!((d.split.proxy_up, d.split.proxy_down), (4, 3));
        assert_eq!((d.unclassified_bytes, d.proxy_weighted_bytes), (6, 7));
        let ConnectionSampleOutcome::NeedsStatisticsFallback(raw) =
            sampler.sample_connections(&closed, mode)
        else {
            panic!("missing fallback");
        };
        assert_eq!(sampler.resolve_with_statistics(raw, Some(&stats)), d.split);
        assert_eq!(sampler.core_attributed_dns, (4, 5));
        assert_eq!(sampler.core_attributed_reject, (3, 5));
        assert_eq!(sampler.core_attributed_direct, (6, 4));
    }

    #[test]
    fn absent_statistics_do_not_charge_disappeared_unknown_connections_or_recount_dns() {
        let mut sampler = TrafficSampler::default();
        let mode = OutboundMode::Rule;
        let mut snap = ConnectionsSnapshot {
            connections: vec![make_conn("gone", &[], 0, 0)],
            ..Default::default()
        };
        sampler.sample_connections(&snap, mode);
        snap.connections.clear();
        snap.upload_total = u64::MAX;
        snap.download_total = 4;
        let WeightedConnectionSampleOutcome::NeedsStatisticsFallback(pending) =
            sampler.sample_connections_weighted(&snap, mode, None)
        else {
            panic!("missing fallback")
        };
        let d =
            sampler.resolve_with_statistics_weighted(pending, Some(&StatisticsSnapshot::default()));
        assert_eq!(d.unclassified_bytes, u64::MAX);
        assert_eq!(d.proxy_weighted_bytes, 0);
        assert!(d.split.is_zero());
        assert_eq!(sampler.core_attributed_dns, (0, 0));
    }

    #[test]
    fn undated_provider_usage_cannot_be_renewed_by_restart() {
        let now = 1_798_732_800;
        for timestamp in [None, Some(0)] {
            let sub = SubscriptionMeta {
                id: "plan".into(),
                used_bytes: Some(31),
                total_bytes: Some(150),
                userinfo_synced_at_unix: timestamp,
                ..Default::default()
            };
            let mut ledger = TrafficLedger::default();
            let mut settings = AppSettings {
                subscriptions: vec![sub.clone()],
                ..Default::default()
            };
            assert!(!ledger.reconcile_provider_anchor(&sub, 1, now));
            ledger.anchor_provider_subscription(&sub.id, 31, 1, now);
            assert!(ledger.sync_subscription_clocks(&settings, now + 1));
            assert!(!ledger.reconcile_provider_anchor(&sub, 1, now + 2));
            let summary = ledger.summarize(now + 2, std::slice::from_ref(&sub), None);
            assert_eq!(summary.subscription_usages["plan"].estimated_used_bytes, 0);
            ledger.anchor_provider_subscription(&sub.id, 31, 1, now + 3);
            settings.usage_estimate_mut(Some("plan")).calibration = Some(crate::UsageCalibration {
                calibrated_used_bytes: 31,
                anchored_at_unix: now + 4,
                ..Default::default()
            });
            assert!(ledger.sync_subscription_clocks(&settings, now + 5));
            assert!(!ledger.sync_subscription_clocks(&settings, now + 6));
            let summary = ledger.summarize_with_settings(now + 6, &settings);
            assert_eq!(
                summary.subscription_usages["plan"].calibration.source,
                LedgerCalibrationSource::Manual
            );
            assert_eq!(summary.subscription_usages["plan"].estimated_used_bytes, 31);
        }
    }

    #[test]
    fn rollup_combines_mixed_storage_in_billing_day_order_and_keeps_legacy_remainder_undated() {
        let start = 20_102 * SECS_PER_DAY;
        let mut record = SubscriptionUsageRecord::default();
        record.config.reset_offset = BillingOffset::from(345);
        record.calibration = SubscriptionUsageCalibration {
            calibrated_at_unix: start + 10,
            baseline_used_bytes: 100,
            delta_since_calibration_bytes: 60,
            source: LedgerCalibrationSource::Manual,
            ..Default::default()
        };
        let hour = |weighted| SubscriptionHour {
            upload: weighted,
            weighted,
            ..Default::default()
        };
        record.hourly.insert(start / SECS_PER_HOUR + 24, hour(30));
        record.intervals.insert(start / SLOT, hour(90));
        record.intervals.insert(start / SLOT + 1, hour(10));
        record.intervals.insert(start / SLOT + 73, hour(15));
        let mut ledger = TrafficLedger::default();
        ledger.subscription_usage.insert("sub".into(), record);
        let now = start + SECS_PER_DAY;
        let summary = ledger.summarize(now, &[], None);
        let usage = &summary.subscription_usages["sub"];
        assert_eq!(usage.estimated_used_bytes, 160);
        assert_eq!(usage.cycle_weighted_proxy_bytes, 145);
        assert_eq!(usage.avg_daily_proxy_bytes, 72);
        let days = &usage.calibration.post_calibration_daily_weighted;
        assert_eq!(days.len(), 2);
        assert_eq!((days[0].day_epoch, days[0].weighted_bytes), (20_102, 10));
        assert_eq!((days[1].day_epoch, days[1].weighted_bytes), (20_103, 45));
        let mut cfg = usage.config.clone();
        cfg.enabled = true;
        cfg.reset_offset = BillingOffset::from(-210);
        ledger.configure_subscription("sub", cfg, now);
        let shifted = ledger.summarize(now, &[], None);
        let cal = &shifted.subscription_usages["sub"].calibration;
        assert_eq!(cal.delta_since_calibration_bytes, 60);
        assert_eq!(cal.post_calibration_daily_weighted[0].weighted_bytes, 15);
        assert_eq!(cal.post_calibration_daily_weighted[1].weighted_bytes, 45);
    }

    #[test]
    fn bulk_pruning_matches_prefix_removal_even_if_the_clock_moves_back() {
        let original = (0..8640).map(|i| (i * 3, i)).collect::<BTreeMap<_, _>>();
        for count in [0, 1, 7, 8, 9, 96, 864, 4320, 8639, 8640] {
            let mut actual = original.clone();
            let mut expected = original.clone();
            let expired = |key| key < count * 3 || key == count * 3 + 3;
            while expected.first_key_value().is_some_and(|(&k, _)| expired(k)) {
                expected.pop_first();
            }
            assert_eq!(prune_while(&mut actual, expired), count as usize);
            assert_eq!(actual, expected);
            assert_eq!(prune_while(&mut actual, expired), 0);
        }
    }

    #[test]
    fn failed_edits_restore_legacy_remainders_carry_and_samples_exactly() {
        let now = 1_709_251_200;
        let mut ledger = TrafficLedger::default();
        ledger.calibrate_subscription("plan", 41, now - SLOT);
        let mut sample = SampledTrafficDelta::default();
        sample.split.proxy_up = 1;
        sample.proxy_weighted_bytes = 1;
        sample.correction_milli = -250;
        ledger.record_sample(now, sample, Some("plan"), 31, (-210).into(), 0);
        let plan = ledger.subscription_usage.entry("plan".into()).or_default();
        plan.anchor_slot_delta = None;
        plan.calibration.delta_since_calibration_bytes = 47;
        ledger.schema_version = 2;
        let before = ledger.clone();
        for edit in [
            UsageEdit::Configure(SubscriptionUsageConfig {
                enabled: true,
                quota_bytes: Some(99),
                reset_day: Some(1),
                reset_offset: 345.into(),
            }),
            UsageEdit::Configure(SubscriptionUsageConfig::default()),
            UsageEdit::Calibrate(u64::MAX),
        ] {
            let result = ledger.try_save_usage("plan", now + 2, edit, |edited| {
                assert_ne!(
                    edited.subscription_usage["plan"],
                    before.subscription_usage["plan"]
                );
                assert_eq!(edited.updated_at_unix, now + 2);
                Err("full")
            });
            assert_eq!(result, Err("full"));
            assert_eq!(ledger, before);
        }
        assert!(
            ledger
                .try_save_usage("new", now + 5, UsageEdit::Calibrate(9), |_| Err(()))
                .is_err()
        );
        assert_eq!(ledger, before);
        let committed: Result<(), ()> =
            ledger.try_save_usage("plan", now + 6, UsageEdit::Calibrate(15), |_| Ok(()));
        assert_eq!(committed, Ok(()));
        let plan = &ledger.subscription_usage["plan"];
        assert_eq!(plan.calibration.baseline_used_bytes, 15);
        assert_eq!(plan.intervals, before.subscription_usage["plan"].intervals);
        assert_eq!(
            plan.recent_weighted,
            before.subscription_usage["plan"].recent_weighted
        );
        assert_eq!(plan.weighted_carry, Some(250));
    }

    #[test]
    fn mixed_history_matches_independent_calendar_and_anchor_sums() {
        use std::collections::BTreeSet;
        let now = 1_709_251_200 + 17 * SECS_PER_HOUR + 11;
        let anchor = now - 3 * SECS_PER_DAY + SLOT;
        let mut ledger = TrafficLedger::default();
        ledger.calibrate_subscription("plan", 67, anchor);
        let record = ledger.subscription_usage.entry("plan".into()).or_default();
        record.anchor_slot_delta = Some(41);
        let mut points = Vec::new();
        for n in 0..(94 * 96) {
            if n % 13 > 3 {
                continue;
            }
            let ts = now / SLOT * SLOT - n * SLOT;
            let value = if n == 130 { u64::MAX } else { n % 91 };
            let bucket = SubscriptionHour {
                upload: value,
                download: 1,
                weighted: value,
            };
            let split = TrafficSplitBytes {
                proxy_up: value,
                proxy_down: 1,
                ..Default::default()
            };
            record.intervals.insert(ts / SLOT, bucket);
            ledger.intervals.insert(
                ts / SLOT,
                TrafficInterval {
                    split,
                    unclassified_bytes: 2,
                },
            );
            points.push((ts, value, 2));
            if ts.is_multiple_of(SECS_PER_HOUR) {
                record.hourly.insert(ts / SECS_PER_HOUR, bucket);
                ledger.hourly_buckets.insert(ts / SECS_PER_HOUR, split);
                points.push((ts, value, 0));
            }
        }
        let local = |ts| {
            if ts < now - 89 * SECS_PER_DAY {
                -14400
            } else {
                -18000
            }
        };
        let today = local_day(now, local(now));
        let mut hours = BTreeSet::new();
        let mut global = BTreeMap::<_, (u128, u64, u64)>::new();
        for &(ts, value, unknown) in &points {
            let epoch = local_day(ts, local(ts));
            if today - epoch < 90 {
                hours.insert(ts / SECS_PER_HOUR);
                let totals = global.entry(epoch).or_default();
                totals.0 += u128::from(value);
                totals.1 += 1;
                totals.2 += unknown;
            }
        }
        let capped = |n: u128| n.min(u128::from(u64::MAX)) as u64;
        let mut settings = AppSettings::default();
        for (day, minutes) in [(1, 0), (31, 345), (29, -210), (28, -720), (1, 840)] {
            let zone = BillingOffset::from(minutes);
            let cfg = settings.usage_estimate_mut(Some("plan"));
            cfg.reset_day = day;
            cfg.reset_offset = zone;
            let summary = ledger.summarize_with_local_time(now, &settings, local);
            assert_eq!(summary.hourly_bucket_count, hours.len());
            assert_eq!(summary.daily_history.len(), global.len());
            for b in &summary.daily_history {
                let (up, down, _) = global[&b.day_epoch];
                assert_eq!((b.split.proxy_up, b.split.proxy_down), (capped(up), down));
            }
            assert_eq!(
                summary.unclassified_by_day,
                global.iter().map(|(&d, t)| (d, t.2)).collect::<Vec<_>>()
            );
            let usage = &summary.subscription_usages["plan"];
            let current = zone.cycle_key(now, day);
            let active = zone.cycle_key(anchor, day) == current;
            let mut daily = BTreeMap::<_, (u128, u64)>::new();
            let mut cycle = 0u128;
            let mut delta = 41u128;
            let mut week = 0u128;
            let mut span = 1;
            for &(ts, value, _) in &points {
                let epoch = zone.day_epoch(ts);
                let age = zone.day_epoch(now) - epoch;
                if age >= 90 {
                    continue;
                }
                let totals = daily.entry(epoch).or_default();
                totals.0 += u128::from(value);
                totals.1 += 1;
                if zone.cycle_key(ts, day) == current {
                    cycle += u128::from(value);
                }
                if ts / SLOT > anchor / SLOT {
                    delta += u128::from(value);
                }
                if age < 7 {
                    week += u128::from(value);
                    span = span.max(age + 1);
                }
            }
            let history = &summary.subscription_daily_history["plan"];
            assert_eq!(history.len(), daily.len());
            for (b, (epoch, (up, down))) in history.iter().zip(daily) {
                assert_eq!(
                    (b.day_epoch, b.split.proxy_up, b.split.proxy_down),
                    (epoch, capped(up), down)
                );
            }
            assert_eq!(usage.avg_daily_proxy_bytes, capped(week) / span);
            assert_eq!(usage.cycle_weighted_proxy_bytes, capped(cycle));
            assert_eq!(usage.calibration_in_current_cycle, active);
            assert_eq!(
                usage.estimated_used_bytes,
                capped(if active { 67 + delta } else { cycle })
            );
        }
        let before = ledger.summarize_with_local_time(now, &settings, local);
        let removed = points
            .iter()
            .filter(|&&(ts, _, _)| today - local_day(ts, local(ts)) >= 90)
            .count();
        assert_eq!(ledger.prune_with_local_time(now, local), 2 * removed);
        assert_eq!(ledger.prune_with_local_time(now, local), 0);
        let after = ledger.summarize_with_local_time(now, &settings, local);
        assert_eq!(before.daily_history, after.daily_history);
        assert_eq!(before.subscription_usages, after.subscription_usages);
    }

    #[test]
    fn interleaved_duplicates_match_the_first_chain_and_independent_counter_maxima() {
        let mut raw = ConnectionsSnapshot::default();
        let mut unique = ConnectionsSnapshot::default();
        let routes = ["node 1.5x", "DIRECT", "REJECT", "DNS", "GLOBAL"];
        for round in 0..4 {
            for i in 0..257 {
                let n = (i * 113 + round * 7) % 257;
                let id = format!("conn-{n}");
                let leaf = routes[n % routes.len()];
                let (up, down) = (n as u64 + 11, n as u64 + 23);
                let row = match round {
                    0 => make_conn(&id, &[], up, 0),
                    1 => make_conn(&format!(" {id} "), &[leaf], 1, 1),
                    2 => make_conn(&id, &["other"], 0, down),
                    _ => make_conn(&id, &["BLOCK"], 1, 1),
                };
                raw.connections.push(row);
                if round == 0 {
                    unique.connections.push(make_conn(&id, &[leaf], up, down));
                    unique.upload_total += up;
                    unique.download_total += down;
                }
            }
        }
        raw.upload_total = unique.upload_total;
        raw.download_total = unique.download_total;
        let mut left = TrafficSampler::new();
        let mut right = TrafficSampler::new();
        let cfg = StatsUsageConfig::default();
        let poll = |sampler: &mut TrafficSampler, snapshot| {
            sampler.sample_with_history(snapshot, OutboundMode::Rule, Some(&cfg), true)
        };
        for _ in 0..2 {
            assert_eq!(poll(&mut left, &raw), poll(&mut right, &unique));
            assert_eq!(left.prev_conns.0, right.prev_conns.0);
            assert_eq!(left.core_attributed_dns, right.core_attributed_dns);
            assert_eq!(left.core_attributed_reject, right.core_attributed_reject);
        }
    }

    #[test]
    fn sampler_combines_trimmed_ids_uses_first_chain_and_forgets_disappeared_rows() {
        let mut sampler = TrafficSampler::new();
        let mut snap = ConnectionsSnapshot {
            upload_total: 20,
            download_total: 28,
            connections: vec![
                make_conn(" z ", &[], 12, 2),
                make_conn("z", &["JP 2x"], 3, 10),
                make_conn("b", &["DIRECT"], 8, 18),
                make_conn("z ", &["REJECT"], 8, 4),
                make_conn(" ", &["DIRECT"], 900, 900),
            ],
            ..Default::default()
        };
        let cfg = StatsUsageConfig::default();
        let mut poll = |snap: &ConnectionsSnapshot, fallback: bool| {
            let outcome = sampler.sample_connections_weighted(snap, OutboundMode::Rule, Some(&cfg));
            let d = match outcome {
                WeightedConnectionSampleOutcome::Complete(d) => {
                    assert!(!fallback);
                    d
                }
                WeightedConnectionSampleOutcome::NeedsStatisticsFallback(p) => {
                    assert!(fallback);
                    sampler.resolve_with_statistics_weighted(p, None)
                }
            };
            (d.split, d.proxy_weighted_bytes)
        };
        assert_eq!(
            poll(&snap, false),
            (
                TrafficSplitBytes {
                    proxy_up: 12,
                    proxy_down: 10,
                    direct_up: 8,
                    direct_down: 18
                },
                44
            )
        );
        snap.connections = vec![make_conn("z", &["JP 2x"], 12, 10)];
        snap.upload_total += 9;
        assert_eq!(
            poll(&snap, true),
            (
                TrafficSplitBytes {
                    direct_up: 9,
                    ..Default::default()
                },
                0
            )
        );
        snap.connections = vec![
            make_conn("b", &["DIRECT"], 2, 3),
            make_conn("z", &["JP 2x"], 1, 10),
        ];
        snap.upload_total += 3;
        snap.download_total += 13;
        assert_eq!(
            poll(&snap, false),
            (
                TrafficSplitBytes {
                    proxy_up: 1,
                    proxy_down: 10,
                    direct_up: 2,
                    direct_down: 3
                },
                22
            )
        );
    }

    #[test]
    fn overlapping_legacy_and_quarter_hour_buckets_count_one_hour_and_skip_future_keys() {
        let mut ledger = TrafficLedger::default();
        let now = 30 * SECS_PER_HOUR + SLOT;
        let proxy = TrafficSplitBytes {
            proxy_down: 7,
            ..Default::default()
        };
        for hour in [29, 30, 31, u64::MAX] {
            ledger.hourly_buckets.insert(hour, proxy);
        }
        for slot in [119, 120, 121, 122, u64::MAX] {
            ledger.intervals.insert(
                slot,
                TrafficInterval {
                    split: TrafficSplitBytes {
                        direct_up: 5,
                        ..Default::default()
                    },
                    unclassified_bytes: 3,
                },
            );
        }
        let summary = ledger.summarize_with_local_time(now, &Default::default(), |_| 0);
        assert_eq!(summary.hourly_bucket_count, 2);
        assert_eq!(
            summary.today,
            TrafficSplitBytes {
                proxy_down: 14,
                direct_up: 15,
                ..Default::default()
            }
        );
        assert_eq!(summary.unclassified_by_day, [(1, 9)]);
        assert_eq!(summary.daily_history.len(), 1);
        assert!(
            ledger
                .summarize_with_local_time(u64::MAX, &Default::default(), |_| i32::MAX)
                .daily_history
                .is_empty()
        );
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
