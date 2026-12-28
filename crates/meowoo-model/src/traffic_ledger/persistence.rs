//! v1 reads hour totals. v2 adds `intervals` to them. v3 stores precision under
//! separate keys so both older readers see the same totals, exactly once.

use std::ops::AddAssign;

use serde::Serializer;

use super::*;

const SLOTS_PER_HOUR: u64 = SECS_PER_HOUR / SLOT;
type Hours<'a, T> = Cow<'a, Buckets<T>>;

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct LedgerFile<'a> {
    schema_version: u32,
    hourly_buckets: Hours<'a, TrafficSplitBytes>,
    #[serde(skip_serializing_if = "Option::is_none")]
    original_hours: Option<Hours<'a, TrafficSplitBytes>>,
    #[serde(alias = "intervals", skip_serializing_if = "BTreeMap::is_empty")]
    quarter_hours: Cow<'a, Buckets<TrafficInterval>>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    daily_ranks: Cow<'a, Buckets<SampleRanks>>,
    domain_history_enabled: bool,
    subscription_usage: Cow<'a, BTreeMap<String, SubscriptionUsageRecord>>,
    updated_at_unix: u64,
}

fn hourly_totals<'a, H: Clone + Default, Q>(
    hours: &'a Buckets<H>,
    quarters: &Buckets<Q>,
    add: impl Fn(&mut H, &Q),
) -> (Hours<'a, H>, Option<Hours<'a, H>>) {
    let mut totals = Cow::Borrowed(hours);
    let mut samples = quarters.iter().peekable();
    while let Some((&slot, first)) = samples.next() {
        let key = slot / SLOTS_PER_HOUR;
        let hour = totals.to_mut().entry(key).or_default();
        add(hour, first);
        while let Some((_, next)) = samples.next_if(|&(&s, _)| s / SLOTS_PER_HOUR == key) {
            add(hour, next);
        }
    }
    let original = (!quarters.is_empty()).then_some(Cow::Borrowed(hours));
    (totals, original)
}

impl Serialize for TrafficLedger {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let (hourly_buckets, original_hours) =
            hourly_totals(&self.hourly_buckets, &self.intervals, |h, q| {
                h.add_assign(q.split)
            });
        LedgerFile {
            schema_version: self.schema_version,
            hourly_buckets,
            original_hours,
            quarter_hours: Cow::Borrowed(&self.intervals),
            daily_ranks: Cow::Borrowed(&self.daily_ranks),
            domain_history_enabled: self.domain_history_enabled,
            subscription_usage: Cow::Borrowed(&self.subscription_usage),
            updated_at_unix: self.updated_at_unix,
        }
        .serialize(serializer)
    }
}

impl From<LedgerFile<'_>> for TrafficLedger {
    fn from(file: LedgerFile<'_>) -> Self {
        Self {
            schema_version: file.schema_version,
            hourly_buckets: file
                .original_hours
                .unwrap_or(file.hourly_buckets)
                .into_owned(),
            intervals: file.quarter_hours.into_owned(),
            daily_ranks: file.daily_ranks.into_owned(),
            domain_history_enabled: file.domain_history_enabled,
            subscription_usage: file.subscription_usage.into_owned(),
            updated_at_unix: file.updated_at_unix,
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct UsageFile<'a> {
    config: SubscriptionUsageConfig,
    calibration: Cow<'a, SubscriptionUsageCalibration>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    hourly: Hours<'a, SubscriptionHour>,
    #[serde(skip_serializing_if = "Option::is_none")]
    original_hours: Option<Hours<'a, SubscriptionHour>>,
    #[serde(alias = "intervals", skip_serializing_if = "BTreeMap::is_empty")]
    quarter_hours: Cow<'a, Buckets<SubscriptionHour>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    anchor_slot_delta: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    original_anchor_slot_delta: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    weighted_carry: Option<u32>,
}

fn later_in_anchor_hour(samples: &Buckets<SubscriptionHour>, anchor: u64) -> u64 {
    let first = anchor / SLOT + 1;
    let end = (anchor / SECS_PER_HOUR + 1) * SLOTS_PER_HOUR;
    samples
        .range(first..end)
        .fold(0u64, |sum, (_, h)| sum.saturating_add(h.weighted))
}

impl AddAssign for SubscriptionHour {
    fn add_assign(&mut self, sample: Self) {
        self.upload = self.upload.saturating_add(sample.upload);
        self.download = self.download.saturating_add(sample.download);
        self.weighted = self.weighted.saturating_add(sample.weighted);
    }
}

impl Serialize for SubscriptionUsageRecord {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // v2 sees one bucket for the whole anchor hour, including its later quarters.
        let extra = self.anchor_slot_delta.map_or(0, |_| {
            later_in_anchor_hour(&self.intervals, self.calibration.calibrated_at_unix)
        });
        let (hourly, original_hours) =
            hourly_totals(&self.hourly, &self.intervals, |h, q| *h += *q);
        UsageFile {
            config: self.config.clone(),
            calibration: Cow::Borrowed(&self.calibration),
            hourly,
            original_hours,
            quarter_hours: Cow::Borrowed(&self.intervals),
            anchor_slot_delta: self.anchor_slot_delta.map(|n| n.saturating_add(extra)),
            original_anchor_slot_delta: self.anchor_slot_delta.filter(|_| extra > 0),
            weighted_carry: self.weighted_carry,
        }
        .serialize(serializer)
    }
}

