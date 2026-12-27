//! v1 reads hour totals. v2 adds `intervals` to them. v3 stores precision under
//! separate keys so both older readers see the same totals, exactly once.

use std::borrow::Cow;

use serde::Serializer;

use super::*;

const SLOTS_PER_HOUR: u64 = SECS_PER_HOUR / SLOT;
type Buckets<T> = BTreeMap<u64, T>;

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct LedgerFile<'a> {
    schema_version: u32,
    hourly_buckets: Buckets<TrafficSplitBytes>,
    #[serde(skip_serializing_if = "Option::is_none")]
    original_hours: Option<Cow<'a, Buckets<TrafficSplitBytes>>>,
    #[serde(alias = "intervals", skip_serializing_if = "BTreeMap::is_empty")]
    quarter_hours: Cow<'a, Buckets<TrafficInterval>>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    daily_ranks: Cow<'a, BTreeMap<u64, SampleRanks>>,
    domain_history_enabled: bool,
    subscription_usage: Cow<'a, BTreeMap<String, SubscriptionUsageRecord>>,
    updated_at_unix: u64,
}

impl Serialize for TrafficLedger {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut hours = self.hourly_buckets.clone();
        for (&slot, bucket) in &self.intervals {
            hours
                .entry(slot / SLOTS_PER_HOUR)
                .or_default()
                .add_assign(bucket.split);
        }
        LedgerFile {
            schema_version: self.schema_version,
            hourly_buckets: hours,
            original_hours: (!self.intervals.is_empty())
                .then_some(Cow::Borrowed(&self.hourly_buckets)),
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
                .map_or(file.hourly_buckets, Cow::into_owned),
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
    hourly: Buckets<SubscriptionHour>,
    #[serde(skip_serializing_if = "Option::is_none")]
    original_hours: Option<Cow<'a, Buckets<SubscriptionHour>>>,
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

impl SubscriptionHour {
    fn add_assign(&mut self, sample: &Self) {
        self.upload = self.upload.saturating_add(sample.upload);
        self.download = self.download.saturating_add(sample.download);
        self.weighted = self.weighted.saturating_add(sample.weighted);
    }
}

impl Serialize for SubscriptionUsageRecord {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut hours = self.hourly.clone();
        for (&slot, sample) in &self.intervals {
            hours
                .entry(slot / SLOTS_PER_HOUR)
                .or_default()
                .add_assign(sample);
        }
        // v2 sees one bucket for the whole anchor hour, including its later quarters.
        let extra = later_in_anchor_hour(&self.intervals, self.calibration.calibrated_at_unix);
        UsageFile {
            config: self.config.clone(),
            calibration: Cow::Borrowed(&self.calibration),
            hourly: hours,
            original_hours: (!self.intervals.is_empty()).then_some(Cow::Borrowed(&self.hourly)),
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
            hourly: file.original_hours.map_or(file.hourly, Cow::into_owned),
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
        !self.intervals.is_empty()
            || self
                .subscription_usage
                .values()
                .any(|r| !r.intervals.is_empty())
    }

    #[must_use]
    pub fn quarter_hour_snapshot(&self) -> Option<QuarterHourSnapshot> {
        if !self.has_quarter_hours() {
            return None;
        }
        Some(QuarterHourSnapshot {
            updated_at_unix: self.updated_at_unix,
            split: self.intervals.clone(),
            usage: self
                .subscription_usage
                .iter()
                .filter(|(_, r)| !r.intervals.is_empty())
                .map(|(id, record)| {
                    let at = record.calibration.calibrated_at_unix;
                    let anchor = (at != 0).then(|| AnchorPrecision {
                        at,
                        slot_delta: record.anchor_remainder(self.updated_at_unix),
                        hourly_weighted: record
                            .hourly
                            .get(&(at / SECS_PER_HOUR))
                            .map_or(0, |h| h.weighted),
                    });
                    let usage = UsagePrecision {
                        intervals: record.intervals.clone(),
                        anchor,
                    };
                    (id.clone(), usage)
                })
                .collect(),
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
        snapshot.split.retain(|&slot, _| {
            let hour = slot / SLOTS_PER_HOUR;
            retained(hour, self.hourly_buckets.contains_key(&hour))
        });
        // An unclassified-only snapshot leaves explicit zero totals in the legacy file.
        if !snapshot.split.is_empty()
            && snapshot.split.iter().all(|(&slot, sample)| {
                sample.split.is_zero()
                    && !self
                        .hourly_buckets
                        .get(&(slot / SLOTS_PER_HOUR))
                        .is_some_and(|h| h.is_zero())
            })
        {
            return false;
        }
        let mut hours = self.hourly_buckets.clone();
        for (&slot, sample) in &snapshot.split {
            let Some(hour) = hours.get_mut(&(slot / SLOTS_PER_HOUR)) else {
                return false;
            };
            let split = sample.split;
            if hour.proxy_up < split.proxy_up
                || hour.proxy_down < split.proxy_down
                || hour.direct_up < split.direct_up
                || hour.direct_down < split.direct_down
            {
                return false;
            }
            hour.proxy_up -= split.proxy_up;
            hour.proxy_down -= split.proxy_down;
            hour.direct_up -= split.direct_up;
            hour.direct_down -= split.direct_down;
        }
        hours.retain(|_, bytes| !bytes.is_zero());
        self.hourly_buckets = hours;
        for (slot, sample) in snapshot.split {
            let bucket = self.intervals.entry(slot).or_default();
            bucket.split.add_assign(sample.split);
            bucket.unclassified_bytes = bucket
                .unclassified_bytes
                .saturating_add(sample.unclassified_bytes);
        }
        for (id, mut usage) in snapshot.usage {
            if let Some(record) = self.subscription_usage.get_mut(&id) {
                usage.intervals.retain(|&slot, _| {
                    let hour = slot / SLOTS_PER_HOUR;
                    retained(hour, record.hourly.contains_key(&hour))
                });
                record.restore_quarter_hours(usage);
            }
        }
        self.schema_version = TRAFFIC_LEDGER_SCHEMA_VERSION;
        true
    }
}

impl SubscriptionUsageRecord {
    fn restore_quarter_hours(&mut self, usage: UsagePrecision) {
        let UsagePrecision { intervals, anchor } = usage;
        let mut hours = self.hourly.clone();
        for (&slot, sample) in &intervals {
            let Some(hour) = hours.get_mut(&(slot / SLOTS_PER_HOUR)) else {
                return;
            };
            if hour.upload < sample.upload
                || hour.download < sample.download
                || hour.weighted < sample.weighted
            {
                return;
            }
            hour.upload -= sample.upload;
            hour.download -= sample.download;
            hour.weighted -= sample.weighted;
        }
        hours.retain(|_, h| h.upload != 0 || h.download != 0 || h.weighted != 0);
        self.hourly = hours;
        // v1 drops the billing offset. Deriving this remainder from its UTC cycle can double-count
        // traffic on the other side of midnight. Preserve a newer calibration if v1 replaced it.
        if let Some(saved) = anchor
            && saved.at == self.calibration.calibrated_at_unix
        {
            let hourly = self
                .hourly
                .get(&(saved.at / SECS_PER_HOUR))
                .map_or(0, |h| h.weighted);
            let slot = self
                .intervals
                .get(&(saved.at / SLOT))
                .map_or(0, |b| b.weighted);
            self.anchor_slot_delta = Some(
                saved
                    .slot_delta
                    .saturating_add(hourly.saturating_sub(saved.hourly_weighted))
                    .saturating_add(slot),
            );
        }
        for (slot, sample) in intervals {
            self.intervals.entry(slot).or_default().add_assign(&sample);
        }
    }
}
