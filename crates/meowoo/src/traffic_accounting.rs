//! Backend runtime for background traffic-split sampling, 90-day atomic persistence,
//! and deduplicated UI summary emission.

use std::path::PathBuf;
use std::time::Duration;

use jiff::{Timestamp, tz::TimeZone};
use meowoo_core_client::CoreClient;
use meowoo_core_manager::paths::atomic_write_private;
use meowoo_model::{
    AppSettings, BillingOffset, OutboundMode, SubscriptionUsageConfig, TrafficAccountingSummary,
    TrafficLedger, TrafficSampler, WeightedConnectionSampleOutcome,
};
use tracing::warn;

fn offset_at(zone: &TimeZone, unix: u64) -> i32 {
    i64::try_from(unix)
        .ok()
        .and_then(|s| Timestamp::from_second(s).ok())
        .map_or(0, |ts| zone.to_offset(ts).seconds())
}

/// Maximum per-request timeout for background `/connections` and `/statistics` accounting polls.
pub(crate) const ACCOUNTING_RPC_TIMEOUT: Duration = Duration::from_secs(2);

/// Shorter timeout used during core stop/teardown so shutdown never stalls if the core is already gone.
pub(crate) const ACCOUNTING_TEARDOWN_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct AccountingCheckpoint {
    sampler: TrafficSampler,
    unassigned_interval: bool,
    needs_baseline: bool,
}

/// Owns the persistent 90-day traffic ledger and live per-core `/connections` sampler.
pub(crate) struct TrafficAccountingRuntime {
    ledger_path: PathBuf,
    ledger: TrafficLedger,
    sampler: TrafficSampler,
    unassigned_interval: bool,
    needs_baseline: bool,
    dirty: bool,
    last_emitted: Option<TrafficAccountingSummary>,
}