impl From<UsageFile<'_>> for SubscriptionUsageRecord {
    fn from(file: UsageFile<'_>) -> Self {
        Self {
            config: file.config,
            calibration: file.calibration.into_owned(),
            hourly: file.original_hours.unwrap_or(file.hourly).into_owned(),
            intervals: file.quarter_hours.into_owned(),
            anchor_slot_delta: file.original_anchor_slot_delta.or(file.anchor_slot_delta),
            weighted_carry: file.weighted_carry,
            recent_weighted: BTreeMap::new(),
        }
    }
}

/// A previous release rewrites only hourly totals. Keep the lost precision separately,
/// without copying ranking names, domain consent, plan settings or baseline usage.
#[derive(Serialize, Deserialize)]
pub struct QuarterHourSnapshot {
    updated_at_unix: u64,
    split: Buckets<TrafficInterval>,
    usage: BTreeMap<String, UsagePrecision>,
}

#[derive(Serialize, Deserialize)]
struct UsagePrecision {
    intervals: Buckets<SubscriptionHour>,
    anchor: Option<AnchorPrecision>,
}

#[derive(Serialize, Deserialize)]
struct AnchorPrecision {
    at: u64,
    slot_delta: u64,
    hourly_weighted: u64,
}

impl TrafficLedger {
    #[must_use]
    pub fn has_quarter_hours(&self) -> bool {
        !self.intervals.is_empty() || self.precise_plans().next().is_some()
    }

    fn precise_plans(&self) -> impl Iterator<Item = (&String, &SubscriptionUsageRecord)> {
        self.subscription_usage
            .iter()
            .filter(|(_, r)| !r.intervals.is_empty())
    }

    #[must_use]
    pub fn quarter_hour_snapshot(&self) -> Option<QuarterHourSnapshot> {
        let mut usage = BTreeMap::new();
        for (id, record) in self.precise_plans() {
            let at = record.calibration.calibrated_at_unix;
            let anchor = (at != 0).then(|| AnchorPrecision {
                at,
                slot_delta: record.anchor_remainder(self.updated_at_unix),
                hourly_weighted: weighted(&record.hourly, at / SECS_PER_HOUR),
            });
            let intervals = record.intervals.clone();
            usage.insert(id.clone(), UsagePrecision { intervals, anchor });
        }
        (!self.intervals.is_empty() || !usage.is_empty()).then(|| QuarterHourSnapshot {
            updated_at_unix: self.updated_at_unix,
            split: self.intervals.clone(),
            usage,
        })
    }

    /// Split only bytes present in the hourly totals. v2 may have added new quarters.
    pub fn restore_quarter_hours(&mut self, snapshot: QuarterHourSnapshot, now: u64) -> bool {
        self.restore_quarter_hours_with_local_time(snapshot, now, |_| 0)
    }

