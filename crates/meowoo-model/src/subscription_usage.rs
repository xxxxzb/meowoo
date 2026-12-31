//! Pure subscription billing cycle rules and half-open `[start, end)` calendar windows.

use std::{fmt, str::FromStr};

use serde::{Deserialize, Serialize};

use crate::traffic_stats::{CivilDate, MAX_UTC_DAY, days_in_month};

/// A provider's fixed offset in minutes east of UTC. Legacy subscriptions reset in UTC.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "i16", into = "i16")]
pub struct BillingOffset(i16);

impl BillingOffset {
    #[must_use]
    pub fn from_minutes(minutes: i16) -> Option<Self> {
        ((-720..=840).contains(&minutes) && minutes % 15 == 0).then_some(Self(minutes))
    }

    pub(crate) fn calendar_day(self, unix_secs: u64) -> i64 {
        self.day_epoch(unix_secs).min(MAX_UTC_DAY) as i64
    }

    #[must_use]
    pub fn date(self, unix_secs: u64) -> CivilDate {
        CivilDate::from_unix_days(self.calendar_day(unix_secs))
    }

    #[must_use]
    pub fn cycle(self, unix_secs: u64, reset_day: u8) -> BillingCycle {
        BillingCycle::for_monthly_reset(self.date(unix_secs), reset_day)
    }

    #[must_use]
    pub fn same_cycle(self, now: u64, other: u64, reset_day: u8) -> bool {
        self.day_epoch(now) == self.day_epoch(other)
            || self.cycle(now, reset_day).contains_unix(self, other)
    }

    #[must_use]
    pub fn cycle_key(self, unix_secs: u64, reset_day: u8) -> String {
        crate::traffic_stats::cycle_key(self.cycle(unix_secs, reset_day).start)
    }

    #[must_use]
    pub fn day_epoch(self, unix_secs: u64) -> u64 {
        unix_secs.saturating_add_signed(i64::from(self.0) * 60) / crate::SECS_PER_DAY
    }
}

impl From<i16> for BillingOffset {
    fn from(minutes: i16) -> Self {
        Self::from_minutes(minutes).unwrap_or_default()
    }
}

impl From<BillingOffset> for i16 {
    fn from(offset: BillingOffset) -> Self {
        offset.0
    }
}

impl fmt::Display for BillingOffset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sign = if self.0 < 0 { '-' } else { '+' };
        let minutes = self.0.abs();
        write!(f, "UTC{sign}{:02}:{:02}", minutes / 60, minutes % 60)
    }
}

impl FromStr for BillingOffset {
    type Err = &'static str;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        const INVALID: &str = "重置时区请输入 −12:00 至 +14:00 的 UTC 偏移，如 +08:00 或 +05:30";
        let input = input.trim();
        let input = input.strip_prefix("UTC").unwrap_or(input).trim();
        let (sign, digits) = match input.strip_prefix(['-', '−']) {
            Some(rest) => (-1, rest),
            None => (1, input.strip_prefix('+').unwrap_or(input)),
        };
        let (hours, minutes) = digits.split_once(':').unwrap_or((digits, "00"));
        if hours.len() > 2 || minutes.len() != 2 || digits.contains(['+', '-']) {
            return Err(INVALID);
        }
        let h: i16 = hours.parse().map_err(|_| INVALID)?;
        let m: i16 = minutes.parse().map_err(|_| INVALID)?;
        if m >= 60 {
            return Err(INVALID);
        }
        Self::from_minutes(sign * (h * 60 + m)).ok_or(INVALID)
    }
}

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
        let CivilDate { year, month, .. } = today;
        let reset = monthly_reset(year, month, reset_day);
        if today.day >= reset.day || reset.day <= 1 {
            let end = if month >= 12 {
                monthly_reset(year.saturating_add(1), 1, reset_day)
            } else {
                monthly_reset(year, month + 1, reset_day)
            };
            Self { start: reset, end }
        } else {
            let start = if month <= 1 {
                monthly_reset(year.saturating_sub(1), 12, reset_day)
            } else {
                monthly_reset(year, month - 1, reset_day)
            };
            Self { start, end: reset }
        }
    }

    /// Normalizes a fixed `[start, end)` window so `end` is always at least 1 day after `start`.
    #[must_use]
    pub const fn from_fixed_window(start: CivilDate, end: CivilDate) -> Self {
        let end = if end.to_unix_days() <= start.to_unix_days() {
            start.add_days(1)
        } else {
            end
        };
        Self { start, end }
    }

    /// Total calendar days in this billing cycle (`>= 1`).
    #[must_use]
    pub const fn total_days(self) -> u32 {
        bounded_days(self.start, self.end, 1, u32::MAX)
    }

    /// Whole calendar days elapsed before `today` (clamped to `0..=total_days`).
    #[must_use]
    pub const fn elapsed_days(self, today: CivilDate) -> u32 {
        bounded_days(self.start, today, 0, self.total_days())
    }

    /// Remaining calendar days from `today` until `end` (clamped to `>= 0`).
    #[must_use]
    pub const fn remaining_days(self, today: CivilDate) -> u32 {
        bounded_days(today, self.end, 0, u32::MAX)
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
        self.contains_day(date.to_unix_days())
    }

    pub(crate) fn contains_unix(self, zone: BillingOffset, ts: u64) -> bool {
        self.contains_day(zone.calendar_day(ts))
    }

    pub(crate) fn provider_usage(
        self,
        zone: BillingOffset,
        sub: &crate::SubscriptionMeta,
    ) -> Option<u64> {
        let (used, at) = sub.synced_usage()?;
        self.contains_unix(zone, at).then_some(used)
    }

    const fn contains_day(self, day: i64) -> bool {
        day >= self.start.to_unix_days() && day < self.end.to_unix_days()
    }

    #[must_use]
    pub const fn contains_local_hour(self, local_hour: i64) -> bool {
        local_hour >= self.start_local_hour() && local_hour < self.end_local_hour()
    }
}

