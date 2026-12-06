//! Pure subscription billing cycle, 7-day usage extrapolation, calibration drift recording, and
//! unified subscription usage resolution (HTTP header priority with local estimation fallback).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::settings::SubscriptionMeta;
use crate::traffic_stats::{
    CivilDate, HourlyTrafficLedger, NodeMultiplier, SECS_PER_DAY, days_in_month,
    local_hour_from_unix,
};

/// Trailing calendar-day window used to compute recent daily burn rate.
pub const FORECAST_WINDOW_DAYS: u8 = 7;

/// Maximum number of historical [`CalibrationRecord`] entries retained per subscription.
pub const MAX_CALIBRATION_RECORDS: usize = 32;

/// Billing cycle schedule rule for a subscription.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BillingCycleRule {
    /// Resets monthly on `reset_day` (`1..=31`), clamping to the final day of shorter months
    /// (e.g. `reset_day = 31` resets on Feb 28 in non-leap years, Feb 29 in leap years, Apr 30).
    Monthly { reset_day: u8 },
    /// Fixed half-open billing window `[start, end)` for annual or one-time traffic packs.
    FixedWindow { start: CivilDate, end: CivilDate },
}

impl Default for BillingCycleRule {
    fn default() -> Self {
        Self::Monthly { reset_day: 1 }
    }
}

impl BillingCycleRule {
    /// Resolves the active [`BillingCycle`] containing `today` (or the configured fixed window).
    #[must_use]
    pub const fn cycle_for_date(self, today: CivilDate) -> BillingCycle {
        match self {
            Self::Monthly { reset_day } => BillingCycle::for_monthly_reset(today, reset_day),
            Self::FixedWindow { start, end } => BillingCycle::from_fixed_window(start, end),
        }
    }
}

/// Half-open local billing cycle `[start, end)` where `start` is inclusive (`00:00` local) and
/// `end` is exclusive (`00:00` local of the next reset/expiration date).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BillingCycle {
    pub start: CivilDate,
    pub end: CivilDate,
}

impl BillingCycle {
    /// Computes the monthly billing cycle containing `today` for `reset_day` (`1..=31`),
    /// clamping month-end days cleanly across 28/29/30/31-day months and year boundaries.
    #[must_use]
    pub const fn for_monthly_reset(today: CivilDate, reset_day: u8) -> Self {
        let clamped_reset_day = if reset_day < 1 {
            1
        } else if reset_day > 31 {
            31
        } else {
            reset_day
        };

        let this_month_reset = clamped_month_date(today.year, today.month, clamped_reset_day);
        if today.to_unix_days() >= this_month_reset.to_unix_days() {
            let (next_y, next_m) = next_year_month(today.year, today.month);
            let end = clamped_month_date(next_y, next_m, clamped_reset_day);
            Self {
                start: this_month_reset,
                end,
            }
        } else {
            let (prev_y, prev_m) = prev_year_month(today.year, today.month);
            let start = clamped_month_date(prev_y, prev_m, clamped_reset_day);
            Self {
                start,
                end: this_month_reset,
            }
        }
    }

    /// Normalizes a fixed `[start, end)` window so `end` is always at least 1 day after `start`.
    #[must_use]
    pub const fn from_fixed_window(start: CivilDate, end: CivilDate) -> Self {
        if end.to_unix_days() <= start.to_unix_days() {
            Self {
                start,
                end: start.add_days(1),
            }
        } else {
            Self { start, end }
        }
    }

    /// Total calendar days in this billing cycle (`>= 1`).
    #[must_use]
    pub const fn total_days(self) -> u32 {
        let diff = self
            .end
            .to_unix_days()
            .saturating_sub(self.start.to_unix_days());
        if diff <= 0 {
            1
        } else if diff > u32::MAX as i64 {
            u32::MAX
        } else {
            diff as u32
        }
    }

    /// Whole calendar days elapsed before `today` (clamped to `0..=total_days`).
    #[must_use]
    pub const fn elapsed_days(self, today: CivilDate) -> u32 {
        let diff = today
            .to_unix_days()
            .saturating_sub(self.start.to_unix_days());
        if diff <= 0 {
            0
        } else {
            let total = self.total_days();
            if diff >= total as i64 {
                total
            } else {
                diff as u32
            }
        }
    }

    /// Remaining calendar days from `today` until `end` (clamped to `>= 0`).
    #[must_use]
    pub const fn remaining_days(self, today: CivilDate) -> u32 {
        let diff = self.end.to_unix_days().saturating_sub(today.to_unix_days());
        if diff <= 0 {
            0
        } else if diff > u32::MAX as i64 {
            u32::MAX
        } else {
            diff as u32
        }
    }

    #[must_use]
    pub const fn start_local_hour(self) -> i64 {
        self.start.start_local_hour()
    }

    #[must_use]
    pub const fn end_local_hour(self) -> i64 {
        self.end.start_local_hour()
    }

    #[must_use]
    pub const fn contains_date(self, date: CivilDate) -> bool {
        let d = date.to_unix_days();
        d >= self.start.to_unix_days() && d < self.end.to_unix_days()
    }

    #[must_use]
    pub const fn contains_local_hour(self, local_hour: i64) -> bool {
        local_hour >= self.start_local_hour() && local_hour < self.end_local_hour()
    }
}

const fn clamped_month_date(year: i32, month: u8, desired_day: u8) -> CivilDate {
    let max_day = days_in_month(year, month);
    let day = if desired_day > max_day {
        max_day
    } else if desired_day == 0 {
        1
    } else {
        desired_day
    };
    CivilDate { year, month, day }
}