    pub fn restore_quarter_hours_with_local_time(
        &mut self,
        mut snapshot: QuarterHourSnapshot,
        now: u64,
        offset_at: impl Fn(u64) -> i32,
    ) -> bool {
        if self.updated_at_unix < snapshot.updated_at_unix
            || self.schema_version >= TRAFFIC_LEDGER_SCHEMA_VERSION && self.has_quarter_hours()
        {
            return false;
        }
        // v1 drops whole hours, v2 prunes by local day. Neither advances the sample clock.
        let oldest_hour = (now / SECS_PER_HOUR).saturating_sub(TRAFFIC_RETENTION_HOURS);
        let first_day = first_retained_day(local_day(now, offset_at(now)));
        let retained = |hour: u64, present: bool| {
            let ts = hour.saturating_mul(SECS_PER_HOUR);
            hour >= oldest_hour && (present || local_day(ts, offset_at(ts)) >= first_day)
        };
        // An unclassified-only snapshot needs at least one explicit zero legacy hour.
        let mut matched = false;
        let hours = residual(
            &self.hourly_buckets,
            &mut snapshot.split,
            retained,
            |h, q| {
                let split = q.split;
                matched |= !split.is_zero() || h.is_zero();
                h.proxy_up = h.proxy_up.checked_sub(split.proxy_up)?;
                h.proxy_down = h.proxy_down.checked_sub(split.proxy_down)?;
                h.direct_up = h.direct_up.checked_sub(split.direct_up)?;
                h.direct_down = h.direct_down.checked_sub(split.direct_down)?;
                Some(())
            },
        );
        let Some(hours) = hours else { return false };
        if !matched && !snapshot.split.is_empty() {
            return false;
        }
        self.hourly_buckets = hours;
        merge(&mut self.intervals, snapshot.split);
        for (id, mut usage) in snapshot.usage {
            let Some(record) = self.subscription_usage.get_mut(&id) else {
                continue;
            };
            let Some(hours) = residual(&record.hourly, &mut usage.intervals, retained, |h, q| {
                h.upload = h.upload.checked_sub(q.upload)?;
                h.download = h.download.checked_sub(q.download)?;
                h.weighted = h.weighted.checked_sub(q.weighted)?;
                Some(())
            }) else {
                continue;
            };
            // v1 drops the billing offset. Never recompute a split anchor in UTC.
            if let Some(saved) = usage.anchor
                && saved.at == record.calibration.calibrated_at_unix
            {
                let hour = weighted(&hours, saved.at / SECS_PER_HOUR);
                let slot = weighted(&record.intervals, saved.at / SLOT);
                record.anchor_slot_delta = Some(
                    saved
                        .slot_delta
                        .saturating_add(hour.saturating_sub(saved.hourly_weighted))
                        .saturating_add(slot),
                );
            }
            record.hourly = hours;
            merge(&mut record.intervals, usage.intervals);
        }
        self.schema_version = TRAFFIC_LEDGER_SCHEMA_VERSION;
        true
    }
}

fn weighted(buckets: &Buckets<SubscriptionHour>, key: u64) -> u64 {
    buckets.get(&key).map_or(0, |h| h.weighted)
}

// Validate each series in isolation before replacing any of its live buckets.
fn residual<H: Clone + Default + PartialEq, Q>(
    hours: &Buckets<H>,
    quarters: &mut Buckets<Q>,
    retained: impl Fn(u64, bool) -> bool,
    mut subtract: impl FnMut(&mut H, &Q) -> Option<()>,
) -> Option<Buckets<H>> {
    let mut remaining = hours.clone();
    let mut valid = Some(());
    quarters.retain(|&slot, sample| {
        let hour = slot / SLOTS_PER_HOUR;
        let total = remaining.get_mut(&hour);
        if !retained(hour, total.is_some()) {
            return false;
        }
        valid = valid.and_then(|_| subtract(total?, sample));
        true
    });
    valid?;
    remaining.retain(|_, h| *h != H::default());
    Some(remaining)
}