const fn bounded_days(start: CivilDate, end: CivilDate, min: u32, max: u32) -> u32 {
    match end.to_unix_days().saturating_sub(start.to_unix_days()) {
        days if days < min as i64 => min,
        days if days > max as i64 => max,
        days => days as u32,
    }
}

const fn monthly_reset(year: i32, month: u8, reset_day: u8) -> CivilDate {
    let last = days_in_month(year, month);
    let requested = if reset_day == 0 { 1 } else { reset_day };
    let day = if requested > last { last } else { requested };
    CivilDate { year, month, day }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;

    fn d(year: i32, month: u8, day: u8) -> CivilDate {
        CivilDate::try_new(year, month, day).expect("valid date")
    }

    #[test]
    fn offsets_round_trip_and_reject_embedded_signs() {
        for minutes in (-720..=840).step_by(15) {
            let zone = BillingOffset::from(minutes);
            assert_eq!(zone.to_string().parse(), Ok(zone));
        }
        for malformed in ["++1", "--1", "−-0", "UTC+1:+0", "+:00", "UTC−2:-0", "00:−0"] {
            assert!(malformed.parse::<BillingOffset>().is_err(), "{malformed}");
        }
    }

    #[test]
    fn same_cycle_matches_monthly_calendar_across_offsets_and_extreme_timestamps() {
        for minutes in (-720..=840).step_by(15) {
            let zone = BillingOffset::from(minutes);
            for reset in [0, 1, 28, 29, 30, 31, 255] {
                for unix in [0, 1_709_251_200, 1_735_689_600, 253_402_300_799, u64::MAX] {
                    let key = |ts| BillingCycle::for_monthly_reset(zone.date(ts), reset).start;
                    for shift in [-2_678_400, -86_400, -1, 0, 1, 86_400, 2_678_400] {
                        let other = unix.saturating_add_signed(shift);
                        assert_eq!(zone.same_cycle(unix, other, reset), key(unix) == key(other));
                    }
                }
            }
        }
    }

    #[test]
    fn monthly_billing_cycle_clamps_month_ends_and_tiles_without_gaps_or_overlaps() {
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
        assert_eq!(
            BillingCycle::for_monthly_reset(d(2026, 3, 15), 0),
            BillingCycle::for_monthly_reset(d(2026, 3, 15), 1)
        );
        assert_eq!(
            BillingCycle::for_monthly_reset(d(2026, 2, 28), 99),
            BillingCycle::for_monthly_reset(d(2026, 2, 28), 31)
        );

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
    fn calendar_distances_cap_elapsed_days_but_count_all_days_until_a_future_end() {
        let start = d(2024, 2, 28);
        let cycle = BillingCycle::from_fixed_window(start, d(2024, 3, 1));
        for (delta, elapsed, remaining) in [(-2, 0, 4), (0, 0, 2), (1, 1, 1), (2, 2, 0), (3, 2, 0)]
        {
            let today = start.add_days(delta);
            assert_eq!(cycle.elapsed_days(today), elapsed);
            assert_eq!(cycle.remaining_days(today), remaining);
        }
        let long = BillingCycle::from_fixed_window(start, d(i32::MAX, 1, 1));
        assert_eq!(long.total_days(), u32::MAX);
        assert_eq!(long.remaining_days(start), u32::MAX);
        assert_eq!(long.elapsed_days(long.end), u32::MAX);
    }

    #[test]
    fn fixed_window_normalizes_inverted_end_to_single_day() {
        let normalized = BillingCycleRule::FixedWindow {
            start: d(2026, 12, 10),
            end: d(2026, 12, 5),
        }
        .cycle_for_date(d(2026, 12, 10));
        assert_eq!(normalized.start, d(2026, 12, 10));
        assert_eq!(normalized.end, d(2026, 12, 11));
        assert_eq!(normalized.total_days(), 1);
    }
}