impl TrafficAccountingRuntime {
    /// Loads `traffic_ledger.json` if present, prunes buckets older than 90 days,
    /// and immediately persists the pruned ledger if expired buckets were removed.
    pub(crate) fn load(ledger_path: PathBuf, now_unix: u64) -> Self {
        let mut ledger = match std::fs::read_to_string(&ledger_path) {
            Ok(raw) => match serde_json::from_str::<TrafficLedger>(&raw) {
                Ok(parsed) => parsed,
                Err(err) => {
                    warn!(
                        error = %err,
                        "failed to parse traffic_ledger.json; starting with empty ledger"
                    );
                    TrafficLedger::default()
                }
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => TrafficLedger::default(),
            Err(err) => {
                warn!(
                    error = %err,
                    "failed to read traffic_ledger.json; starting with empty ledger"
                );
                TrafficLedger::default()
            }
        };

        let pruned = ledger.prune_older_than_retention(now_unix);
        let mut rt = Self {
            ledger_path,
            ledger,
            sampler: TrafficSampler::new(),
            unassigned_interval: false,
            needs_baseline: false,
            dirty: pruned > 0,
            last_emitted: None,
        };
        if rt.dirty {
            let _ = rt.flush_if_dirty(now_unix);
        }
        rt
    }

    pub(crate) const fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub(crate) fn effective_reset_day(&self, subscription_id: &str, settings: &AppSettings) -> u8 {
        self.ledger.effective_reset_day(subscription_id, settings)
    }

    pub(crate) fn reset_core_cursor(&mut self) {
        self.sampler.reset_for_core_restart();
        self.unassigned_interval = false;
        self.needs_baseline = false;
    }

    pub(crate) fn checkpoint_for_update(
        &mut self,
        now_unix: u64,
    ) -> std::io::Result<AccountingCheckpoint> {
        let _ = self.flush_if_dirty(now_unix);
        if self.dirty {
            return Err(std::io::Error::other("无法写入流量统计"));
        }
        Ok(AccountingCheckpoint {
            sampler: self.sampler.clone(),
            unassigned_interval: self.unassigned_interval,
            needs_baseline: self.needs_baseline,
        })
    }

    pub(crate) async fn resume_live_core(
        &mut self,
        client: &CoreClient,
        mode: OutboundMode,
        settings: &AppSettings,
        now_unix: u64,
        checkpoint: Option<AccountingCheckpoint>,
    ) {
        if let Some(saved) = checkpoint {
            self.sampler = saved.sampler;
            self.unassigned_interval = saved.unassigned_interval;
            self.needs_baseline = saved.needs_baseline;
        } else {
            self.needs_baseline = true;
        }
        let _ = self
            .sample_interval(
                client,
                mode,
                settings,
                now_unix,
                ACCOUNTING_TEARDOWN_TIMEOUT,
            )
            .await;
    }

    pub(crate) async fn finish_subscription_interval(
        &mut self,
        client: &CoreClient,
        mode: OutboundMode,
        previous: &AppSettings,
        now_unix: u64,
    ) {
        if self
            .sample_interval(client, mode, previous, now_unix, ACCOUNTING_RPC_TIMEOUT)
            .await
            .is_none()
        {
            self.unassigned_interval = true;
        }
    }

    /// Samples `/connections` (and falls back to `/statistics` only when short-lived connections
    /// closed between polls in `Rule` mode) and accumulates both raw split bytes and
    /// multiplier-weighted proxy bytes into the current UTC interval.
    ///
    /// Returns `true` when the ledger changed (non-zero delta or expired-bucket pruning).
    pub(crate) async fn sample_from_client(
        &mut self,
        client: &CoreClient,
        mode: OutboundMode,
        settings: &AppSettings,
        now_unix: u64,
        timeout: Duration,
    ) -> bool {
        self.sample_interval(client, mode, settings, now_unix, timeout)
            .await
            .unwrap_or(false)
    }

    async fn sample_interval(
        &mut self,
        client: &CoreClient,
        mode: OutboundMode,
        settings: &AppSettings,
        now_unix: u64,
        timeout: Duration,
    ) -> Option<bool> {
        let client = client.clone().with_timeout(timeout);
        let snap = client.connections().await.ok()?;
        let active_subscription_id = if std::mem::take(&mut self.unassigned_interval) {
            None
        } else {
            Some(settings.active_rule_scope_key())
        };
        let usage_cfg = settings.usage_estimate_for(active_subscription_id);
        let sampled = match self.sampler.sample_with_history(
            &snap,
            mode,
            Some(&usage_cfg),
            self.ledger.domain_history_enabled(),
        ) {
            WeightedConnectionSampleOutcome::Complete(d) => d,
            WeightedConnectionSampleOutcome::NeedsStatisticsFallback(pending) => {
                let stats = client.statistics().await.ok();
                self.sampler
                    .resolve_with_statistics_weighted(pending, stats.as_ref())
            }
        };
        if std::mem::take(&mut self.needs_baseline) {
            return Some(false);
        }
        let reset_day = active_subscription_id
            .map(|id| self.ledger.effective_reset_day(id, settings))
            .unwrap_or(1);
        let changed = self.ledger.record_sample(
            now_unix,
            sampled,
            active_subscription_id,
            reset_day,
            usage_cfg.reset_offset,
            offset_at(&TimeZone::system(), now_unix),
        );
        if changed {
            self.dirty = true;
        }
        Some(changed)
    }

    /// Performs a best-effort final sample before a core stop/restart/teardown, flushes
    /// dirty state atomically to disk, and resets the per-process sampler cursor.
    pub(crate) async fn finalize_before_core_stop(
        &mut self,
        client: Option<&CoreClient>,
        mode: OutboundMode,
        settings: &AppSettings,
        now_unix: u64,
    ) {
        if let Some(c) = client {
            let _ = self
                .sample_from_client(c, mode, settings, now_unix, ACCOUNTING_TEARDOWN_TIMEOUT)
                .await;
        }
        let _ = self.flush_if_dirty(now_unix);
        self.reset_core_cursor();
    }

    /// Prunes expired >90-day buckets and atomically writes `traffic_ledger.json` (`0600`) if dirty.
    pub(crate) fn flush_if_dirty(&mut self, now_unix: u64) -> bool {
        if self.ledger.prune_older_than_retention(now_unix) > 0 {
            self.dirty = true;
        }
        if !self.dirty {
            return false;
        }
        let bytes = match serde_json::to_vec(&self.ledger) {
            Ok(b) => b,
            Err(err) => {
                warn!(error = %err, "failed to serialize traffic ledger");
                return false;
            }
        };
        match atomic_write_private(&self.ledger_path, &bytes) {
            Ok(()) => {
                self.dirty = false;
                true
            }
            Err(err) => {
                warn!(error = %err, "failed to persist traffic_ledger.json");
                false
            }
        }
    }

    pub(crate) fn set_domain_history(&mut self, enabled: bool, now: u64) -> bool {
        if self.ledger.domain_history_enabled() == enabled && !self.dirty {
            return true;
        }
        self.ledger.set_domain_history(enabled);
        self.dirty = true;
        if self.flush_if_dirty(now) {
            return true;
        }
        self.ledger.set_domain_history(false);
        false
    }

    pub(crate) fn configure_subscription(
        &mut self,
        subscription_id: &str,
        config: SubscriptionUsageConfig,
        now_unix: u64,
    ) {
        self.ledger
            .configure_subscription(subscription_id, config, now_unix);
        self.dirty = true;
        let _ = self.flush_if_dirty(now_unix);
    }

    pub(crate) fn calibrate_subscription(
        &mut self,
        subscription_id: &str,
        used_bytes: u64,
        now_unix: u64,
    ) {
        self.ledger
            .calibrate_subscription(subscription_id, used_bytes, now_unix);
        self.dirty = true;
        let _ = self.flush_if_dirty(now_unix);
    }

    pub(crate) fn anchor_provider_subscription(
        &mut self,
        subscription_id: &str,
        used_bytes: u64,
        reset_day: u8,
        now_unix: u64,
    ) {
        self.ledger
            .anchor_provider_subscription(subscription_id, used_bytes, reset_day, now_unix);
        self.dirty = true;
        let _ = self.flush_if_dirty(now_unix);
    }

    pub(crate) fn seed_subscription_anchors_from_settings(
        &mut self,
        settings: &AppSettings,
        now_unix: u64,
    ) {
        let mut seeded = false;
        for sub in &settings.subscriptions {
            if let Some(used_bytes) = sub.used_bytes {
                let reset_day = self.ledger.effective_reset_day(&sub.id, settings);
                let synced_at = sub.userinfo_synced_at_unix.unwrap_or(now_unix);
                if self.ledger.ensure_provider_anchor_seeded(
                    &sub.id, used_bytes, reset_day, synced_at, now_unix,
                ) {
                    seeded = true;
                }
            }
        }
        if seeded {
            self.dirty = true;
            let _ = self.flush_if_dirty(now_unix);
        }
    }

    pub(crate) fn has_current_cycle_anchor(
        &self,
        subscription_id: &str,
        reset_day: u8,
        zone: BillingOffset,
        now_unix: u64,
    ) -> bool {
        let Some(rec) = self.ledger.subscription_usage.get(subscription_id) else {
            return false;
        };
        if rec.calibration.calibrated_at_unix == 0 {
            return false;
        }
        zone.cycle_key(rec.calibration.calibrated_at_unix, reset_day)
            == zone.cycle_key(now_unix, reset_day)
    }

    pub(crate) fn remove_subscription(&mut self, subscription_id: &str, now_unix: u64) {
        if self.ledger.remove_subscription(subscription_id) {
            self.dirty = true;
            let _ = self.flush_if_dirty(now_unix);
        }
    }

    pub(crate) fn reset_subscription_calibration(&mut self, subscription_id: &str, now_unix: u64) {
        if self
            .ledger
            .reset_subscription_calibration(subscription_id, now_unix)
        {
            self.dirty = true;
            let _ = self.flush_if_dirty(now_unix);
        }
    }

    /// Produces a summary only when emitting is permitted and either `force` is true or
    /// semantic content (excluding `as_of_unix`) changed since the last emission.
    pub(crate) fn next_summary_to_emit(
        &self,
        main_visible: bool,
        force: bool,
        now_unix: u64,
        settings: &AppSettings,
    ) -> Option<TrafficAccountingSummary> {
        if !main_visible && !force {
            return None;
        }
        let zone = TimeZone::system();
        let next = self
            .ledger
            .summarize_with_local_time(now_unix, settings, |ts| offset_at(&zone, ts));
        if !force
            && self
                .last_emitted
                .as_ref()
                .is_some_and(|prev| summaries_semantically_equal(prev, &next))
        {
            return None;
        }
        Some(next)
    }

    pub(crate) fn mark_emitted(&mut self, summary: TrafficAccountingSummary) {
        self.last_emitted = Some(summary);
    }
}

fn summaries_semantically_equal(
    a: &TrafficAccountingSummary,
    b: &TrafficAccountingSummary,
) -> bool {
    a.local_offset_seconds == b.local_offset_seconds
        && a.local_day_epoch() == b.local_day_epoch()
        && a.unclassified_by_day == b.unclassified_by_day
        && a.domain_history_enabled == b.domain_history_enabled
        && a.sampled_rankings == b.sampled_rankings
        && a.today == b.today
        && a.last_7d == b.last_7d
        && a.last_30d == b.last_30d
        && a.last_90d == b.last_90d
        && a.hourly_bucket_count == b.hourly_bucket_count
        && a.daily_history == b.daily_history
        && a.subscription_daily_history == b.subscription_daily_history
        && a.active_subscription_usage == b.active_subscription_usage
        && a.subscription_usages == b.subscription_usages
        && a.subscription_usages.values().all(|sub| {
            let zone = sub.config.reset_offset;
            zone.day_epoch(a.as_of_unix) == zone.day_epoch(b.as_of_unix)
        })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use meowoo_model::{SECS_PER_HOUR, TRAFFIC_RETENTION_HOURS, TrafficSplitBytes};

    use super::*;

    #[test]
    fn domain_sampling_requires_consent_and_clears_only_hosts_on_disk() {
        use meowoo_model::{ConnectionEntry, ConnectionsSnapshot, StatsRange};
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("ledger.json");
        let now = 1_796_390_400;
        let mut rt = TrafficAccountingRuntime::load(path.clone(), now);
        let sample = |rt: &mut TrafficAccountingRuntime, n: u64, host: &str| {
            let mut conn = ConnectionEntry {
                id: "cursor".into(),
                download: n,
                chains: vec!["DIRECT".into()],
                ..Default::default()
            };
            conn.metadata.host = host.into();
            conn.metadata.process = "Browser".into();
            let snap = ConnectionsSnapshot {
                connections: vec![conn],
                download_total: n,
                ..Default::default()
            };
            let WeightedConnectionSampleOutcome::Complete(sample) = rt.sampler.sample_with_history(
                &snap,
                OutboundMode::Rule,
                None,
                rt.ledger.domain_history_enabled(),
            ) else {
                panic!("unexpected fallback")
            };
            rt.dirty = rt
                .ledger
                .record_sample(now, sample, None, 1, Default::default(), 0);
            assert!(rt.flush_if_dirty(now));
        };
        sample(&mut rt, 20, "private.example");
        assert!(
            !std::fs::read_to_string(&path)
                .unwrap()
                .contains("private.example")
        );
        assert!(rt.set_domain_history(true, now));
        sample(&mut rt, 40, "Private.Example.");
        sample(&mut rt, 50, "example.test/?secret");
        sample(&mut rt, 70, "127.0.0.1");
        let mut rt = TrafficAccountingRuntime::load(path.clone(), now);
        let summary = rt.ledger.summarize(now, &[], None);
        assert!(summary.domain_history_enabled);
        let rank = &summary.sampled_rankings[&StatsRange::Today].domains;
        assert_eq!(rank.items.len(), 1);
        assert_eq!(rank.items[0].name, "private.example");
        assert_eq!(rank.sampled_bytes, 20);
        assert!(rt.set_domain_history(false, now));
        let raw = std::fs::read_to_string(&path).unwrap();
        for secret in ["example", "127.0.0.1", "secret"] {
            assert!(!raw.contains(secret));
        }
        let cleared = TrafficAccountingRuntime::load(path, now)
            .ledger
            .summarize(now, &[], None);
        assert!(!cleared.domain_history_enabled);
        assert_eq!(cleared.today.direct_down, 70);
        assert!(
            cleared.sampled_rankings[&StatsRange::Today]
                .domains
                .items
                .is_empty()
        );
        assert_eq!(
            cleared.sampled_rankings[&StatsRange::Today]
                .apps
                .sampled_bytes,
            70
        );
        let mut unwritable = TrafficAccountingRuntime::load(tmp.path().into(), now);
        assert!(!unwritable.set_domain_history(true, now));
        assert!(!unwritable.ledger.domain_history_enabled());
    }

    #[test]
    fn legacy_global_traffic_stays_unassigned_and_scoped_traffic_survives_reload() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("traffic_ledger.json");
        let now = 1_796_390_400;
        let old = serde_json::json!({"hourly_buckets":{(now / SECS_PER_HOUR).to_string():{"proxy_down":2048}}, "subscription_usage":{"first":{},"second":{}}});
        atomic_write_private(&path, old.to_string().as_bytes()).unwrap();
        let mut accounting = TrafficAccountingRuntime::load(path.clone(), now);
        accounting.dirty = accounting.ledger.record_delta_weighted(
            now,
            TrafficSplitBytes {
                proxy_down: 1024,
                ..Default::default()
            },
            512,
            Some("first"),
            1,
        );
        assert!(accounting.flush_if_dirty(now));
        let restored = TrafficAccountingRuntime::load(path, now);
        let summary = restored.ledger.summarize(now, &[], Some("first"));
        assert_eq!(summary.today.proxy_down, 3072);
        assert_eq!(
            summary.subscription_usages["first"].cycle_weighted_proxy_bytes,
            512
        );
        assert_eq!(
            summary.subscription_usages["second"].cycle_weighted_proxy_bytes,
            0
        );
    }