const fn next_year_month(year: i32, month: u8) -> (i32, u8) {
    if month >= 12 {
        (year.saturating_add(1), 1)
    } else {
        (year, month + 1)
    }
}

const fn prev_year_month(year: i32, month: u8) -> (i32, u8) {
    if month <= 1 {
        (year.saturating_sub(1), 12)
    } else {
        (year, month - 1)
    }
}

/// Origin of a usage calibration event.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CalibrationSource {
    /// User manually entered provider-reported used bytes.
    Manual,
    /// Calibrated automatically from an authoritative `subscription-userinfo` HTTP header.
    Header,
}

/// Cycle-scoped anchor tying a calibrated byte total to the calibrated hour bucket's weighted
/// proxy bytes at the exact instant of calibration.
///
/// Storing the single calibrated hour's weighted bytes (rather than the cumulative cycle sum)
/// prevents same-hour double counting or loss AND ensures >90-day `FixedWindow` cycles never
/// lose post-calibration traffic when older pre-calibration buckets are pruned.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalibrationAnchor {
    pub cycle_start: CivilDate,
    pub calibrated_at_unix_secs: i64,
    pub calibrated_local_hour: i64,
    pub baseline_used_bytes: u64,
    pub calibrated_hour_weighted: u64,
    pub source: CalibrationSource,
}

/// Immutable audit record of a calibration and the estimator's prediction drift before calibration.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalibrationRecord {
    pub calibrated_at_unix_secs: i64,
    pub cycle_start: CivilDate,
    pub source: CalibrationSource,
    /// What the local estimator predicted immediately before this calibration.
    pub predicted_bytes: u64,
    /// Authoritative/user-supplied usage figure recorded at calibration.
    pub actual_bytes: u64,
    /// Signed drift `actual_bytes - predicted_bytes` (positive = local estimator under-counted).
    pub drift_bytes: i64,
}

impl CalibrationRecord {
    /// Computes signed relative drift `(actual - predicted) / actual`.
    ///
    /// Returns `Some(0.0)` when both `actual_bytes` and `predicted_bytes` are zero, and `None`
    /// when `actual_bytes == 0` while `predicted_bytes > 0`.
    #[must_use]
    pub fn relative_error(&self) -> Option<f64> {
        if self.actual_bytes > 0 {
            Some(self.drift_bytes as f64 / self.actual_bytes as f64)
        } else if self.predicted_bytes == 0 {
            Some(0.0)
        } else {
            None
        }
    }
}

/// Per-subscription billing configuration, multiplier overrides, and calibration state.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SubscriptionUsageProfile {
    pub billing_rule: BillingCycleRule,
    /// User-configured fallback cycle quota (bytes) used when no HTTP header supplies `total`.
    pub quota_bytes: Option<u64>,
    /// Optional user overrides for specific proxy leaf node names.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub node_multiplier_overrides: BTreeMap<String, NodeMultiplier>,
    /// Active calibration anchor (automatically ignored once the billing cycle rolls over).
    pub calibration_anchor: Option<CalibrationAnchor>,
    /// Chronological bounded history of recent calibrations and observed drifts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub calibration_history: Vec<CalibrationRecord>,
}

/// Outcome of pure local usage estimation for the active cycle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalUsageEstimate {
    pub used_bytes: u64,
    pub is_calibrated: bool,
    pub cycle: BillingCycle,
}

impl SubscriptionUsageProfile {
    /// Estimates cumulative cycle usage from the local hourly ledger plus any active calibration
    /// anchor matching the current cycle's `start` date.
    #[must_use]
    pub fn estimate_local_cycle_used(
        &self,
        ledger: &HourlyTrafficLedger,
        now_unix_secs: i64,
        tz_offset_secs: i32,
    ) -> LocalUsageEstimate {
        let today = CivilDate::from_unix_secs(now_unix_secs, tz_offset_secs);
        let now_local_hour = local_hour_from_unix(now_unix_secs, tz_offset_secs);
        let cycle = self.billing_rule.cycle_for_date(today);

        let cycle_end_exclusive = cycle.end_local_hour().min(now_local_hour.saturating_add(1));

        if let Some(anchor) = self.calibration_anchor
            && anchor.cycle_start == cycle.start
        {
            let delta_since_anchor = if now_local_hour < anchor.calibrated_local_hour {
                0
            } else {
                let same_hour_delta = ledger
                    .buckets
                    .get(&anchor.calibrated_local_hour)
                    .map_or(0, |b| b.proxy_weighted.total())
                    .saturating_sub(anchor.calibrated_hour_weighted);
                let later_hours_delta = ledger
                    .sum_hour_range(
                        anchor.calibrated_local_hour.saturating_add(1),
                        cycle_end_exclusive,
                    )
                    .proxy_weighted
                    .total();
                same_hour_delta.saturating_add(later_hours_delta)
            };
            return LocalUsageEstimate {
                used_bytes: anchor
                    .baseline_used_bytes
                    .saturating_add(delta_since_anchor),
                is_calibrated: true,
                cycle,
            };
        }

        let ledger_cycle_weighted = ledger
            .sum_hour_range(cycle.start_local_hour(), cycle_end_exclusive)
            .proxy_weighted
            .total();

        LocalUsageEstimate {
            used_bytes: ledger_cycle_weighted,
            is_calibrated: false,
            cycle,
        }
    }