fn merge<T: Default + AddAssign>(live: &mut Buckets<T>, saved: Buckets<T>) {
    if live.is_empty() {
        *live = saved;
    } else {
        for (slot, sample) in saved {
            *live.entry(slot).or_default() += sample;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn original_hours_are_written_exactly_when_quarters_contribute() {
        let mut hours = Buckets::new();
        let mut slots = Buckets::new();
        let sample = |weighted| SubscriptionHour {
            weighted,
            ..Default::default()
        };
        hours.insert(1, sample(21));
        let add = |h: &mut SubscriptionHour, q: &SubscriptionHour| *h += *q;
        let (totals, original) = hourly_totals(&hours, &slots, add);
        assert!(matches!(totals, Cow::Borrowed(_)));
        assert!(original.is_none());
        slots.insert(4, sample(11));
        slots.insert(5, sample(19));
        slots.insert(7, sample(31));
        slots.insert(8, sample(u64::MAX));
        slots.insert(9, sample(1));
        let (totals, original) = hourly_totals(&hours, &slots, add);
        assert_eq!(original.as_deref(), Some(&hours));
        assert_eq!(totals[&1], sample(82));
        assert_eq!(totals[&2], sample(u64::MAX));
        assert_eq!(later_in_anchor_hour(&slots, 5 * SLOT + 1), 31);
        let empty = Buckets::new();
        let (totals, original) = hourly_totals(&empty, &slots, add);
        assert!(original.is_some_and(|m| m.is_empty()));
        assert_eq!(totals[&1], sample(61));
    }

    #[test]
    fn partial_snapshot_failure_is_atomic_per_series_and_never_recreates_plans() {
        let now = 1234 * SECS_PER_HOUR;
        let split = TrafficSplitBytes {
            direct_up: 9,
            proxy_down: 10,
            ..Default::default()
        };
        let mut original = TrafficLedger::default();
        for id in ["bad", "good", "deleted"] {
            original.record_delta_weighted(now, split, 20, Some(id), 1);
            original.record_delta_weighted(now + SLOT, split, 30, Some(id), 1);
        }
        let Some(snapshot) = original.quarter_hour_snapshot() else {
            panic!("missing snapshot")
        };
        let mut legacy = TrafficLedger {
            updated_at_unix: now + SLOT,
            schema_version: 2,
            ..Default::default()
        };
        let hour = now / SECS_PER_HOUR;
        legacy.hourly_buckets.insert(
            hour,
            TrafficSplitBytes {
                direct_up: 54,
                proxy_down: 59,
                ..Default::default()
            },
        );
        for (id, weighted) in [("bad", 49), ("good", 55)] {
            let record = legacy.subscription_usage.entry(id.into()).or_default();
            record.hourly.insert(
                hour,
                SubscriptionHour {
                    upload: 0,
                    download: 20,
                    weighted,
                },
            );
        }
        let before = legacy.clone();
        assert!(!legacy.restore_quarter_hours(snapshot, now + SLOT));
        assert_eq!(legacy, before);
        legacy.hourly_buckets.entry(hour).or_default().proxy_down += 1;
        let Some(snapshot) = original.quarter_hour_snapshot() else {
            panic!("missing snapshot")
        };
        assert!(legacy.restore_quarter_hours(snapshot, now + SLOT));
        assert!(legacy.hourly_buckets.is_empty());
        assert_eq!(legacy.intervals, original.intervals);
        assert!(!legacy.subscription_usage.contains_key("deleted"));
        assert_eq!(
            legacy.subscription_usage["bad"],
            before.subscription_usage["bad"]
        );
        let good = &legacy.subscription_usage["good"];
        assert_eq!(good.hourly[&hour].weighted, 5);
        assert_eq!(
            good.intervals,
            original.subscription_usage["good"].intervals
        );
        let Some(snapshot) = original.quarter_hour_snapshot() else {
            panic!("missing snapshot")
        };
        assert!(!legacy.restore_quarter_hours(snapshot, now + SLOT));
    }

    #[test]
    fn unclassified_only_snapshot_requires_an_explicit_empty_hour() {
        let mut ledger = TrafficLedger {
            updated_at_unix: SECS_PER_HOUR,
            ..Default::default()
        };
        let snapshot = || QuarterHourSnapshot {
            updated_at_unix: SECS_PER_HOUR,
            split: BTreeMap::from([(
                SLOTS_PER_HOUR,
                TrafficInterval {
                    unclassified_bytes: 5,
                    ..Default::default()
                },
            )]),
            usage: BTreeMap::new(),
        };
        ledger.hourly_buckets.entry(1).or_default().direct_down = 8;
        assert!(!ledger.restore_quarter_hours(snapshot(), SECS_PER_HOUR));
        assert_eq!(ledger.hourly_buckets[&1].direct_down, 8);
        ledger
            .hourly_buckets
            .insert(1, TrafficSplitBytes::default());
        assert!(ledger.restore_quarter_hours(snapshot(), SECS_PER_HOUR));
        assert_eq!(
            ledger
                .summarize(SECS_PER_HOUR, &[], None)
                .unclassified_by_day,
            [(0, 5)]
        );
    }
}
