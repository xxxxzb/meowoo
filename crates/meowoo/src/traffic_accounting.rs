//! Backend runtime for background traffic-split sampling, 90-day atomic persistence,
//! and deduplicated UI summary emission.

use std::io::{BufReader, Read as _};
use std::path::PathBuf;
use std::time::Duration;

use jiff::{Timestamp, tz::TimeZone};
use meowoo_core_client::CoreClient;
use meowoo_core_manager::paths::atomic_write_private;
use meowoo_model::{
    AppSettings, BillingOffset, OutboundMode, SampledTrafficDelta, StatsUsageConfig,
    SubscriptionUsageConfig, TRAFFIC_LEDGER_SCHEMA_VERSION, TrafficAccountingSummary,
    TrafficLedger, TrafficSampler, WeightedConnectionSampleOutcome,
};
use tracing::warn;

const SNAPSHOT_EXTENSION: &str = "quarter-hours-v3.json";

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
    #[serde(default)]
    domain_baseline_ready: bool,
}

pub(crate) type TrayUsage = Box<dyn Fn(&TrafficAccountingSummary) + Send + Sync>;

pub(crate) struct UsageAlert {
    pub(crate) scope: String,
    pub(crate) cycle: String,
    pub(crate) recorded_at: u64,
    pub(crate) toast: meowoo_model::ToastNotice,
    pub(crate) threshold: u8,
    pub(crate) notify_system: bool,
}

#[derive(PartialEq, Eq)]
struct SamplePlan {
    subscription: Option<String>,
    usage: StatsUsageConfig,
    mode: OutboundMode,
    include_domains: bool,
}

pub(crate) struct TrafficSample {
    plan: SamplePlan,
    version: u64,
    sampler: TrafficSampler,
    delta: SampledTrafficDelta,
    now_unix: u64,
}

/// Owns the persistent 90-day traffic ledger and live per-core `/connections` sampler.
pub(crate) struct TrafficAccountingRuntime {
    pub(crate) tray_usage: Option<TrayUsage>,
    pub(crate) pending_usage_alerts: Vec<UsageAlert>,
    ledger_path: PathBuf,
    ledger: TrafficLedger,
    sample_version: u64,
    sampler: TrafficSampler,
    unassigned_interval: bool,
    needs_baseline: bool,
    domain_baseline_ready: bool,
    dirty: bool,
    last_emitted: Option<TrafficAccountingSummary>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct PendingUsage {
    scope: String,
    config: Option<meowoo_model::StatsUsageConfig>,
    at: u64,
}

#[derive(serde::Serialize)]
struct PreparedLedger<'a> {
    #[serde(flatten)]
    ledger: &'a TrafficLedger,
    pending_usage: PendingUsage,
}

#[derive(serde::Deserialize)]
struct Recovery {
    pending_usage: PendingUsage,
}

impl TrafficAccountingRuntime {
    /// Loads `traffic_ledger.json` if present, prunes buckets older than 90 days,
    /// and immediately persists the pruned ledger if expired buckets were removed.
    #[cfg(test)]
    pub(crate) fn load(ledger_path: PathBuf, now_unix: u64) -> Self {
        Self::load_for_settings(ledger_path, now_unix, &AppSettings::default())
    }