    /// Records a calibration against `actual_used_bytes`, appends a [`CalibrationRecord`] with the
    /// observed prediction drift, and updates the active [`CalibrationAnchor`] for this cycle.
    pub fn calibrate(
        &mut self,
        actual_used_bytes: u64,
        source: CalibrationSource,
        ledger: &HourlyTrafficLedger,
        now_unix_secs: i64,
        tz_offset_secs: i32,
    ) -> CalibrationRecord {
        let estimate = self.estimate_local_cycle_used(ledger, now_unix_secs, tz_offset_secs);
        let now_local_hour = local_hour_from_unix(now_unix_secs, tz_offset_secs);
        let calibrated_hour_weighted = ledger
            .buckets
            .get(&now_local_hour)
            .map_or(0, |b| b.proxy_weighted.total());

        let drift = signed_byte_diff(actual_used_bytes, estimate.used_bytes);
        let record = CalibrationRecord {
            calibrated_at_unix_secs: now_unix_secs,
            cycle_start: estimate.cycle.start,
            source,
            predicted_bytes: estimate.used_bytes,
            actual_bytes: actual_used_bytes,
            drift_bytes: drift,
        };

        self.calibration_anchor = Some(CalibrationAnchor {
            cycle_start: estimate.cycle.start,
            calibrated_at_unix_secs: now_unix_secs,
            calibrated_local_hour: now_local_hour,
            baseline_used_bytes: actual_used_bytes,
            calibrated_hour_weighted,
            source,
        });

        self.calibration_history.push(record);
        if self.calibration_history.len() > MAX_CALIBRATION_RECORDS {
            let overflow = self.calibration_history.len() - MAX_CALIBRATION_RECORDS;
            self.calibration_history.drain(..overflow);
        }

        record
    }

    /// Records a fresh provider `subscription-userinfo` snapshot as the active cycle anchor
    /// (preserving `total_bytes` as fallback quota when positive) so subsequent weighted proxy
    /// traffic adds strictly on top of the snapshot without double-counting historical traffic.
    pub fn sync_provider_header(
        &mut self,
        header: &SubscriptionHeaderUsage,
        ledger: &HourlyTrafficLedger,
        now_unix_secs: i64,
        tz_offset_secs: i32,
    ) -> Option<CalibrationRecord> {
        if let Some(total) = header.total_bytes.filter(|&t| t > 0) {
            self.quota_bytes = Some(total);
        }
        let used = header.effective_used_bytes()?;
        Some(self.calibrate(
            used,
            CalibrationSource::Header,
            ledger,
            now_unix_secs,
            tz_offset_secs,
        ))
    }

    /// Returns the most recent calibration record, if any.
    #[must_use]
    pub fn latest_calibration(&self) -> Option<&CalibrationRecord> {
        self.calibration_history.last()
    }

    /// Computes the mean absolute drift (in bytes) across recorded calibrations, if any exist.
    #[must_use]
    pub fn mean_abs_drift_bytes(&self) -> Option<u64> {
        if self.calibration_history.is_empty() {
            return None;
        }
        let sum: u128 = self
            .calibration_history
            .iter()
            .map(|r| r.drift_bytes.unsigned_abs() as u128)
            .sum();
        let count = self.calibration_history.len() as u128;
        Some(((sum + count / 2) / count) as u64)
    }
}

const fn signed_byte_diff(actual: u64, predicted: u64) -> i64 {
    let diff = actual as i128 - predicted as i128;
    if diff > i64::MAX as i128 {
        i64::MAX
    } else if diff < i64::MIN as i128 {
        i64::MIN
    } else {
        diff as i64
    }
}

/// Recent 7-day extrapolation and cycle exhaustion forecast.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UsageForecast {
    /// Number of observed calendar days (`0..=7`) in the trailing 7-day window.
    pub window_days: u8,
    /// Total multiplier-weighted proxy bytes observed during the trailing window.
    pub window_bytes: u64,
    /// Estimated daily burn rate (`window_bytes / window_days`) in bytes per day.
    pub avg_daily_bytes: u64,
    /// Projected total usage by the end of the active billing cycle.
    pub projected_cycle_end_bytes: u64,
    /// `true` iff quota is already exhausted or projected to be exhausted before `cycle.end`.
    pub will_exhaust_in_cycle: bool,
    /// Projected local date on which quota will run out within this cycle (`Some` iff `will_exhaust_in_cycle`).
    pub estimated_exhaustion_date: Option<CivilDate>,
    /// Calendar days from today until [`Self::estimated_exhaustion_date`] (`0` if already exhausted / today).
    pub days_until_exhaustion: Option<u32>,
}

