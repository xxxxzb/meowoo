//! Pure subscription billing cycle rules and half-open `[start, end)` calendar windows.

use serde::{Deserialize, Serialize};

use crate::traffic_stats::{CivilDate, days_in_month};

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

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;

    fn d(year: i32, month: u8, day: u8) -> CivilDate {
        CivilDate::try_new(year, month, day).expect("valid date")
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