    #[test]
    fn load_prunes_expired_buckets_on_disk_and_sets_0600_permissions() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("traffic_ledger.json");
        let now_unix = 1_796_390_400;
        let now_hour = now_unix / SECS_PER_HOUR;

        let mut seed = TrafficLedger::default();
        seed.hourly_buckets.insert(
            now_hour - TRAFFIC_RETENTION_HOURS - 2,
            TrafficSplitBytes {
                proxy_up: 1_000,
                proxy_down: 2_000,
                direct_up: 300,
                direct_down: 400,
            },
        );
        seed.hourly_buckets.insert(
            now_hour - 24,
            TrafficSplitBytes {
                proxy_up: 500,
                proxy_down: 600,
                direct_up: 100,
                direct_down: 200,
            },
        );
        seed.calibrate_subscription("sub-1", 42_000, now_unix - 120);
        let raw = serde_json::to_vec_pretty(&seed).expect("serialize seed");
        atomic_write_private(&path, &raw).expect("write seed");

        let rt = TrafficAccountingRuntime::load(path.clone(), now_unix);
        assert!(!rt.is_dirty(), "startup prune must flush immediately");

        let persisted: TrafficLedger =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read persisted"))
                .expect("parse persisted");
        assert_eq!(persisted.hourly_buckets.len(), 1);
        assert!(persisted.hourly_buckets.contains_key(&(now_hour - 24)));
        assert_eq!(
            persisted
                .subscription_usage
                .get("sub-1")
                .expect("sub-1 calibration")
                .calibration
                .baseline_used_bytes,
            42_000
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).expect("meta").permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "traffic_ledger.json must be 0600");
        }
    }

    #[test]
    fn emission_gating_suppresses_hidden_and_unchanged_summaries() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("traffic_ledger.json");
        let now_unix = 1_796_390_400;
        let mut rt = TrafficAccountingRuntime::load(path, now_unix);
        let settings = AppSettings::default();

        // Hidden + not forced -> never emits.
        assert!(
            rt.next_summary_to_emit(false, false, now_unix, &settings)
                .is_none()
        );

        // Visible -> emits once, then suppresses unchanged timestamp-only ticks.
        let first = rt
            .next_summary_to_emit(true, false, now_unix, &settings)
            .expect("initial visible summary");
        rt.mark_emitted(first);
        assert!(
            rt.next_summary_to_emit(true, false, now_unix + 10, &settings)
                .is_none(),
            "timestamp-only tick with identical counters must not re-emit"
        );

        // Forced (e.g. reopen or explicit calibration command) -> emits even if counters unchanged.
        assert!(
            rt.next_summary_to_emit(false, true, now_unix + 20, &settings)
                .is_some()
        );
    }

    #[test]
    fn calibrated_daily_deltas_persist_across_reload_and_legacy_ledger_loads_cleanly() {
        use meowoo_model::{
            StatsUsageConfig, SubscriptionKind, SubscriptionMeta, resolve_usage_view,
        };

        const GIB: u64 = 1_073_741_824;
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("traffic_ledger.json");
        let ts_dec14 = 1_797_249_600u64;
        let ts_dec15 = ts_dec14 + 86_400;
        let ts_dec17 = ts_dec14 + 3 * 86_400;

        let sub = SubscriptionMeta {
            id: "sub-cal".into(),
            name: "Sub Cal".into(),
            kind: SubscriptionKind::LocalFile,
            ..Default::default()
        };
        let cfg = StatsUsageConfig {
            quota_bytes: Some(150 * GIB),
            reset_day: 1,
            ..Default::default()
        };
        let mut settings = AppSettings {
            active_subscription_id: Some("sub-cal".into()),
            subscriptions: vec![sub.clone()],
            ..Default::default()
        };
        settings
            .usage_estimates
            .insert("sub-cal".into(), cfg.clone());

        let mut rt = TrafficAccountingRuntime::load(path.clone(), ts_dec14);
        rt.calibrate_subscription("sub-cal", 90 * GIB, ts_dec14);
        rt.dirty = rt.ledger.record_delta_weighted(
            ts_dec15,
            TrafficSplitBytes {
                proxy_down: GIB,
                ..Default::default()
            },
            2 * GIB,
            Some("sub-cal"),
            1,
        );
        assert!(rt.flush_if_dirty(ts_dec15));

        let reloaded = TrafficAccountingRuntime::load(path, ts_dec17);
        let summary = reloaded.ledger.summarize_with_settings(ts_dec17, &settings);
        let view = resolve_usage_view(Some(&sub), &cfg, None, Some(&summary), None);
        assert_eq!(view.used_bytes, 92 * GIB);
        assert_eq!(view.post_anchor_delta_bytes, 2 * GIB);
        assert!(view.curve.points[..13].iter().all(Option::is_none));
        assert_eq!(view.curve.points[13], Some(90 * GIB));
        assert_eq!(view.curve.points[14], Some(92 * GIB));
        assert_eq!(view.curve.points[16], Some(92 * GIB));

        let legacy_path = tmp.path().join("legacy_ledger.json");
        let legacy_json = serde_json::json!({
            "schema_version": 1,
            "hourly_buckets": {},
            "subscription_usage": {
                "sub-cal": {
                    "config": { "enabled": true, "quota_bytes": 150 * GIB, "reset_day": 1 },
                    "calibration": {
                        "baseline_used_bytes": 40 * GIB,
                        "calibrated_at_unix": ts_dec14,
                        "delta_since_calibration_bytes": 3 * GIB,
                        "cycle_key": "2026-12-01",
                        "source": "manual"
                    }
                }
            },
            "updated_at_unix": ts_dec17
        });
        atomic_write_private(&legacy_path, legacy_json.to_string().as_bytes())
            .expect("write legacy ledger");
        let legacy_rt = TrafficAccountingRuntime::load(legacy_path, ts_dec17);
        let legacy_sum = legacy_rt
            .ledger
            .summarize_with_settings(ts_dec17, &settings);
        let legacy_view = resolve_usage_view(Some(&sub), &cfg, None, Some(&legacy_sum), None);
        assert_eq!(legacy_view.used_bytes, 43 * GIB);
        assert!(legacy_view.curve.points[..13].iter().all(Option::is_none));
        assert_eq!(legacy_view.curve.points[13], Some(40 * GIB));
        assert_eq!(legacy_view.curve.points[16], Some(43 * GIB));
    }
}