/// Computes recent 7-day burn rate, cycle-end projection, and estimated exhaustion date.
///
/// Maintains the strict invariant `forecast.will_exhaust_in_cycle == forecast.estimated_exhaustion_date.is_some()`
/// and guarantees that when `total_bytes > 0`, `will_exhaust_in_cycle` agrees exactly with
/// `projected_cycle_end_bytes >= total_bytes`.
#[must_use]
pub fn forecast_usage(
    used_bytes: u64,
    total_bytes: Option<u64>,
    cycle: BillingCycle,
    ledger: &HourlyTrafficLedger,
    now_unix_secs: i64,
    tz_offset_secs: i32,
) -> UsageForecast {
    let today = CivilDate::from_unix_secs(now_unix_secs, tz_offset_secs);
    let now_local_hour = local_hour_from_unix(now_unix_secs, tz_offset_secs);
    let now_local_secs = now_unix_secs.saturating_add(i64::from(tz_offset_secs));

    let window_hours = i64::from(FORECAST_WINDOW_DAYS) * 24;
    let window_start_hour = now_local_hour.saturating_sub(window_hours - 1);
    let window_end_exclusive = now_local_hour.saturating_add(1);

    let window_bytes = ledger
        .sum_hour_range(window_start_hour, window_end_exclusive)
        .proxy_weighted
        .total();

    let window_days = match ledger.earliest_local_hour() {
        Some(earliest) if earliest <= now_local_hour => {
            let elapsed_hours = now_local_hour
                .saturating_sub(earliest)
                .saturating_add(1)
                .clamp(1, window_hours);
            let elapsed_days = (elapsed_hours + 23) / 24;
            elapsed_days.clamp(1, i64::from(FORECAST_WINDOW_DAYS)) as u8
        }
        _ => 0,
    };

    let avg_daily_bytes = if window_days == 0 {
        0
    } else {
        let denom = u128::from(window_days);
        ((u128::from(window_bytes) + denom / 2) / denom) as u64
    };

    let cycle_end_local_secs = cycle.end.start_local_secs();
    let remaining_secs = cycle_end_local_secs.saturating_sub(now_local_secs).max(0) as u128;

    let projected_additional =
        (u128::from(avg_daily_bytes).saturating_mul(remaining_secs)) / (SECS_PER_DAY as u128);
    let projected_cycle_end_bytes =
        used_bytes.saturating_add(u64::try_from(projected_additional).unwrap_or(u64::MAX));

    let (will_exhaust_in_cycle, estimated_exhaustion_date, days_until_exhaustion) =
        match total_bytes.filter(|&t| t > 0) {
            None => (false, None, None),
            Some(total) if used_bytes >= total => {
                let last_cycle_day = cycle.end.add_days(-1);
                (true, Some(today.min(last_cycle_day)), Some(0))
            }
            Some(_) if avg_daily_bytes == 0 => (false, None, None),
            Some(total) => {
                let remaining_bytes = total - used_bytes;
                let secs_until = (u128::from(remaining_bytes).saturating_mul(SECS_PER_DAY as u128))
                    .div_ceil(u128::from(avg_daily_bytes));
                if secs_until <= remaining_secs {
                    let delta_secs = i64::try_from(secs_until).unwrap_or(i64::MAX);
                    let exhaustion_local_secs = now_local_secs.saturating_add(delta_secs);
                    let raw_date =
                        CivilDate::from_unix_days(exhaustion_local_secs.div_euclid(SECS_PER_DAY));
                    let last_cycle_day = cycle.end.add_days(-1);
                    let exhaustion_date = raw_date.min(last_cycle_day).max(today);
                    let days_until = u32::try_from(
                        exhaustion_date
                            .to_unix_days()
                            .saturating_sub(today.to_unix_days())
                            .max(0),
                    )
                    .unwrap_or(u32::MAX);
                    (true, Some(exhaustion_date), Some(days_until))
                } else {
                    (false, None, None)
                }
            }
        };

    UsageForecast {
        window_days,
        window_bytes,
        avg_daily_bytes,
        projected_cycle_end_bytes,
        will_exhaust_in_cycle,
        estimated_exhaustion_date,
        days_until_exhaustion,
    }
}

/// Authoritative usage metadata extracted from a Clash `subscription-userinfo` HTTP response header.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SubscriptionHeaderUsage {
    pub upload_bytes: Option<u64>,
    pub download_bytes: Option<u64>,
    pub used_bytes: Option<u64>,
    pub total_bytes: Option<u64>,
    pub expire_unix_secs: Option<i64>,
    /// Unix timestamp (seconds) when this provider snapshot was fetched (`None` if unknown).
    #[serde(default)]
    pub synced_at_unix_secs: Option<i64>,
    /// `true` when the latest remote sync/probe failed and the subscription degraded to local estimation.
    #[serde(default)]
    pub sync_failed: bool,
}

impl SubscriptionHeaderUsage {
    /// Parses a Clash `subscription-userinfo: upload=X; download=Y; total=Z; expire=T` header value.
    #[must_use]
    pub fn parse_userinfo_header(header: &str) -> Self {
        let mut upload_bytes = None;
        let mut download_bytes = None;
        let mut total_bytes = None;
        let mut expire_unix_secs = None;

        for part in header.split(';') {
            let Some((raw_key, raw_val)) = part.trim().split_once('=') else {
                continue;
            };
            let key = raw_key.trim().to_ascii_lowercase();
            let val = raw_val.trim();
            match key.as_str() {
                "upload" => {
                    if let Ok(n) = val.parse::<u64>() {
                        upload_bytes = Some(n);
                    }
                }
                "download" => {
                    if let Ok(n) = val.parse::<u64>() {
                        download_bytes = Some(n);
                    }
                }
                "total" => {
                    if let Ok(n) = val.parse::<u64>() {
                        total_bytes = Some(n);
                    }
                }
                "expire" => {
                    if let Ok(ts) = val.parse::<i64>()
                        && ts > 0
                    {
                        expire_unix_secs = Some(ts);
                    }
                }
                _ => {}
            }
        }

        let used_bytes = match (upload_bytes, download_bytes) {
            (Some(u), Some(d)) => Some(u.saturating_add(d)),
            (Some(u), None) => Some(u),
            (None, Some(d)) => Some(d),
            (None, None) => None,
        };

        Self {
            upload_bytes,
            download_bytes,
            used_bytes,
            total_bytes,
            expire_unix_secs,
            synced_at_unix_secs: None,
            sync_failed: false,
        }
    }