    pub(crate) fn load_for_settings(
        ledger_path: PathBuf,
        now_unix: u64,
        settings: &AppSettings,
    ) -> Self {
        let mut recovered = false;
        let mut ledger = match std::fs::read_to_string(&ledger_path) {
            Ok(raw) => match serde_json::from_str::<TrafficLedger>(&raw) {
                Ok(mut parsed) => {
                    if raw.contains("\"pending_usage\"")
                        && let Ok(Recovery {
                            pending_usage: pending,
                        }) = serde_json::from_str(&raw)
                    {
                        if settings.usage_estimate(&pending.scope) == pending.config.as_ref()
                            && (pending.scope == meowoo_model::BOOTSTRAP_RULE_SCOPE
                                || settings.subscriptions.iter().any(|s| s.id == pending.scope))
                        {
                            parsed.configure_subscription(
                                &pending.scope,
                                pending.config.unwrap_or_default().to_ledger_config(),
                                pending.at,
                            );
                        }
                        recovered = true;
                    }
                    parsed
                }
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

        let backup = ledger_path.with_extension(SNAPSHOT_EXTENSION);
        let mut dirty =
            ledger.schema_version < TRAFFIC_LEDGER_SCHEMA_VERSION && ledger.has_quarter_hours();
        let snapshot_file = meowoo::private_file::open_read_only(&backup).ok();
        if ledger.updated_at_unix != 0
            && (dirty || !ledger.has_quarter_hours())
            && let Some(file) = &snapshot_file
            && let Ok(snapshot) =
                serde_json::from_reader(BufReader::new(file.take(16 * 1024 * 1024)))
        {
            let zone = TimeZone::system();
            dirty |= ledger.restore_quarter_hours_with_local_time(snapshot, now_unix, |ts| {
                offset_at(&zone, ts)
            });
        }
        if dirty {
            ledger.schema_version = TRAFFIC_LEDGER_SCHEMA_VERSION;
        }
        dirty |= recovered;
        let mut rt = Self {
            tray_usage: None,
            pending_usage_alerts: Vec::new(),
            ledger_path,
            ledger,
            sample_version: 0,
            sampler: TrafficSampler::new(),
            unassigned_interval: false,
            needs_baseline: false,
            // A helper can outlive the resident and still have pre-consent connections.
            domain_baseline_ready: false,
            dirty,
            last_emitted: None,
        };
        let _ = rt.flush_if_dirty(now_unix);
        if !rt.dirty
            && snapshot_file.is_some()
            && (rt.ledger.updated_at_unix != 0 || !rt.ledger_path.exists())
        {
            let _ = std::fs::remove_file(backup);
        }
        rt
    }

    pub(crate) fn save_rollback_snapshot(&self) {
        if !self.dirty
            && let Some(snapshot) = self.ledger.quarter_hour_snapshot()
        {
            let path = self.ledger_path.with_extension(SNAPSHOT_EXTENSION);
            if let Err(err) = serde_json::to_vec(&snapshot)
                .map_err(std::io::Error::other)
                .and_then(|bytes| atomic_write_private(&path, &bytes))
            {
                warn!(error = %err, "failed to preserve quarter-hour precision for rollback");
            }
        }
    }

    fn effective_reset_offset(
        &self,
        subscription_id: &str,
        settings: &AppSettings,
    ) -> BillingOffset {
        self.ledger
            .effective_reset_offset(subscription_id, settings)
    }

    pub(crate) fn reset_core_cursor(&mut self) {
        self.invalidate_samples();
        self.sampler.reset_for_core_restart();
        self.unassigned_interval = false;
        self.needs_baseline = false;
        self.domain_baseline_ready = true;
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
            domain_baseline_ready: self.domain_baseline_ready,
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
            self.domain_baseline_ready = saved.domain_baseline_ready;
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

    pub(crate) async fn sample_interval(
        &mut self,
        client: &CoreClient,
        mode: OutboundMode,
        settings: &AppSettings,
        now_unix: u64,
        timeout: Duration,
    ) -> Option<bool> {
        let sample = self
            .start_sample(client, mode, settings, now_unix, timeout)
            .await?;
        self.commit_sample(sample, mode, settings)
    }

    pub(crate) fn invalidate_samples(&mut self) {
        self.sample_version = self.sample_version.wrapping_add(1);
    }

    pub(crate) fn sample_version(&self) -> u64 {
        self.sample_version
    }

    fn sample_plan(&self, mode: OutboundMode, settings: &AppSettings) -> SamplePlan {
        let scope = (!self.unassigned_interval).then(|| settings.active_rule_scope_key());
        let mut usage = settings.usage_estimate_for(scope);
        if let Some(id) = scope {
            usage.reset_day = self.ledger.effective_reset_day(id, settings);
            usage.reset_offset = self.effective_reset_offset(id, settings);
        }
        SamplePlan {
            subscription: scope.map(str::to_owned),
            usage,
            mode,
            include_domains: self.ledger.domain_history_enabled() && self.domain_baseline_ready,
        }
    }

    pub(crate) fn start_sample(
        &mut self,
        client: &CoreClient,
        mode: OutboundMode,
        settings: &AppSettings,
        now_unix: u64,
        timeout: Duration,
    ) -> impl Future<Output = Option<TrafficSample>> + use<> {
        self.invalidate_samples();
        let version = self.sample_version;
        let client = client.clone().with_timeout(timeout);
        let mut sampler = self.sampler.clone();
        let plan = self.sample_plan(mode, settings);
        async move {
            let snap = client.connections().await.ok()?;
            let delta = match sampler.sample_with_history(
                &snap,
                plan.mode,
                Some(&plan.usage),
                plan.include_domains,
            ) {
                WeightedConnectionSampleOutcome::Complete(d) => d,
                WeightedConnectionSampleOutcome::NeedsStatisticsFallback(pending) => {
                    let stats = client.statistics().await.ok();
                    sampler.resolve_with_statistics_weighted(pending, stats.as_ref())
                }
            };
            Some(TrafficSample {
                plan,
                version,
                sampler,
                delta,
                now_unix,
            })
        }
    }

    pub(crate) fn commit_sample(
        &mut self,
        sample: TrafficSample,
        mode: OutboundMode,
        settings: &AppSettings,
    ) -> Option<bool> {
        if sample.version != self.sample_version || sample.plan != self.sample_plan(mode, settings)
        {
            return None;
        }
        self.sampler = sample.sampler;
        self.domain_baseline_ready = true;
        self.unassigned_interval = false;
        if std::mem::take(&mut self.needs_baseline) {
            return Some(false);
        }
        let zone = TimeZone::system();
        let changed = self.ledger.record_sample_with_local_time(
            sample.now_unix,
            sample.delta,
            sample.plan.subscription.as_deref(),
            sample.plan.usage.reset_day,
            sample.plan.usage.reset_offset,
            |ts| offset_at(&zone, ts),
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

    /// Check expiry even when there has been no traffic since the last flush.
    pub(crate) fn flush_if_dirty(&mut self, now_unix: u64) -> bool {
        let zone = TimeZone::system();
        if self
            .ledger
            .prune_with_local_time(now_unix, |ts| offset_at(&zone, ts))
            > 0
        {
            self.last_emitted = None;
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

    pub(crate) async fn set_domain_history(
        &mut self,
        enabled: bool,
        client: Option<&CoreClient>,
        mode: OutboundMode,
        settings: &AppSettings,
        now: u64,
    ) -> bool {
        if enabled && !self.ledger.domain_history_enabled() {
            self.domain_baseline_ready = false;
            if let Some(client) = client {
                let _ = self
                    .sample_interval(client, mode, settings, now, ACCOUNTING_RPC_TIMEOUT)
                    .await;
            }
        }
        self.persist_domain_history(enabled, now)
    }

    fn persist_domain_history(&mut self, enabled: bool, now: u64) -> bool {
        if self.ledger.domain_history_enabled() == enabled && !self.dirty {
            return true;
        }
        self.invalidate_samples();
        self.ledger.set_domain_history(enabled);
        self.last_emitted = None;
        self.dirty = true;
        if self.flush_if_dirty(now) {
            return true;
        }
        self.ledger.set_domain_history(false);
        false
    }

    pub(crate) fn commit_usage_preferences(
        &mut self,
        scope: &str,
        current: &AppSettings,
        next: &AppSettings,
        now: u64,
        save: impl FnOnce() -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        let config = next.usage_estimate(scope);
        let target = next.usage_estimate_for(Some(scope)).to_ledger_config();
        if config == current.usage_estimate(scope) {
            let mut ledger = self.ledger.clone();
            ledger.configure_subscription(scope, target, now);
            atomic_write_private(&self.ledger_path, &serde_json::to_vec(&ledger)?)?;
            self.ledger = ledger;
            self.dirty = false;
            return Ok(());
        }

        // The settings rename commits the prepared change. Recovery replays it only on a match.
        let prepared = PreparedLedger {
            ledger: &self.ledger,
            pending_usage: PendingUsage {
                scope: scope.to_owned(),
                config: config.cloned(),
                at: now,
            },
        };
        atomic_write_private(&self.ledger_path, &serde_json::to_vec(&prepared)?)?;
        let result = save();
        if result.is_ok() {
            self.ledger.configure_subscription(scope, target, now);
        }
        self.dirty = true;
        self.flush_if_dirty(now);
        result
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
    ) -> bool {
        let previous = self.ledger.subscription_usage.get(subscription_id).cloned();
        self.ledger
            .calibrate_subscription(subscription_id, used_bytes, now_unix);
        self.dirty = true;
        if self.flush_if_dirty(now_unix) {
            return true;
        }
        if let Some(previous) = previous {
            self.ledger
                .subscription_usage
                .insert(subscription_id.to_owned(), previous);
        } else {
            self.ledger.subscription_usage.remove(subscription_id);
        }
        false
    }

    pub(crate) fn anchor_synced_usage(&mut self, subscription_id: &str, settings: &AppSettings) {
        let Some((used, received)) = settings
            .subscriptions
            .iter()
            .find(|sub| sub.id == subscription_id)
            .and_then(|sub| sub.used_bytes.zip(sub.userinfo_synced_at_unix))
        else {
            return;
        };
        let reset_day = self.ledger.effective_reset_day(subscription_id, settings);
        self.anchor_provider_subscription(subscription_id, used, reset_day, received);
    }

    pub(crate) fn apply_local_usage(
        &mut self,
        subscription_id: &str,
        settings: &AppSettings,
        now_unix: u64,
    ) {
        let Some(sub) = settings
            .subscriptions
            .iter()
            .find(|s| s.id == subscription_id)
        else {
            return;
        };
        let reset_day = self.ledger.effective_reset_day(subscription_id, settings);
        let mut ledger_cfg = settings
            .usage_estimate_for(Some(subscription_id))
            .to_ledger_config();
        let zone = self.effective_reset_offset(subscription_id, settings);
        ledger_cfg.reset_offset = zone;
        let has_anchor = self.has_current_cycle_anchor(subscription_id, reset_day, zone, now_unix);
        ledger_cfg.enabled |= has_anchor;
        ledger_cfg.reset_day = Some(reset_day);
        self.configure_subscription(subscription_id, ledger_cfg, now_unix);

        if !has_anchor && let Some(used) = sub.used_bytes {
            let anchor_ts = sub.userinfo_synced_at_unix.unwrap_or(now_unix);
            if zone.cycle_key(anchor_ts, reset_day) == zone.cycle_key(now_unix, reset_day) {
                self.anchor_provider_subscription(subscription_id, used, reset_day, anchor_ts);
            }
        }
    }

    fn anchor_provider_subscription(
        &mut self,
        subscription_id: &str,
        used_bytes: u64,
        reset_day: u8,
        synced_at_unix: u64,
    ) {
        self.ledger.anchor_provider_subscription(
            subscription_id,
            used_bytes,
            reset_day,
            synced_at_unix,
        );
        self.dirty = true;
        let _ = self.flush_if_dirty(synced_at_unix);
    }

    pub(crate) fn seed_subscription_anchors_from_settings(
        &mut self,
        settings: &AppSettings,
        now_unix: u64,
    ) {
        let mut seeded = self.ledger.sync_subscription_clocks(settings, now_unix);
        for sub in &settings.subscriptions {
            let reset_day = self.ledger.effective_reset_day(&sub.id, settings);
            seeded |= self
                .ledger
                .reconcile_provider_anchor(sub, reset_day, now_unix);
        }
        if seeded {
            self.dirty = true;
            let _ = self.flush_if_dirty(now_unix);
        }
    }

    fn has_current_cycle_anchor(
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
        self.pending_usage_alerts
            .retain(|a| a.scope != subscription_id);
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
        self.changed_summary(next, force)
    }

    pub(crate) fn background_budget(
        &self,
        force: bool,
        now: u64,
        settings: &AppSettings,
    ) -> Option<TrafficAccountingSummary> {
        let mut next = self.ledger.summarize_plans_with_settings(now, settings);
        next.local_offset_seconds = offset_at(&TimeZone::system(), now);
        self.changed_summary(next, force)
    }

    fn changed_summary(
        &self,
        next: TrafficAccountingSummary,
        force: bool,
    ) -> Option<TrafficAccountingSummary> {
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

    fn provider_settings(at: u64, used: u64) -> AppSettings {
        AppSettings {
            subscriptions: vec![meowoo_model::SubscriptionMeta {
                id: "sub".into(),
                kind: meowoo_model::SubscriptionKind::Remote,
                used_bytes: Some(used),
                userinfo_synced_at_unix: Some(at),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    #[test]
    fn pending_usage_recovers_only_after_settings_commit_and_only_once() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("ledger.json");
        let now = 1_796_390_400;
        let mut old = provider_settings(now, 10);
        old.usage_estimate_mut(Some("sub")).quota_bytes = Some(500);
        let mut ledger = TrafficLedger::default();
        ledger.configure_subscription(
            "sub",
            old.usage_estimate_for(Some("sub")).to_ledger_config(),
            now,
        );
        ledger.calibrate_subscription("sub", 120, now);
        let mut new = old.clone();
        new.usage_estimate_mut(Some("sub")).quota_bytes = None;
        new.prune_default_usage_estimate(Some("sub"));
        for (saved, committed) in [(&old, false), (&new, true)] {
            let prepared = PreparedLedger {
                ledger: &ledger,
                pending_usage: PendingUsage {
                    scope: "sub".into(),
                    config: new.usage_estimate("sub").cloned(),
                    at: now + 1,
                },
            };
            std::fs::write(&path, serde_json::to_vec(&prepared).unwrap()).unwrap();
            for _ in 0..2 {
                let rt = TrafficAccountingRuntime::load_for_settings(path.clone(), now + 2, saved);
                let record = &rt.ledger.subscription_usage["sub"];
                assert_eq!(
                    record.config.quota_bytes,
                    if committed { None } else { Some(500) }
                );
                assert_eq!(
                    record.calibration.baseline_used_bytes,
                    if committed { 0 } else { 120 }
                );
                assert!(
                    !std::fs::read_to_string(&path)
                        .unwrap()
                        .contains("pending_usage")
                );
            }
        }
    }

    #[test]
    fn provider_snapshot_recovers_after_ledger_write_failure_before_fallback() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("ledger.json");
        let now = 1_796_390_400;
        let mut rt = TrafficAccountingRuntime::load(path.clone(), now);
        rt.anchor_synced_usage("sub", &provider_settings(now, 100));
        let settings = provider_settings(now + 1, 700);
        std::fs::rename(&path, path.with_extension("old")).unwrap();
        std::fs::create_dir(&path).unwrap();
        rt.anchor_synced_usage("sub", &settings);
        assert!(rt.dirty);
        std::fs::remove_dir(&path).unwrap();
        std::fs::rename(path.with_extension("old"), &path).unwrap();

        let mut rt = TrafficAccountingRuntime::load(path.clone(), now + 2);
        rt.seed_subscription_anchors_from_settings(&settings, now + 2);
        rt.apply_local_usage("sub", &settings, now + 3);
        let summary = rt.ledger.summarize_with_settings(now + 3, &settings);
        assert_eq!(summary.subscription_usages["sub"].estimated_used_bytes, 700);
        assert!(rt.calibrate_subscription("sub", 800, now + 4));
        let mut rt = TrafficAccountingRuntime::load(path, now + 5);
        rt.seed_subscription_anchors_from_settings(&settings, now + 5);
        let summary = rt.ledger.summarize_with_settings(now + 5, &settings);
        assert_eq!(summary.subscription_usages["sub"].estimated_used_bytes, 800);
    }

    #[test]
    fn provider_snapshot_counts_only_samples_after_receipt_even_in_the_same_quarter_hour() {
        let start = 1_796_390_400;
        for received in [start + 10, start + 899] {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("ledger.json");
            let settings = provider_settings(received, 920);
            let mut rt = TrafficAccountingRuntime::load(path.clone(), start);
            for (ts, weighted) in [(received - 1, 50), (received, 30), (received + 1, 20)] {
                rt.ledger.record_delta_weighted(
                    ts,
                    TrafficSplitBytes {
                        proxy_down: 10,
                        ..Default::default()
                    },
                    weighted,
                    Some("sub"),
                    1,
                );
            }
            rt.anchor_synced_usage("sub", &settings);
            let mut rt = TrafficAccountingRuntime::load(path, received + 2);
            rt.seed_subscription_anchors_from_settings(&settings, received + 2);
            let summary = rt.ledger.summarize_with_settings(received + 2, &settings);
            assert_eq!(summary.subscription_usages["sub"].estimated_used_bytes, 940);
        }
    }

    #[test]
    fn failed_manual_calibration_does_not_replace_the_saved_anchor() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("ledger.json");
        let now = 1_796_390_400;
        let mut rt = TrafficAccountingRuntime::load(path.clone(), now);
        assert!(rt.calibrate_subscription("sub", 790, now));
        std::fs::rename(&path, path.with_extension("old")).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(!rt.calibrate_subscription("sub", 820, now + 1));
        assert_eq!(
            rt.ledger.subscription_usage["sub"]
                .calibration
                .baseline_used_bytes,
            790
        );
    }

    #[test]
    fn hidden_budget_matches_full_plan_data_without_building_window_rankings() {
        let tmp = tempfile::tempdir().unwrap();
        let now = 1_796_390_400;
        let mut rt = TrafficAccountingRuntime::load(tmp.path().join("ledger.json"), now);
        let settings = AppSettings {
            active_subscription_id: Some("sub".into()),
            ..Default::default()
        };
        rt.calibrate_subscription("sub", 15400, now);
        let plans = rt.background_budget(false, now, &settings).unwrap();
        assert_eq!(
            plans
                .active_subscription_usage
                .as_ref()
                .unwrap()
                .estimated_used_bytes,
            15400
        );
        assert!(plans.sampled_rankings.is_empty() && plans.daily_history.is_empty());
        let all = rt.next_summary_to_emit(true, true, now, &settings).unwrap();
        assert_eq!(plans.local_day_epoch(), all.local_day_epoch());
        assert_eq!(
            plans.active_subscription_usage,
            all.active_subscription_usage
        );
        assert_eq!(
            plans.subscription_daily_history,
            all.subscription_daily_history
        );
        assert_eq!(plans.subscription_usages, all.subscription_usages);
        rt.mark_emitted(plans);
        assert!(rt.background_budget(false, now + 10, &settings).is_none());
    }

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
        assert!(rt.persist_domain_history(true, now));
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
        assert!(rt.persist_domain_history(false, now));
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
        assert!(!unwritable.persist_domain_history(true, now));
        assert!(!unwritable.ledger.domain_history_enabled());
    }

    #[test]
    fn sampled_rankings_and_unclassified_bytes_survive_close_reload_and_expire() {
        use meowoo_model::api::{
            ConnectionEntry, ConnectionsSnapshot, ProxyTrafficTotals, StatisticsSnapshot,
        };
        use meowoo_model::{StatsRange, build_split_period_from_accounting};

        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("traffic_ledger.json");
        let midnight = 1_798_732_800;
        let local = 8 * 3600;
        let mut rt = TrafficAccountingRuntime::load(path.clone(), midnight - 60);
        let mut proxy = ConnectionEntry {
            id: "private-id".into(),
            chains: vec!["HK-01".into(), "Group".into()],
            download: 100,
            rule: "DomainSuffix".into(),
            rule_payload: "secret-payload".into(),
            ..Default::default()
        };
        proxy.metadata.process = "private-path/Browser".into();
        proxy.metadata.host = "private.example".into();
        let dns = ConnectionEntry {
            id: "lookup".into(),
            chains: vec!["DNS".into()],
            download: 15,
            ..Default::default()
        };
        for (ts, downloaded, changed) in [
            (midnight - 60, 100, true),
            (midnight - 25, 100, false),
            (midnight + 60, 130, true),
        ] {
            proxy.download = downloaded;
            let snapshot = ConnectionsSnapshot {
                download_total: downloaded + 15,
                connections: vec![proxy.clone(), proxy.clone(), dns.clone()],
                ..Default::default()
            };
            let WeightedConnectionSampleOutcome::Complete(delta) = rt
                .sampler
                .sample_connections_weighted(&snapshot, OutboundMode::Rule, None)
            else {
                panic!("unexpected fallback");
            };
            assert_eq!(
                rt.ledger
                    .record_sample(ts, delta, None, 1, Default::default(), local),
                changed
            );
        }
        let now = midnight + 90;
        let closed = ConnectionsSnapshot {
            download_total: 155,
            ..Default::default()
        };
        let WeightedConnectionSampleOutcome::NeedsStatisticsFallback(pending) = rt
            .sampler
            .sample_connections_weighted(&closed, OutboundMode::Rule, None)
        else {
            panic!("missing short-lived lookup");
        };
        let mut stats = StatisticsSnapshot::default();
        stats.proxies.insert(
            "DNS".into(),
            ProxyTrafficTotals {
                upload: 0,
                download: 25,
            },
        );
        let delta = rt
            .sampler
            .resolve_with_statistics_weighted(pending, Some(&stats));
        assert_eq!(delta.unclassified_bytes, 10);
        rt.dirty = rt
            .ledger
            .record_sample(now, delta, None, 1, Default::default(), local);
        assert!(rt.flush_if_dirty(now));

        let json = std::fs::read_to_string(&path).unwrap();
        for sensitive in [
            "private-id",
            "secret-payload",
            "private-path",
            "private.example",
        ] {
            assert!(!json.contains(sensitive));
        }
        let reloaded = TrafficAccountingRuntime::load(path.clone(), now);
        let summary =
            reloaded
                .ledger
                .summarize_with_local_time(now, &AppSettings::default(), |_| local);
        for (range, days, proxy_bytes, other) in [
            (StatsRange::Today, 1, 30, 10),
            (StatsRange::Days30, 2, 130, 25),
        ] {
            let period = build_split_period_from_accounting(range, &summary, &closed);
            assert_eq!(period.total_bytes, proxy_bytes + other);
            assert_eq!(period.unclassified_bytes, other);
            assert_eq!(period.new_connections, 0);
            let ranks = &summary.sampled_rankings[&range];
            for (ranking, name) in [
                (&ranks.apps, "Browser"),
                (&ranks.rules, "DomainSuffix"),
                (&ranks.nodes, "HK-01"),
            ] {
                assert_eq!(ranking.days, days);
                assert_eq!(ranking.sampled_bytes, proxy_bytes);
                assert_eq!(ranking.items.len(), 1);
                assert_eq!(ranking.items[0].bytes, proxy_bytes);
                assert_eq!(ranking.items[0].name, name);
            }
        }
        let later = now + 92 * 86400;
        let expired = TrafficAccountingRuntime::load(path.clone(), later);
        let summary = expired.ledger.summarize(later, &[], None);
        assert!(summary.last_90d.is_zero());
        assert!(summary.unclassified_by_day.is_empty());
        assert!(summary.sampled_rankings.is_empty());
        assert!(!std::fs::read_to_string(path).unwrap().contains("Browser"));
    }

    #[test]
    fn idle_flush_expires_clean_domain_history_at_local_midnight() {
        use meowoo_model::{SECS_PER_DAY, StatsRange};
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("ledger.json");
        let zone = TimeZone::system();
        let day = 20_500;
        let utc = day * SECS_PER_DAY;
        let midnight = utc.saturating_add_signed(-i64::from(offset_at(&zone, utc)));
        let seed = serde_json::json!({
            "domain_history_enabled": true,
            "daily_ranks": {
                (day - 90).to_string(): {"domains": {"expired.example": 10}},
                (day - 89).to_string(): {"domains": {"retained.example": 20}}
            }
        });
        atomic_write_private(&path, seed.to_string().as_bytes()).unwrap();
        let mut rt = TrafficAccountingRuntime::load(path.clone(), midnight - 1);
        assert!(!rt.dirty);
        assert!(!rt.flush_if_dirty(midnight - 1));
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("expired.example")
        );
        assert!(rt.flush_if_dirty(midnight));
        assert!(!rt.flush_if_dirty(midnight + 60));
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("expired.example"));
        assert!(raw.contains("retained.example"));
        let summary = rt
            .next_summary_to_emit(true, true, midnight, &AppSettings::default())
            .unwrap();
        assert_eq!(
            summary.sampled_rankings[&StatsRange::Days90]
                .domains
                .sampled_bytes,
            20
        );
    }

    #[test]
    fn idle_summaries_refresh_at_local_and_provider_midnights() {
        use meowoo_model::SubscriptionMeta;
        let midnight = 1_798_732_800;
        let ledger = TrafficLedger::default();
        let mut settings = AppSettings {
            subscriptions: vec![SubscriptionMeta {
                id: "sub".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let cfg = settings.usage_estimate_mut(Some("sub"));
        cfg.reset_offset = BillingOffset::from(480);
        cfg.reset_day = 15;
        let summary = |time, offset| ledger.summarize_with_local_time(time, &settings, |_| offset);
        assert!(summaries_semantically_equal(
            &summary(midnight - 30, 0),
            &summary(midnight - 1, 0)
        ));
        assert!(!summaries_semantically_equal(
            &summary(midnight - 1, 0),
            &summary(midnight, 0)
        ));
        let utc = midnight + 8 * 3600;
        assert!(!summaries_semantically_equal(
            &summary(utc - 1, 0),
            &summary(utc, 0)
        ));
        assert!(!summaries_semantically_equal(
            &summary(utc, 0),
            &summary(utc, 3600)
        ));
    }

    #[test]
    fn startup_preserves_the_provider_clock_and_rebins_legacy_calibration_once() {
        use meowoo_model::SubscriptionMeta;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("traffic_ledger.json");
        let midnight = 1_798_732_800u64;
        let now = midnight + 60;
        let anchor = midnight - 60;
        let hour = midnight / SECS_PER_HOUR;
        let seed = serde_json::json!({
            "schema_version": 1,
            "subscription_usage": {
                "manual": {
                    "config": {"enabled":true,"reset_day":1,"quota_bytes":500},
                    "calibration": {"baseline_used_bytes":100,"calibrated_at_unix":anchor,
                        "cycle_key":"2026-12-01","source":"manual","delta_since_calibration_bytes":15},
                    "hourly": {
                        ((hour-1).to_string()): {"upload":0,"download":75,"weighted":75},
                        (hour.to_string()): {"upload":0,"download":10,"weighted":10}
                    }
                }
            }
        });
        atomic_write_private(&path, seed.to_string().as_bytes()).unwrap();
        let mut settings = AppSettings {
            subscriptions: vec![
                SubscriptionMeta {
                    id: "manual".into(),
                    ..Default::default()
                },
                SubscriptionMeta {
                    id: "remote".into(),
                    used_bytes: Some(110),
                    userinfo_synced_at_unix: Some(now),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        for id in ["manual", "remote"] {
            settings.usage_estimate_mut(Some(id)).reset_offset = BillingOffset::from(480);
        }
        let mut rt = TrafficAccountingRuntime::load(path.clone(), now);
        rt.seed_subscription_anchors_from_settings(&settings, now);
        let restored = TrafficAccountingRuntime::load(path, now);
        let summary = restored.ledger.summarize(now, &[], None);
        let manual = &summary.subscription_usages["manual"];
        assert_eq!(manual.estimated_used_bytes, 10);
        assert_eq!(manual.effective_quota_bytes, Some(500));
        let view = meowoo_model::resolve_usage_view(
            settings.subscriptions.first(),
            &Default::default(),
            None,
            Some(&summary),
            None,
        );
        assert_eq!(view.reset_offset, BillingOffset::from(480));
        assert_eq!(view.used_bytes, 10);
        assert_eq!(view.cycle_key, "2027-01-01");
        assert_eq!(
            summary.subscription_usages["remote"]
                .calibration
                .cycle_key
                .as_deref(),
            Some("2027-01-01")
        );
        settings.usage_estimate_mut(Some("manual")).reset_offset = BillingOffset::default();
        let returned = restored.ledger.summarize_with_settings(now, &settings);
        assert_eq!(
            returned.subscription_usages["manual"].estimated_used_bytes,
            115
        );
    }

    #[test]
    fn ledger_rollback_migrates_mixed_v2_hours_and_counts_old_writes_once() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("traffic_ledger.json");
        let backup = path.with_extension(SNAPSHOT_EXTENSION);
        let start = 20_500 * 86_400 + 18 * SECS_PER_HOUR;
        let now = start + 46 * 60;
        let hour = (start / SECS_PER_HOUR).to_string();
        let slot = (now / 900).to_string();
        let v2 = serde_json::json!({
            "schema_version": 2,
            "updated_at_unix": now,
            "hourly_buckets": {&hour: {"proxy_up":300, "proxy_down":2000,"direct_down":500}},
            "intervals": {&slot: {"split":{"proxy_down":4096, "direct_down":1024}, "unclassified_bytes":17}},
            "domain_history_enabled": true,
            "daily_ranks": {(now / 86_400).to_string(): {"domains":{"private.example":20}}},
            "subscription_usage":{"office":{
                "hourly":{&hour:{"upload":300,"download":2000,"weighted":2300}},
                "intervals":{&slot:{"upload":0,"download":4096,"weighted":8192}},
                "calibration":{"calibrated_at_unix":start,"source":"manual","baseline_used_bytes":10000,
                    "delta_since_calibration_bytes":10492},
                "anchor_slot_delta":2300
            }}
        });
        atomic_write_private(&path, v2.to_string().as_bytes()).unwrap();
        let rt = TrafficAccountingRuntime::load(path.clone(), now);
        assert!(!rt.dirty);
        let mut wire: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(wire["schema_version"], TRAFFIC_LEDGER_SCHEMA_VERSION);
        assert!(wire.get("intervals").is_none());
        let b = &wire["hourly_buckets"][&hour];
        assert_eq!(b["proxy_up"], 300);
        assert_eq!(b["proxy_down"], 6096);
        assert_eq!(b["direct_down"], 1524);
        let u = &wire["subscription_usage"]["office"]["hourly"][&hour];
        assert_eq!(u["weighted"], 10492);
        assert_eq!(u["upload"], 300);
        assert_eq!(u["download"], 6096);
        assert_eq!(
            serde_json::from_value::<TrafficLedger>(wire.clone()).unwrap(),
            rt.ledger
        );
        rt.save_rollback_snapshot();
        assert_eq!(
            std::fs::metadata(&backup).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(
            !std::fs::read_to_string(&backup)
                .unwrap()
                .contains("private.example")
        );

        // Simulate the v1 writer dropping unknown keys and adding traffic in the same hour.
        wire.as_object_mut().unwrap().retain(|k, _| {
            matches!(
                k.as_str(),
                "schema_version" | "hourly_buckets" | "subscription_usage" | "updated_at_unix"
            )
        });
        wire["schema_version"] = 1.into();
        wire["updated_at_unix"] = (now + 10).into();
        wire["hourly_buckets"][&hour]["proxy_up"] = 310.into();
        let record = &mut wire["subscription_usage"]["office"];
        record
            .as_object_mut()
            .unwrap()
            .retain(|k, _| matches!(k.as_str(), "config" | "calibration" | "hourly"));
        record["hourly"][&hour]["upload"] = 310.into();
        record["hourly"][&hour]["weighted"] = 10542.into();
        record["calibration"]["delta_since_calibration_bytes"] = 10542.into();
        atomic_write_private(&path, wire.to_string().as_bytes()).unwrap();
        for _ in 0..2 {
            let read = TrafficAccountingRuntime::load(path.clone(), now + 20);
            assert!(!backup.exists());
            let s = read.ledger.summarize(now + 20, &[], Some("office"));
            assert_eq!(s.today.proxy_total(), 6406);
            assert_eq!(s.today.direct_total(), 1524);
            assert_eq!(
                s.subscription_usages["office"].cycle_weighted_proxy_bytes,
                10542
            );
            assert_eq!(s.subscription_usages["office"].estimated_used_bytes, 20542);
            assert_eq!(s.unclassified_by_day, [(now / 86_400, 17)]);
            assert!(!s.domain_history_enabled);
            let local =
                read.ledger
                    .summarize_with_local_time(now + 20, &AppSettings::default(), |_| {
                        5 * 3600 + 1800
                    });
            assert_eq!(local.today.proxy_total(), 4096);
            assert_eq!(local.today.direct_total(), 1024);
        }
    }

    #[test]
    fn ledger_rollback_merges_v2_samples_and_keeps_the_calibrated_anchor_hour() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("ledger.json");
        let start = 20_500 * 86_400 + 18 * SECS_PER_HOUR;
        let now = start + 46 * 60;
        let mut ledger = TrafficLedger::default();
        ledger.calibrate_subscription("a", 10000, start + 60);
        for (time, bytes, unknown) in [(start + 120, 10, 0), (now, 100, 17)] {
            let mut sample = meowoo_model::SampledTrafficDelta::default();
            sample.split.proxy_down = bytes;
            sample.proxy_weighted_bytes = 2 * bytes;
            sample.unclassified_bytes = unknown;
            ledger.record_sample(time, sample, Some("a"), 1, Default::default(), 0);
        }
        let mut wire = serde_json::to_value(&ledger).unwrap();
        atomic_write_private(&path, wire.to_string().as_bytes()).unwrap();
        TrafficAccountingRuntime::load(path.clone(), now).save_rollback_snapshot();
        assert_eq!(wire["subscription_usage"]["a"]["anchor_slot_delta"], 220);
        for item in [None, Some("a")] {
            let fields = if let Some(id) = item {
                &mut wire["subscription_usage"][id]
            } else {
                &mut wire
            };
            fields
                .as_object_mut()
                .unwrap()
                .retain(|k, _| !k.starts_with("original_") && k != "quarter_hours");
        }
        let old: TrafficLedger = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(
            old.summarize(now, &[], Some("a")).subscription_usages["a"].estimated_used_bytes,
            10220
        );

        let slot = (now / 900).to_string();
        wire["schema_version"] = 2.into();
        wire["updated_at_unix"] = (now + 60).into();
        wire["intervals"] =
            serde_json::json!({&slot: {"split":{"proxy_up":25}, "unclassified_bytes":3}});
        let plan = &mut wire["subscription_usage"]["a"];
        plan["intervals"] = serde_json::json!({&slot: {"upload":25,"download":0,"weighted":50}});
        plan["calibration"]["delta_since_calibration_bytes"] = 270.into();
        atomic_write_private(&path, wire.to_string().as_bytes()).unwrap();
        for _ in 0..2 {
            let read = TrafficAccountingRuntime::load(path.clone(), now + 60);
            let s =
                read.ledger
                    .summarize_with_local_time(now + 60, &AppSettings::default(), |_| 19_800);
            assert_eq!(s.today.proxy_up, 25);
            assert_eq!(s.today.proxy_down, 100);
            assert_eq!(s.last_90d.proxy_total(), 135);
            assert_eq!(s.unclassified_by_day, [(20_501, 20)]);
            assert_eq!(s.subscription_usages["a"].cycle_weighted_proxy_bytes, 270);
            assert_eq!(s.subscription_usages["a"].estimated_used_bytes, 10270);
        }
    }

    #[test]
    fn ledger_rollback_keeps_the_anchor_when_utc_and_the_plan_cross_months_apart() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("ledger.json");
        let midnight = 1_796_083_200u64;
        let anchor = midnight - 24 * 60;
        let mut settings = AppSettings::default();
        let cfg = settings.usage_estimate_mut(Some("a"));
        cfg.reset_day = 1;
        cfg.reset_offset = BillingOffset::from(330);
        for (later, extra, expected) in [
            (false, 0, 10_020),
            (false, 50, 10_070),
            (true, 0, 10_220),
            (true, 50, 10_270),
        ] {
            let mut ledger = TrafficLedger::default();
            ledger.sync_subscription_clocks(&settings, anchor - 60);
            ledger.calibrate_subscription("a", 10_000, anchor);
            let now = if later { midnight + 300 } else { anchor + 60 };
            for (t, n) in [(anchor + 60, 20), (midnight + 300, 200)] {
                if t <= now {
                    ledger.record_delta(
                        t,
                        TrafficSplitBytes {
                            proxy_down: n,
                            ..Default::default()
                        },
                        Some("a"),
                    );
                }
            }
            let mut wire = serde_json::to_value(&ledger).unwrap();
            atomic_write_private(&path, wire.to_string().as_bytes()).unwrap();
            TrafficAccountingRuntime::load(path.clone(), now).save_rollback_snapshot();
            for obj in [None, Some("a")] {
                let fields = match obj {
                    None => &mut wire,
                    Some(id) => &mut wire["subscription_usage"][id],
                };
                fields.as_object_mut().unwrap().retain(|k, _| {
                    !k.starts_with("original_")
                        && !matches!(k.as_str(), "quarter_hours" | "anchor_slot_delta")
                });
            }
            wire["schema_version"] = 1.into();
            wire["updated_at_unix"] = (now + 60).into();
            let hour = (now / SECS_PER_HOUR).to_string();
            let n = if later { 200 } else { 20 };
            wire["hourly_buckets"][&hour]["proxy_down"] = (n + extra).into();
            let plan = &mut wire["subscription_usage"]["a"];
            plan["config"]
                .as_object_mut()
                .unwrap()
                .remove("reset_offset_minutes");
            plan["hourly"][&hour]["download"] = (n + extra).into();
            plan["hourly"][&hour]["weighted"] = (n + extra).into();
            if !later {
                plan["calibration"]["delta_since_calibration_bytes"] = (20 + extra).into();
            }
            atomic_write_private(&path, wire.to_string().as_bytes()).unwrap();
            let mut read = TrafficAccountingRuntime::load(path.clone(), now + 60);
            read.seed_subscription_anchors_from_settings(&settings, now + 60);
            for r in [read, TrafficAccountingRuntime::load(path.clone(), now + 60)] {
                let summary = r.ledger.summarize_with_settings(now + 60, &settings);
                let usage = &summary.subscription_usages["a"];
                assert_eq!(usage.estimated_used_bytes, expected);
                assert_eq!(usage.cycle_weighted_proxy_bytes, expected - 10_000);
            }
        }
    }

    #[test]
    fn ledger_rollback_honors_old_pruning_and_rejects_an_unrelated_new_ledger() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("ledger.json");
        let now = 20_500 * 86_400 + 18 * SECS_PER_HOUR;
        for (reset, elapsed) in [
            (false, 2 * 86400),
            (false, 86400),
            (true, 2 * 86400),
            (true, 60),
        ] {
            let mut ledger = TrafficLedger::default();
            if !reset {
                ledger.record_delta(
                    now - 89 * 86400,
                    TrafficSplitBytes {
                        direct_down: 22,
                        ..Default::default()
                    },
                    None,
                );
            }
            let mut sample = meowoo_model::SampledTrafficDelta::default();
            if !reset {
                sample.split.proxy_down = 4096;
            }
            sample.unclassified_bytes = 17;
            ledger.record_sample(now, sample, None, 1, Default::default(), 0);
            atomic_write_private(&path, &serde_json::to_vec(&ledger).unwrap()).unwrap();
            TrafficAccountingRuntime::load(path.clone(), now).save_rollback_snapshot();
            let later = now + elapsed;
            let old = if reset {
                serde_json::json!({"updated_at_unix": later, "hourly_buckets":{(later / 3600).to_string():{"direct_up":1}}})
            } else {
                serde_json::json!({"updated_at_unix": now, "hourly_buckets":{(now / 3600).to_string():{"proxy_down":4096}}})
            };
            atomic_write_private(&path, old.to_string().as_bytes()).unwrap();
            let read = TrafficAccountingRuntime::load(path.clone(), later);
            let s = read.ledger.summarize(later, &[], None);
            if reset {
                assert!(s.unclassified_by_day.is_empty());
                assert_eq!(s.today.direct_up, 1);
            } else {
                assert_eq!(s.unclassified_by_day, [(20_500, 17)]);
                assert_eq!(s.last_90d.proxy_down, 4096);
                assert_eq!(s.last_90d.direct_down, 0);
            }
        }
    }

    #[test]
    fn ledger_rollback_never_recovers_deleted_plans_or_stale_or_linked_files() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("ledger.json");
        let backup = path.with_extension(SNAPSHOT_EXTENSION);
        let now = 1_796_390_400;
        let mut rt = TrafficAccountingRuntime::load(path.clone(), now);
        let mut sample = meowoo_model::SampledTrafficDelta::default();
        sample.split.proxy_down = 7;
        sample.proxy_weighted_bytes = 14;
        sample.unclassified_bytes = 87;
        rt.dirty = rt
            .ledger
            .record_sample(now, sample, Some("deleted"), 1, Default::default(), 0);
        assert!(rt.flush_if_dirty(now));
        rt.save_rollback_snapshot();
        let bytes = std::fs::read(&backup).unwrap();
        let original = backup.with_extension("original");
        std::fs::rename(&backup, &original).unwrap();
        std::os::unix::fs::symlink(&original, &backup).unwrap();
        let old_file = |time: u64, n: u64| {
            let wire = serde_json::json!({"schema_version":1, "updated_at_unix":time,
                "hourly_buckets":{(now / 3600).to_string():{"proxy_down":n}}});
            atomic_write_private(&path, wire.to_string().as_bytes()).unwrap();
            TrafficAccountingRuntime::load(path.clone(), now + 90)
                .ledger
                .summarize(now + 90, &[], None)
        };
        assert!(old_file(now + 1, 7).unclassified_by_day.is_empty());
        assert_eq!(std::fs::read(&original).unwrap(), bytes);
        std::fs::remove_file(&backup).unwrap();
        for (time, n) in [(now - 1, 7), (now + 1, 3), (now + 1, 7)] {
            atomic_write_private(&backup, &bytes).unwrap();
            let s = old_file(time, n);
            assert_eq!(s.today.proxy_down, n);
            assert_eq!(!s.unclassified_by_day.is_empty(), time >= now && n >= 7);
            assert!(!s.subscription_usages.contains_key("deleted"));
        }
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
        assert!(!rt.dirty, "startup prune must flush immediately");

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

        assert!(
            rt.next_summary_to_emit(false, false, now_unix, &settings)
                .is_none()
        );

        let first = rt
            .next_summary_to_emit(true, false, now_unix, &settings)
            .expect("initial visible summary");
        rt.mark_emitted(first);
        assert!(
            rt.next_summary_to_emit(true, false, now_unix + 10, &settings)
                .is_none(),
            "timestamp-only tick with identical counters must not re-emit"
        );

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
        *settings.usage_estimate_mut(Some("sub-cal")) = cfg.clone();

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