    /// Bridges persisted [`SubscriptionMeta`] header fields into [`SubscriptionHeaderUsage`].
    #[must_use]
    pub fn from_meta(meta: &SubscriptionMeta) -> Self {
        Self {
            upload_bytes: None,
            download_bytes: None,
            used_bytes: meta.used_bytes,
            total_bytes: meta.total_bytes,
            expire_unix_secs: None,
            synced_at_unix_secs: meta.userinfo_synced_at_unix.map(|ts| ts as i64),
            sync_failed: meta
                .usage_sync_error
                .as_deref()
                .is_some_and(|e| !e.trim().is_empty()),
        }
    }

    /// Returns authoritative used bytes if present directly or derivable from `upload + download`.
    #[must_use]
    pub const fn effective_used_bytes(&self) -> Option<u64> {
        if let Some(used) = self.used_bytes {
            return Some(used);
        }
        match (self.upload_bytes, self.download_bytes) {
            (Some(u), Some(d)) => Some(u.saturating_add(d)),
            (Some(u), None) => Some(u),
            (None, Some(d)) => Some(d),
            (None, None) => None,
        }
    }
}

/// Indicates whether resolved subscription usage came from HTTP headers or local estimation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageSource {
    /// Authoritative `subscription-userinfo` HTTP response header.
    Header,
    /// Local weighted hourly ledger anchored by a calibration within the current cycle.
    LocalCalibrated,
    /// Pure local weighted hourly ledger with no calibration anchor in the current cycle.
    LocalEstimated,
}

/// Unified subscription usage snapshot returned by [`resolve_subscription_usage`].
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ResolvedSubscriptionUsage {
    pub source: UsageSource,
    pub used_bytes: u64,
    /// Underlying local cycle estimate (useful for UI diagnostics or drift comparison against headers).
    pub local_estimated_bytes: u64,
    /// Effective quota in bytes (`None` when neither header nor local config specifies a positive quota).
    pub total_bytes: Option<u64>,
    pub remaining_bytes: Option<u64>,
    /// Unclamped ratio `used_bytes / total_bytes` (`None` when `total_bytes` is `None`).
    pub usage_ratio: Option<f64>,
    pub is_over_quota: bool,
    pub cycle: BillingCycle,
    pub remaining_days_in_cycle: u32,
    pub forecast: UsageForecast,
    pub latest_calibration: Option<CalibrationRecord>,
}

/// Unified subscription usage resolver using the "last provider snapshot baseline + post-anchor
/// local weighted proxy delta" model:
///
/// - When an in-cycle, non-failed provider header is present:
///   - If `profile` holds a current-cycle `Header` calibration anchor at or after `header.synced_at_unix_secs`,
///     uses `anchor.baseline_used_bytes + delta_since_anchor` (`local.used_bytes`) under `UsageSource::Header`,
///     so subsequent weighted proxy traffic accumulates in real time without double-counting historical traffic.
///   - Otherwise uses `header.effective_used_bytes()` under `UsageSource::Header`.
/// - When `header` is absent, marked `sync_failed`, or stamped from a previous billing cycle:
///   - Falls back seamlessly to local weighted-traffic estimation (`LocalCalibrated` / `LocalEstimated`),
///     preserving `header.total_bytes` as fallback quota and never carrying an expired cycle's baseline forward.
/// - Always computes recent 7-day extrapolation and cycle exhaustion forecast against the resolved
///   `(used_bytes, total_bytes)`.
#[must_use]
pub fn resolve_subscription_usage(
    header: Option<&SubscriptionHeaderUsage>,
    profile: &SubscriptionUsageProfile,
    ledger: &HourlyTrafficLedger,
    now_unix_secs: i64,
    tz_offset_secs: i32,
) -> ResolvedSubscriptionUsage {
    let today = CivilDate::from_unix_secs(now_unix_secs, tz_offset_secs);
    let local = profile.estimate_local_cycle_used(ledger, now_unix_secs, tz_offset_secs);

    let active_anchor = profile
        .calibration_anchor
        .filter(|a| a.cycle_start == local.cycle.start);

    let header_in_current_cycle = header.and_then(|h| h.synced_at_unix_secs).is_none_or(|ts| {
        local
            .cycle
            .contains_date(CivilDate::from_unix_secs(ts, tz_offset_secs))
    });
    let header_sync_failed = header.is_some_and(|h| h.sync_failed);
    let valid_header_used = if !header_sync_failed && header_in_current_cycle {
        header.and_then(SubscriptionHeaderUsage::effective_used_bytes)
    } else {
        None
    };

    let (source, used_bytes) = match valid_header_used {
        Some(header_used) => {
            let use_anchored_delta = active_anchor.is_some_and(|anchor| {
                anchor.source == CalibrationSource::Header
                    && header
                        .and_then(|h| h.synced_at_unix_secs)
                        .is_none_or(|ts| ts <= anchor.calibrated_at_unix_secs)
            });
            let resolved_used = if use_anchored_delta {
                local.used_bytes
            } else {
                header_used
            };
            (UsageSource::Header, resolved_used)
        }
        None => {
            if local.is_calibrated {
                (UsageSource::LocalCalibrated, local.used_bytes)
            } else if header_sync_failed
                && header_in_current_cycle
                && let Some(last_known) =
                    header.and_then(SubscriptionHeaderUsage::effective_used_bytes)
            {
                (UsageSource::LocalCalibrated, last_known)
            } else {
                (UsageSource::LocalEstimated, local.used_bytes)
            }
        }
    };

    let total_bytes = header
        .and_then(|h| h.total_bytes)
        .filter(|&t| t > 0)
        .or_else(|| profile.quota_bytes.filter(|&q| q > 0));

    let remaining_bytes = total_bytes.map(|t| t.saturating_sub(used_bytes));
    let usage_ratio = total_bytes.map(|t| used_bytes as f64 / t as f64);
    let is_over_quota = total_bytes.is_some_and(|t| used_bytes >= t);

    let forecast = forecast_usage(
        used_bytes,
        total_bytes,
        local.cycle,
        ledger,
        now_unix_secs,
        tz_offset_secs,
    );

    ResolvedSubscriptionUsage {
        source,
        used_bytes,
        local_estimated_bytes: local.used_bytes,
        total_bytes,
        remaining_bytes,
        usage_ratio,
        is_over_quota,
        cycle: local.cycle,
        remaining_days_in_cycle: local.cycle.remaining_days(today),
        forecast,
        latest_calibration: profile.latest_calibration().copied(),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;
    use crate::traffic_stats::{TrafficBreakdown, TrafficBytes, TrafficTickDelta};

    const GIB: u64 = 1_073_741_824;
    const UTC8: i32 = 8 * 3_600;

    fn d(year: i32, month: u8, day: u8) -> CivilDate {
        CivilDate::try_new(year, month, day).expect("valid date")
    }

    fn local_ts(date: CivilDate, hour: u8, tz_offset_secs: i32) -> i64 {
        date.start_local_secs() + i64::from(hour) * 3_600 - i64::from(tz_offset_secs)
    }

    fn record_weighted(ledger: &mut HourlyTrafficLedger, date: CivilDate, hour: u8, bytes: u64) {
        let tick = TrafficTickDelta {
            global_delta: TrafficBytes::new(0, bytes),
            breakdown: TrafficBreakdown {
                proxy: TrafficBytes::new(0, bytes),
                ..TrafficBreakdown::ZERO
            },
            proxy_weighted: TrafficBytes::new(0, bytes),
            core_restarted: false,
        };
        ledger.record_at_local_hour(date.start_local_hour() + i64::from(hour), &tick);
    }

    #[test]
    fn monthly_billing_cycle_clamps_month_ends_and_tiles_without_gaps_or_overlaps() {
        // reset_day = 31 across leap and non-leap Februaries, 30-day Apr, year boundaries.
        assert_eq!(
            BillingCycle::for_monthly_reset(d(2026, 2, 27), 31),
            BillingCycle {
                start: d(2026, 1, 31),
                end: d(2026, 2, 28)
            }
        );
        assert_eq!(
            BillingCycle::for_monthly_reset(d(2026, 2, 28), 31),
            BillingCycle {
                start: d(2026, 2, 28),
                end: d(2026, 3, 31)
            }
        );
        assert_eq!(
            BillingCycle::for_monthly_reset(d(2024, 2, 28), 31),
            BillingCycle {
                start: d(2024, 1, 31),
                end: d(2024, 2, 29)
            }
        );
        assert_eq!(
            BillingCycle::for_monthly_reset(d(2024, 2, 29), 31),
            BillingCycle {
                start: d(2024, 2, 29),
                end: d(2024, 3, 31)
            }
        );
        assert_eq!(
            BillingCycle::for_monthly_reset(d(2026, 4, 29), 31),
            BillingCycle {
                start: d(2026, 3, 31),
                end: d(2026, 4, 30)
            }
        );
        assert_eq!(
            BillingCycle::for_monthly_reset(d(2026, 4, 30), 31),
            BillingCycle {
                start: d(2026, 4, 30),
                end: d(2026, 5, 31)
            }
        );
        assert_eq!(
            BillingCycle::for_monthly_reset(d(2026, 1, 10), 15),
            BillingCycle {
                start: d(2025, 12, 15),
                end: d(2026, 1, 15)
            }
        );
        assert_eq!(
            BillingCycle::for_monthly_reset(d(2026, 12, 20), 15),
            BillingCycle {
                start: d(2026, 12, 15),
                end: d(2027, 1, 15)
            }
        );
        // Out-of-range reset_day clamped to 1..=31.
        assert_eq!(
            BillingCycle::for_monthly_reset(d(2026, 3, 15), 0),
            BillingCycle::for_monthly_reset(d(2026, 3, 15), 1)
        );
        assert_eq!(
            BillingCycle::for_monthly_reset(d(2026, 2, 28), 99),
            BillingCycle::for_monthly_reset(d(2026, 2, 28), 31)
        );

        // Exhaustive tiling property: across 2023-01-01 .. 2027-01-01 (4 full years including leap 2024)
        // for every reset_day 1..=31, consecutive days either share a cycle or meet edge-to-edge.
        for reset_day in 1..=31 {
            let mut cursor = d(2023, 1, 1);
            let mut prev = BillingCycle::for_monthly_reset(cursor, reset_day);
            assert!(prev.contains_date(cursor));
            for _ in 0..1_461 {
                cursor = cursor.add_days(1);
                let curr = BillingCycle::for_monthly_reset(cursor, reset_day);
                assert!(curr.contains_date(cursor));
                assert!(
                    curr == prev || prev.end == curr.start,
                    "tiling break for reset_day={reset_day} on {cursor}: prev={prev:?} curr={curr:?}"
                );
                prev = curr;
            }
        }
    }

    #[test]
    fn seven_day_extrapolation_and_exhaustion_date_boundaries() {
        let mut ledger = HourlyTrafficLedger::new();
        // 7 calendar days: Dec 4..=Dec 10, 10 GiB/day -> avg_daily = 10 GiB/day.
        for day in 4..=10 {
            record_weighted(&mut ledger, d(2026, 12, day), 12, 10 * GIB);
        }

        let cycle = BillingCycle {
            start: d(2026, 12, 1),
            end: d(2027, 1, 1),
        };
        let now = local_ts(d(2026, 12, 10), 12, UTC8);

        // Used 70 GiB of 120 GiB -> 50 GiB left at 10 GiB/day -> 5.0 days -> Dec 15 12:00 -> Dec 15.
        let f1 = forecast_usage(70 * GIB, Some(120 * GIB), cycle, &ledger, now, UTC8);
        assert_eq!(f1.window_days, 7);
        assert_eq!(f1.window_bytes, 70 * GIB);
        assert_eq!(f1.avg_daily_bytes, 10 * GIB);
        assert!(f1.will_exhaust_in_cycle);
        assert_eq!(f1.estimated_exhaustion_date, Some(d(2026, 12, 15)));
        assert_eq!(f1.days_until_exhaustion, Some(5));
        assert!(f1.projected_cycle_end_bytes >= 120 * GIB);

        // Used 70 GiB of 500 GiB -> remaining 430 GiB takes 43 days, past Jan 1 reset -> won't exhaust!
        let f2 = forecast_usage(70 * GIB, Some(500 * GIB), cycle, &ledger, now, UTC8);
        assert!(!f2.will_exhaust_in_cycle);
        assert_eq!(f2.estimated_exhaustion_date, None);
        assert_eq!(f2.days_until_exhaustion, None);
        assert!(f2.projected_cycle_end_bytes < 500 * GIB);

        // Already over quota -> exhausted today (0 days).
        let f3 = forecast_usage(130 * GIB, Some(120 * GIB), cycle, &ledger, now, UTC8);
        assert!(f3.will_exhaust_in_cycle);
        assert_eq!(f3.estimated_exhaustion_date, Some(d(2026, 12, 10)));
        assert_eq!(f3.days_until_exhaustion, Some(0));

        // Exact boundary tie: Dec 10 00:00 with 7 completed days (Dec 3..=Dec 9) @ 10 GiB/day,
        // cycle ends Dec 15 00:00 (5.0 days remaining), 50 GiB left -> hits exact boundary.
        let mut tie_ledger = HourlyTrafficLedger::new();
        for day in 3..=9 {
            record_weighted(&mut tie_ledger, d(2026, 12, day), 12, 10 * GIB);
        }
        let short_cycle = BillingCycle {
            start: d(2026, 12, 1),
            end: d(2026, 12, 15),
        };
        let now_midnight = local_ts(d(2026, 12, 10), 0, UTC8);
        let f_tie = forecast_usage(
            70 * GIB,
            Some(120 * GIB),
            short_cycle,
            &tie_ledger,
            now_midnight,
            UTC8,
        );
        assert_eq!(f_tie.window_days, 7);
        assert_eq!(f_tie.avg_daily_bytes, 10 * GIB);
        assert!(f_tie.will_exhaust_in_cycle);
        assert_eq!(f_tie.projected_cycle_end_bytes, 120 * GIB);
        // Clamped strictly inside cycle: Dec 14 (last day before Dec 15 reset).
        assert_eq!(f_tie.estimated_exhaustion_date, Some(d(2026, 12, 14)));
        assert_eq!(f_tie.days_until_exhaustion, Some(4));

        // Empty ledger -> 0 burn rate -> never exhausts unless already over quota.
        let empty = HourlyTrafficLedger::new();
        let f_empty = forecast_usage(10 * GIB, Some(100 * GIB), cycle, &empty, now, UTC8);
        assert_eq!(f_empty.window_days, 0);
        assert_eq!(f_empty.avg_daily_bytes, 0);
        assert!(!f_empty.will_exhaust_in_cycle);
        assert_eq!(f_empty.estimated_exhaustion_date, None);
    }

    #[test]
    fn calibration_anchors_same_hour_correctly_records_drift_and_resets_on_new_cycle() {
        let mut ledger = HourlyTrafficLedger::new();
        let mut profile = SubscriptionUsageProfile {
            billing_rule: BillingCycleRule::Monthly { reset_day: 1 },
            quota_bytes: Some(200 * GIB),
            ..SubscriptionUsageProfile::default()
        };

        // Dec 5 hour 14: 5 GiB accumulated before calibration.
        record_weighted(&mut ledger, d(2026, 12, 5), 14, 5 * GIB);
        let t_cal = local_ts(d(2026, 12, 5), 14, UTC8) + 1_800; // 14:30

        // Calibrate to provider-reported 20 GiB -> drift = +15 GiB.
        let rec1 = profile.calibrate(20 * GIB, CalibrationSource::Manual, &ledger, t_cal, UTC8);
        assert_eq!(rec1.predicted_bytes, 5 * GIB);
        assert_eq!(rec1.actual_bytes, 20 * GIB);
        assert_eq!(rec1.drift_bytes, 15 * GIB as i64);
        assert!((rec1.relative_error().unwrap() - 0.75).abs() < 1e-9);

        // Immediately after calibration: estimate is exactly 20 GiB.
        let est0 = profile.estimate_local_cycle_used(&ledger, t_cal, UTC8);
        assert!(est0.is_calibrated);
        assert_eq!(est0.used_bytes, 20 * GIB);

        // More traffic arrives inside the SAME hour (14:45): +2 GiB -> must NOT lose or double-count!
        record_weighted(&mut ledger, d(2026, 12, 5), 14, 2 * GIB);
        let est1 = profile.estimate_local_cycle_used(&ledger, t_cal + 900, UTC8);
        assert_eq!(est1.used_bytes, 22 * GIB);

        // Next hour (15:10): +3 GiB -> 25 GiB.
        record_weighted(&mut ledger, d(2026, 12, 5), 15, 3 * GIB);
        let t_cal2 = local_ts(d(2026, 12, 5), 15, UTC8) + 600;
        let est2 = profile.estimate_local_cycle_used(&ledger, t_cal2, UTC8);
        assert_eq!(est2.used_bytes, 25 * GIB);

        // Second calibration at 23 GiB -> negative drift (-2 GiB, local over-estimated).
        let rec2 = profile.calibrate(23 * GIB, CalibrationSource::Header, &ledger, t_cal2, UTC8);
        assert_eq!(rec2.predicted_bytes, 25 * GIB);
        assert_eq!(rec2.actual_bytes, 23 * GIB);
        assert_eq!(rec2.drift_bytes, -2 * GIB as i64);
        assert_eq!(profile.calibration_history.len(), 2);
        assert_eq!(
            profile.mean_abs_drift_bytes(),
            Some((15 * GIB + 2 * GIB) / 2)
        );

        // New billing cycle starts Jan 1, 2027: old Dec calibration anchor expires automatically!
        record_weighted(&mut ledger, d(2027, 1, 2), 9, 4 * GIB);
        let t_jan = local_ts(d(2027, 1, 2), 10, UTC8);
        let est_new_cycle = profile.estimate_local_cycle_used(&ledger, t_jan, UTC8);
        assert!(!est_new_cycle.is_calibrated);
        assert_eq!(est_new_cycle.used_bytes, 4 * GIB);
    }

    #[test]
    fn resolve_subscription_usage_prioritizes_header_and_falls_back_to_local() {
        let mut ledger = HourlyTrafficLedger::new();
        for day in 4..=10 {
            record_weighted(&mut ledger, d(2026, 12, day), 10, 10 * GIB);
        }
        let now = local_ts(d(2026, 12, 10), 12, UTC8);

        let mut profile = SubscriptionUsageProfile {
            billing_rule: BillingCycleRule::Monthly { reset_day: 1 },
            quota_bytes: Some(200 * GIB),
            ..SubscriptionUsageProfile::default()
        };

        // 1. No header -> falls back to pure local estimate (70 GiB).
        let r_local = resolve_subscription_usage(None, &profile, &ledger, now, UTC8);
        assert_eq!(r_local.source, UsageSource::LocalEstimated);
        assert_eq!(r_local.used_bytes, 70 * GIB);
        assert_eq!(r_local.local_estimated_bytes, 70 * GIB);
        assert_eq!(r_local.total_bytes, Some(200 * GIB));
        assert_eq!(r_local.remaining_bytes, Some(130 * GIB));
        assert!(r_local.forecast.will_exhaust_in_cycle);

        // 2. Calibrate locally to 80 GiB -> still no header -> LocalCalibrated.
        let _ = profile.calibrate(80 * GIB, CalibrationSource::Manual, &ledger, now, UTC8);
        let r_cal = resolve_subscription_usage(None, &profile, &ledger, now, UTC8);
        assert_eq!(r_cal.source, UsageSource::LocalCalibrated);
        assert_eq!(r_cal.used_bytes, 80 * GIB);
        assert_eq!(r_cal.local_estimated_bytes, 80 * GIB);

        // 3. Authoritative HTTP header arrives (even with used=0 or lower than local) -> Header wins!
        let header = SubscriptionHeaderUsage::parse_userinfo_header(
            "upload=10737418240; download=32212254720; total=107374182400; expire=1798761600",
        );
        assert_eq!(header.used_bytes, Some(40 * GIB));
        assert_eq!(header.total_bytes, Some(100 * GIB));
        assert_eq!(header.expire_unix_secs, Some(1_798_761_600));

        let r_hdr = resolve_subscription_usage(Some(&header), &profile, &ledger, now, UTC8);
        assert_eq!(r_hdr.source, UsageSource::Header);
        assert_eq!(r_hdr.used_bytes, 40 * GIB);
        assert_eq!(r_hdr.local_estimated_bytes, 80 * GIB);
        assert_eq!(r_hdr.total_bytes, Some(100 * GIB));
        assert_eq!(r_hdr.remaining_bytes, Some(60 * GIB));
        assert_eq!(
            r_hdr.forecast.estimated_exhaustion_date,
            Some(d(2026, 12, 16))
        );

        // 4. Header with explicit 0 used & total=0 -> used stays 0 (Header), total falls back to local quota.
        let zero_header = SubscriptionHeaderUsage::parse_userinfo_header(
            "upload=0; download=0; total=0; expire=0",
        );
        assert_eq!(zero_header.expire_unix_secs, None);
        let r_zero = resolve_subscription_usage(Some(&zero_header), &profile, &ledger, now, UTC8);
        assert_eq!(r_zero.source, UsageSource::Header);
        assert_eq!(r_zero.used_bytes, 0);
        assert_eq!(r_zero.total_bytes, Some(200 * GIB));

        // 5. Partial header with only total (no upload/download) -> used falls back to local, total from header.
        let partial_header = SubscriptionHeaderUsage::parse_userinfo_header("total=536870912000");
        let r_partial =
            resolve_subscription_usage(Some(&partial_header), &profile, &ledger, now, UTC8);
        assert_eq!(r_partial.source, UsageSource::LocalCalibrated);
        assert_eq!(r_partial.used_bytes, 80 * GIB);
        assert_eq!(r_partial.total_bytes, Some(500 * GIB));
    }
}
