//! Backend runtime for background traffic-split sampling, 90-day atomic persistence,
//! and deduplicated UI summary emission.

use std::borrow::Cow;
use std::io::{self, BufReader, Read as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use jiff::{Timestamp, tz::TimeZone};
use meowoo_core_client::CoreClient;
use meowoo_core_manager::paths::atomic_write_private;
use meowoo_model::traffic_ledger::UsageEdit;
use meowoo_model::{
    AppSettings, OutboundMode, SampledTrafficDelta, StatsUsageConfig, SubscriptionUsageConfig,
    TRAFFIC_LEDGER_SCHEMA_VERSION, TrafficAccountingSummary, TrafficLedger, TrafficSampler,
    WeightedConnectionSampleOutcome,
};
use tracing::warn;

const SNAPSHOT_EXTENSION: &str = "quarter-hours-v3.json";

fn offset_at(zone: &TimeZone, unix: u64) -> i32 {
    i64::try_from(unix)
        .ok()
        .and_then(|s| Timestamp::from_second(s).ok())
        .map_or(0, |ts| zone.to_offset(ts).seconds())
}

fn system_offset() -> impl Fn(u64) -> i32 {
    let zone = TimeZone::system();
    move |ts| offset_at(&zone, ts)
}

fn persist(path: &Path, value: &impl serde::Serialize) -> io::Result<()> {
    atomic_write_private(path, &serde_json::to_vec(value)?)
}

/// Maximum per-request timeout for background `/connections` and `/statistics` accounting polls.
pub(crate) const ACCOUNTING_RPC_TIMEOUT: Duration = Duration::from_secs(2);

/// Shorter timeout used during core stop/teardown so shutdown never stalls if the core is already gone.
pub(crate) const ACCOUNTING_TEARDOWN_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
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
struct SamplePlan<'a> {
    subscription: Option<Cow<'a, str>>,
    usage: Cow<'a, StatsUsageConfig>,
    mode: OutboundMode,
    include_domains: bool,
}

impl SamplePlan<'_> {
    fn into_owned(self) -> SamplePlan<'static> {
        SamplePlan {
            subscription: self.subscription.map(|s| Cow::Owned(s.into_owned())),
            usage: Cow::Owned(self.usage.into_owned()),
            mode: self.mode,
            include_domains: self.include_domains,
        }
    }
}

pub(crate) struct TrafficSample {
    plan: SamplePlan<'static>,
    version: u64,
    sampler: TrafficSampler,
    delta: SampledTrafficDelta,
    now_unix: u64,
}

/// Owns the persistent 90-day traffic ledger and live per-core `/connections` sampler.
#[derive(Default)]
pub(crate) struct TrafficAccountingRuntime {
    pub(crate) tray_usage: Option<TrayUsage>,
    pub(crate) pending_usage_alerts: Vec<UsageAlert>,
    ledger_path: PathBuf,
    ledger: TrafficLedger,
    sample_version: u64,
    cursor: AccountingCheckpoint,
    dirty: bool,
    last_emitted: Option<TrafficAccountingSummary>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct PendingUsage<C = StatsUsageConfig> {
    scope: String,
    config: Option<C>,
    at: u64,
}

#[derive(serde::Serialize)]
struct PreparedLedger<'a> {
    #[serde(flatten)]
    ledger: &'a TrafficLedger,
    pending_usage: PendingUsage<&'a StatsUsageConfig>,
}

#[derive(serde::Deserialize)]
struct Recovery {
    pending_usage: PendingUsage,
}

fn ledger_config(config: Option<&StatsUsageConfig>) -> SubscriptionUsageConfig {
    config
        .map(Cow::Borrowed)
        .unwrap_or_default()
        .to_ledger_config()
}

fn load_ledger(path: &Path) -> io::Result<(TrafficLedger, Option<PendingUsage>)> {
    let raw = std::fs::read_to_string(path)?;
    let ledger = serde_json::from_str(&raw)?;
    let pending = raw
        .contains("\"pending_usage\"")
        .then(|| serde_json::from_str::<Recovery>(&raw).ok())
        .flatten()
        .map(|r| r.pending_usage);
    Ok((ledger, pending))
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
        let (mut ledger, pending) = load_ledger(&ledger_path).unwrap_or_else(|err| {
            if err.kind() != io::ErrorKind::NotFound {
                warn!(error = %err, "failed to load traffic_ledger.json; starting with empty ledger");
            }
            Default::default()
        });
        let recovered = pending.is_some();
        if let Some(PendingUsage { scope, config, at }) = pending
            && settings.usage_estimate(&scope) == config.as_ref()
            && (scope == meowoo_model::BOOTSTRAP_RULE_SCOPE
                || settings.subscription(&scope).is_some())
        {
            ledger.configure_subscription(&scope, ledger_config(config.as_ref()), at);
        }

        let backup = ledger_path.with_extension(SNAPSHOT_EXTENSION);
        let precise = ledger.has_quarter_hours();
        let mut dirty = ledger.schema_version < TRAFFIC_LEDGER_SCHEMA_VERSION && precise;
        let snapshot_file = meowoo::private_file::open_read_only(&backup).ok();
        if ledger.updated_at_unix != 0
            && (dirty || !precise)
            && let Some(file) = &snapshot_file
            && let Ok(snapshot) =
                serde_json::from_reader(BufReader::new(file.take(16 * 1024 * 1024)))
        {
            dirty |=
                ledger.restore_quarter_hours_with_local_time(snapshot, now_unix, system_offset());
        }
        if dirty {
            ledger.schema_version = TRAFFIC_LEDGER_SCHEMA_VERSION;
        }
        let mut rt = Self {
            ledger_path,
            ledger,
            dirty: dirty || recovered,
            ..Default::default()
        };
        rt.flush_if_dirty(now_unix);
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
            if let Err(err) = persist(&path, &snapshot) {
                warn!(error = %err, "failed to preserve quarter-hour precision for rollback");
            }
        }
    }

    pub(crate) fn reset_core_cursor(&mut self) {
        self.invalidate_samples();
        self.cursor = AccountingCheckpoint {
            domain_baseline_ready: true,
            ..Default::default()
        };
    }

    pub(crate) fn checkpoint_for_update(
        &mut self,
        now_unix: u64,
    ) -> io::Result<AccountingCheckpoint> {
        self.flush_if_dirty(now_unix);
        if self.dirty {
            return Err(io::Error::other("无法写入流量统计"));
        }
        Ok(self.cursor.clone())
    }

    pub(crate) async fn resume_live_core(
        &mut self,
        client: &CoreClient,
        mode: OutboundMode,
        settings: &AppSettings,
        now_unix: u64,
        checkpoint: Option<AccountingCheckpoint>,
    ) {
        match checkpoint {
            Some(saved) => self.cursor = saved,
            None => self.cursor.needs_baseline = true,
        }
        self.sample_interval(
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
        self.cursor.unassigned_interval = self
            .sample_interval(client, mode, previous, now_unix, ACCOUNTING_RPC_TIMEOUT)
            .await
            .is_none();
    }

    /// Samples `/connections` (and falls back to `/statistics` only when short-lived connections
    /// closed between polls in `Rule` mode) and accumulates both raw split bytes and
    /// multiplier-weighted proxy bytes into the current UTC interval.
    ///
    /// Returns None for a failed or superseded sample. A zero delta is still a successful reading.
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

    fn sample_plan<'a>(&self, mode: OutboundMode, settings: &'a AppSettings) -> SamplePlan<'a> {
        let scope = (!self.cursor.unassigned_interval).then(|| settings.active_rule_scope_key());
        SamplePlan {
            subscription: scope.map(Cow::Borrowed),
            usage: self.ledger.effective_usage(scope, settings),
            mode,
            include_domains: self.ledger.domain_history_enabled()
                && self.cursor.domain_baseline_ready,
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
        let mut sampler = self.cursor.sampler.clone();
        let plan = self.sample_plan(mode, settings).into_owned();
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
        self.cursor.sampler = sample.sampler;
        self.cursor.domain_baseline_ready = true;
        self.cursor.unassigned_interval = false;
        if std::mem::take(&mut self.cursor.needs_baseline) {
            return Some(false);
        }
        let changed = self.ledger.record_sample_with_local_time(
            sample.now_unix,
            sample.delta,
            sample.plan.subscription.as_deref(),
            sample.plan.usage.reset_day,
            sample.plan.usage.reset_offset,
            system_offset(),
        );
        self.dirty |= changed;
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
            self.sample_interval(c, mode, settings, now_unix, ACCOUNTING_TEARDOWN_TIMEOUT)
                .await;
        }
        self.flush_if_dirty(now_unix);
        self.reset_core_cursor();
    }

    /// Check expiry even when there has been no traffic since the last flush.
    pub(crate) fn flush_if_dirty(&mut self, now_unix: u64) -> bool {
        self.prune(now_unix);
        if !self.dirty {
            return false;
        }
        self.dirty = persist(&self.ledger_path, &self.ledger)
            .inspect_err(|err| warn!(error = %err, "failed to persist traffic_ledger.json"))
            .is_err();
        !self.dirty
    }

    fn prune(&mut self, now: u64) {
        if self.ledger.prune_with_local_time(now, system_offset()) > 0 {
            self.last_emitted = None;
            self.dirty = true;
        }
    }

    fn save_changes(&mut self, now: u64) -> bool {
        self.dirty = true;
        self.flush_if_dirty(now)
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
            self.cursor.domain_baseline_ready = false;
            if let Some(client) = client {
                self.sample_interval(client, mode, settings, now, ACCOUNTING_RPC_TIMEOUT)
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
        let saved = self.save_changes(now);
        if !saved {
            self.ledger.set_domain_history(false);
        }
        saved
    }

    pub(crate) fn commit_usage_preferences(
        &mut self,
        scope: &str,
        current: &AppSettings,
        next: &AppSettings,
        now: u64,
        save: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        let config = next.usage_estimate(scope);
        let target = ledger_config(next.usage_estimate(AppSettings::rule_scope_key(Some(scope))));
        if config == current.usage_estimate(scope) {
            return self.persist_record(scope, now, UsageEdit::Configure(target));
        }

        // The settings rename commits the prepared change. Recovery replays it only on a match.
        let prepared = PreparedLedger {
            ledger: &self.ledger,
            pending_usage: PendingUsage {
                scope: scope.to_owned(),
                config,
                at: now,
            },
        };
        persist(&self.ledger_path, &prepared)?;
        let result = save();
        if result.is_ok() {
            self.ledger.configure_subscription(scope, target, now);
        }
        self.save_changes(now);
        result
    }

    pub(crate) fn calibrate_subscription(
        &mut self,
        subscription_id: &str,
        used_bytes: u64,
        now_unix: u64,
    ) -> bool {
        self.prune(now_unix);
        self.dirty = true;
        self.persist_record(subscription_id, now_unix, UsageEdit::Calibrate(used_bytes))
            .inspect_err(|err| warn!(error = %err, "failed to persist manual calibration"))
            .is_ok()
    }

    fn persist_record(&mut self, id: &str, now: u64, edit: UsageEdit) -> io::Result<()> {
        self.ledger
            .try_save_usage(id, now, edit, |ledger| persist(&self.ledger_path, ledger))?;
        self.dirty = false;
        Ok(())
    }

    pub(crate) fn anchor_synced_usage(&mut self, id: &str, settings: &AppSettings) {
        if let Some(sub) = settings.subscription(id)
            && let Some((used, at)) = sub.synced_usage()
        {
            let day = self.ledger.effective_reset_day(id, settings);
            self.ledger.anchor_provider_subscription(id, used, day, at);
            self.save_changes(at);
        }
    }

    pub(crate) fn apply_local_usage(&mut self, id: &str, settings: &AppSettings, now: u64) {
        let Some(sub) = settings.subscription(id) else {
            return;
        };
        let usage = self.ledger.effective_usage(Some(id), settings);
        let (day, zone) = (usage.reset_day, usage.reset_offset);
        let current = |at| zone.same_cycle(now, at, day);
        let anchored = self.ledger.subscription_usage.get(id).is_some_and(|r| {
            let at = r.calibration.calibrated_at_unix;
            at != 0 && current(at)
        });
        let mut config = usage.to_ledger_config();
        config.enabled |= anchored;
        self.ledger.configure_subscription(id, config, now);
        if !anchored
            && let Some((used, at)) = sub.synced_usage()
            && current(at)
        {
            self.prune(now);
            self.ledger.anchor_provider_subscription(id, used, day, at);
            self.save_changes(at);
        } else {
            self.save_changes(now);
        }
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
            self.save_changes(now_unix);
        }
    }

    pub(crate) fn remove_subscription(&mut self, subscription_id: &str, now_unix: u64) {
        self.pending_usage_alerts
            .retain(|a| a.scope != subscription_id);
        if self.ledger.remove_subscription(subscription_id) {
            self.save_changes(now_unix);
        }
    }

    pub(crate) fn reset_subscription_calibration(&mut self, subscription_id: &str, now_unix: u64) {
        if self
            .ledger
            .reset_subscription_calibration(subscription_id, now_unix)
        {
            self.save_changes(now_unix);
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
        let next = self
            .ledger
            .summarize_with_local_time(now_unix, settings, system_offset());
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
        mut next: TrafficAccountingSummary,
        force: bool,
    ) -> Option<TrafficAccountingSummary> {
        if !force
            && let Some(prev) = &self.last_emitted
            && prev.local_day_epoch() == next.local_day_epoch()
            && prev.subscription_usages.values().all(|sub| {
                let zone = sub.config.reset_offset;
                zone.day_epoch(prev.as_of_unix) == zone.day_epoch(next.as_of_unix)
            })
        {
            let now = std::mem::replace(&mut next.as_of_unix, prev.as_of_unix);
            if prev == &next {
                return None;
            }
            next.as_of_unix = now;
        }
        Some(next)
    }

    pub(crate) fn mark_emitted(&mut self, summary: TrafficAccountingSummary) {
        self.last_emitted = Some(summary);
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use meowoo_model::{BillingOffset, SECS_PER_HOUR, TRAFFIC_RETENTION_HOURS, TrafficSplitBytes};

    use super::*;

    #[test]
    fn old_checkpoint_map_restores_sorted_cursors_and_roundtrips_without_recounting() {
        use meowoo_model::{ConnectionEntry, ConnectionsSnapshot};
        let data = r#"{
            "sampler":{
                "prev_totals":[12,20],
                "prev_conns":{
                    "z":{"upload":10,"download":9,"category":"proxy"},
                    "a":{"upload":2,"download":11,"category":"direct"}
                },
                "core_attributed_direct":[2,11],"core_attributed_reject":[0,0],
                "core_attributed_dns":[0,0],"skew_debt":[0,0]
            },
            "unassigned_interval":false, "needs_baseline":false
        }"#;
        let old: AccountingCheckpoint = serde_json::from_str(data).unwrap();
        let saved = serde_json::to_value(old).unwrap();
        let original: serde_json::Value = serde_json::from_str(data).unwrap();
        assert_eq!(
            saved["sampler"]["prev_conns"],
            original["sampler"]["prev_conns"]
        );
        let mut restored: AccountingCheckpoint = serde_json::from_value(saved).unwrap();
        let snap = ConnectionsSnapshot {
            upload_total: 13,
            download_total: 23,
            connections: vec![
                ConnectionEntry {
                    id: "z".into(),
                    chains: vec!["JP".into()],
                    upload: 11,
                    download: 9,
                    ..Default::default()
                },
                ConnectionEntry {
                    id: "a".into(),
                    chains: vec!["DIRECT".into()],
                    upload: 2,
                    download: 14,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let WeightedConnectionSampleOutcome::Complete(delta) = restored
            .sampler
            .sample_connections_weighted(&snap, OutboundMode::Rule, None)
        else {
            panic!("unexpected fallback")
        };
        assert_eq!(
            delta.split,
            TrafficSplitBytes {
                proxy_up: 1,
                direct_down: 3,
                ..Default::default()
            }
        );
    }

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
                    config: new.usage_estimate("sub"),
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
    fn prepared_usage_matches_the_entire_settings_snapshot_before_replay() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("ledger.json");
        let now = 1_796_390_400;
        let current = provider_settings(now, 10);
        let mut next = current.clone();
        let config = next.usage_estimate_mut(Some("sub"));
        config.quota_bytes = Some(999);
        config.reset_day = 29;
        config.reset_offset = 345.into();
        config
            .node_multiplier_overrides
            .insert("exit".into(), meowoo_model::NodeMultiplier::ZERO);
        let mut changed = next.clone();
        changed
            .usage_estimate_mut(Some("sub"))
            .node_multiplier_overrides
            .clear();
        let mut rt = TrafficAccountingRuntime::load(path.clone(), now);
        let staged = tmp.path().join("prepared.json");
        rt.commit_usage_preferences("sub", &current, &next, now, || {
            std::fs::copy(&path, &staged).map(|_| ())
        })
        .unwrap();
        for (settings, committed) in [(&changed, false), (&next, true)] {
            std::fs::copy(&staged, &path).unwrap();
            let recovered =
                TrafficAccountingRuntime::load_for_settings(path.clone(), now, settings);
            if committed {
                assert_eq!(recovered.ledger, rt.ledger);
                assert_eq!(
                    recovered.ledger.subscription_usage["sub"]
                        .config
                        .reset_offset,
                    345.into()
                );
            } else {
                assert!(recovered.ledger.subscription_usage.is_empty());
            }
            assert!(load_ledger(&path).unwrap().1.is_none());
        }
    }

    #[test]
    fn failed_sync_after_manual_reset_counts_only_new_cycle_traffic() {
        const GIB: u64 = 1 << 30;
        let reset = 1_798_732_800;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("ledger.json");
        let mut settings = provider_settings(reset - 120, 31 * GIB + 789 * (1 << 20));
        let sub = &mut settings.subscriptions[0];
        sub.userinfo_synced_at_unix = None;
        sub.usage_sync_error = Some("offline".into());
        let cfg = settings.usage_estimate_mut(Some("sub"));
        cfg.quota_bytes = Some(150 * GIB);
        cfg.reset_offset = 480.into();
        let cfg = settings.usage_estimate_for(Some("sub"));
        let check = |rt: &TrafficAccountingRuntime, now, expected, baseline| {
            let summary = rt.ledger.summarize_with_settings(now, &settings);
            let view = meowoo_model::resolve_usage_view(
                settings.subscriptions.first(),
                &cfg,
                None,
                Some(&summary),
                None,
            );
            assert_eq!(
                view.cycle_key,
                if now < reset {
                    "2026-12-01"
                } else {
                    "2027-01-01"
                }
            );
            assert_eq!(view.used_bytes, expected);
            assert_eq!(view.anchor_baseline_bytes, baseline);
            assert_eq!(
                summary.subscription_usages["sub"].estimated_used_bytes,
                expected
            );
            assert_eq!(view.remaining_bytes, Some(150 * GIB - expected));
        };
        let mut rt = TrafficAccountingRuntime::load(path.clone(), reset - 60);
        assert!(rt.calibrate_subscription("sub", 31 * GIB, reset - 60));
        rt.apply_local_usage("sub", &settings, reset - 1);
        check(&rt, reset - 1, 31 * GIB, Some(31 * GIB));
        check(&rt, reset, 0, None);
        rt.ledger.record_delta_weighted(
            reset + 1,
            TrafficSplitBytes {
                proxy_down: 2 * GIB,
                ..Default::default()
            },
            GIB,
            Some("sub"),
            1,
        );
        rt.apply_local_usage("sub", &settings, reset + 2);
        check(&rt, reset + 2, GIB, None);
        let mut restored = TrafficAccountingRuntime::load_for_settings(path, reset + 3, &settings);
        restored.seed_subscription_anchors_from_settings(&settings, reset + 3);
        check(&restored, reset + 3, GIB, None);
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
        let mut newer = provider_settings(now + 6, 900);
        rt.seed_subscription_anchors_from_settings(&newer, now + 7);
        rt.ledger.record_delta(
            now + 8,
            TrafficSplitBytes {
                proxy_down: 10,
                ..Default::default()
            },
            Some("sub"),
        );
        newer.subscriptions[0].usage_sync_error = Some("offline".into());
        rt.apply_local_usage("sub", &newer, now + 9);
        let summary = rt.ledger.summarize_with_settings(now + 9, &newer);
        assert_eq!(summary.subscription_usages["sub"].estimated_used_bytes, 910);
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
    fn failed_scope_writes_revert_the_stamp_and_only_retry_the_original_ledger() {
        let tmp = tempfile::tempdir().unwrap();
        let now = 1_796_390_400;
        let blocked = tmp.path().join("blocked");
        std::fs::create_dir(&blocked).unwrap();
        let mut rt = TrafficAccountingRuntime::load(blocked, now);
        rt.ledger.calibrate_subscription("sub", 80, now);
        for id in ["sub", "other"] {
            rt.dirty = rt.ledger.record_delta(
                now + 1,
                TrafficSplitBytes {
                    proxy_up: 7,
                    ..Default::default()
                },
                Some(id),
            );
        }
        rt.ledger.schema_version = 2;
        let before = rt.ledger.clone();
        let settings = provider_settings(now, 12);
        for id in ["sub", "absent"] {
            assert!(!rt.calibrate_subscription(id, 900, now + 2));
            assert_eq!(rt.ledger, before);
            assert!(
                rt.commit_usage_preferences(id, &settings, &settings, now + 3, || panic!(
                    "unchanged settings should not be written"
                ))
                .is_err()
            );
            assert_eq!(rt.ledger, before);
            assert!(rt.checkpoint_for_update(now + 4).is_err());
        }
        rt.ledger_path = tmp.path().join("ledger.json");
        assert!(rt.flush_if_dirty(now + 5));
        let restored = TrafficAccountingRuntime::load(rt.ledger_path, now + 6);
        let summary = restored.ledger.summarize(now + 6, &[], None);
        assert_eq!(summary.subscription_usages["sub"].estimated_used_bytes, 87);
        assert_eq!(summary.subscription_usages["other"].estimated_used_bytes, 7);
        assert!(!summary.subscription_usages.contains_key("absent"));
    }

    #[test]
    fn pending_removal_cannot_recreate_a_deleted_plan_or_drop_bootstrap_usage() {
        let tmp = tempfile::tempdir().unwrap();
        let now = 1_796_390_400;
        let path = tmp.path().join("ledger.json");
        for scope in ["deleted", meowoo_model::BOOTSTRAP_RULE_SCOPE] {
            let prepared = PreparedLedger {
                ledger: &TrafficLedger::default(),
                pending_usage: PendingUsage {
                    scope: scope.into(),
                    config: None,
                    at: now,
                },
            };
            persist(&path, &prepared).unwrap();
            let rt = TrafficAccountingRuntime::load(path.clone(), now);
            assert_eq!(
                rt.ledger.subscription_usage.contains_key(scope),
                scope == meowoo_model::BOOTSTRAP_RULE_SCOPE
            );
            assert!(
                !std::fs::read_to_string(&path)
                    .unwrap()
                    .contains("pending_usage")
            );
        }
    }

    #[test]
    fn missing_usage_plans_share_defaults_until_a_saved_clock_requires_a_copy() {
        let mut rt = TrafficAccountingRuntime::default();
        let settings = AppSettings {
            active_subscription_id: Some("local".into()),
            ..Default::default()
        };
        let plan = rt.sample_plan(OutboundMode::Rule, &settings);
        assert!(matches!(plan.usage, Cow::Borrowed(_)));
        let mut owned = plan.into_owned();
        owned.usage.to_mut().alert_thresholds_pct.clear();
        assert_eq!(
            rt.sample_plan(OutboundMode::Rule, &settings).usage.as_ref(),
            &StatsUsageConfig::default()
        );
        rt.ledger.configure_subscription(
            "local",
            SubscriptionUsageConfig {
                reset_day: Some(15),
                reset_offset: 345.into(),
                ..Default::default()
            },
            1,
        );
        let saved = rt.sample_plan(OutboundMode::Rule, &settings);
        assert!(matches!(saved.usage, Cow::Owned(_)));
        assert_eq!(saved.usage.reset_day, 15);
        assert_eq!(saved.usage.reset_offset, 345.into());
        assert!(settings.usage_estimate("local").is_none());
    }

    #[test]
    fn sampling_borrows_the_current_plan_and_rejects_a_changed_multiplier() {
        let mut rt = TrafficAccountingRuntime::default();
        let mut settings = AppSettings {
            active_subscription_id: Some("sub".into()),
            ..Default::default()
        };
        let mode = OutboundMode::Rule;
        let id = Some("sub");
        let config = settings.usage_estimate_mut(id);
        config.reset_day = 31;
        config
            .node_multiplier_overrides
            .insert("exit".into(), meowoo_model::NodeMultiplier::ONE);
        let plan = rt.sample_plan(mode, &settings);
        assert!(matches!(plan.usage, Cow::Borrowed(_)));
        assert!(matches!(plan.subscription, Some(Cow::Borrowed("sub"))));
        let pending = TrafficSample {
            plan: plan.into_owned(),
            version: rt.sample_version(),
            sampler: TrafficSampler::default(),
            delta: SampledTrafficDelta::default(),
            now_unix: 1_796_390_400,
        };
        settings
            .usage_estimate_mut(id)
            .node_multiplier_overrides
            .clear();
        assert_eq!(rt.commit_sample(pending, mode, &settings), None);
        assert!(!rt.cursor.domain_baseline_ready);
        settings.usage_estimate_mut(id).reset_day = 0;
        assert_eq!(rt.sample_plan(mode, &settings).usage.reset_day, 1);
        assert_eq!(settings.usage_estimate("sub").unwrap().reset_day, 0);
    }

    #[test]
    fn sample_plan_matches_saved_billing_clocks_without_assigning_missing_intervals() {
        let mut rt = TrafficAccountingRuntime::default();
        let mode = OutboundMode::Rule;
        let now = 1_709_251_200;
        let mut settings = provider_settings(now, 20);
        settings.active_subscription_id = Some("sub".into());
        for (id, day, minutes) in [
            ("sub", 29, 345),
            (meowoo_model::BOOTSTRAP_RULE_SCOPE, 26, -210),
        ] {
            rt.ledger.configure_subscription(
                id,
                SubscriptionUsageConfig {
                    reset_day: Some(day),
                    reset_offset: minutes.into(),
                    ..Default::default()
                },
                now,
            );
        }
        for configured in [None, Some(0), Some(1), Some(31), Some(255)] {
            if let Some(day) = configured {
                let cfg = settings.usage_estimate_mut(Some("sub"));
                cfg.reset_day = day;
                cfg.reset_offset = 480.into();
            }
            let plan = rt.sample_plan(mode, &settings);
            let summary = rt.ledger.summarize_plans_with_settings(now, &settings);
            let saved = &summary.subscription_usages["sub"].config;
            assert_eq!(saved.reset_day, Some(plan.usage.reset_day));
            assert_eq!(saved.reset_offset, plan.usage.reset_offset);
            assert_eq!(plan.usage.reset_day, configured.unwrap_or(29).clamp(1, 31));
            assert_eq!(
                plan.usage.reset_offset,
                if configured.is_some() {
                    480.into()
                } else {
                    345.into()
                }
            );
        }
        settings.active_subscription_id = None;
        let bootstrap = rt.sample_plan(mode, &settings);
        assert_eq!(bootstrap.usage.reset_day, 26);
        assert_eq!(bootstrap.usage.reset_offset, (-210).into());
        rt.cursor.unassigned_interval = true;
        let gap = rt.sample_plan(mode, &settings);
        assert_eq!(gap.subscription, None);
        assert_eq!(gap.usage.as_ref(), &StatsUsageConfig::default());
    }

    #[test]
    fn rejected_samples_do_not_clear_cursor_guards_or_publish_stale_traffic() {
        let now = 1_796_390_400;
        let mut rt = TrafficAccountingRuntime::default();
        let mut settings = provider_settings(now, 1);
        settings.active_subscription_id = Some("sub".into());
        let mode = OutboundMode::Rule;
        rt.cursor.needs_baseline = true;
        rt.cursor.unassigned_interval = true;
        rt.ledger.set_domain_history(true);
        let sample = |rt: &TrafficAccountingRuntime| {
            let mut delta = SampledTrafficDelta::default();
            delta.split.proxy_up = 9;
            delta.proxy_weighted_bytes = 9;
            TrafficSample {
                plan: rt.sample_plan(mode, &settings).into_owned(),
                version: rt.sample_version(),
                sampler: rt.cursor.sampler.clone(),
                delta,
                now_unix: now,
            }
        };
        let stale = sample(&rt);
        rt.invalidate_samples();
        assert_eq!(rt.commit_sample(stale, mode, &settings), None);
        assert_eq!(
            rt.commit_sample(sample(&rt), OutboundMode::Direct, &settings),
            None
        );
        let saved = rt.checkpoint_for_update(now).unwrap();
        assert!(saved.needs_baseline && saved.unassigned_interval && !saved.domain_baseline_ready);
        assert_eq!(rt.commit_sample(sample(&rt), mode, &settings), Some(false));
        let next = sample(&rt);
        assert!(next.plan.include_domains);
        assert_eq!(next.plan.subscription.as_deref(), Some("sub"));
        assert_eq!(rt.commit_sample(next, mode, &settings), Some(true));
        assert_eq!(rt.ledger.summarize(now, &[], None).today.proxy_up, 9);
        assert!(saved.needs_baseline && saved.unassigned_interval && !saved.domain_baseline_ready);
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
            let WeightedConnectionSampleOutcome::Complete(sample) =
                rt.cursor.sampler.sample_with_history(
                    &snap,
                    OutboundMode::Rule,
                    None,
                    rt.ledger.domain_history_enabled(),
                )
            else {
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
                .cursor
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
            .cursor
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
            .cursor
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
        let mut rt = TrafficAccountingRuntime::default();
        rt.mark_emitted(summary(midnight - 30, 0));
        assert!(
            rt.changed_summary(summary(midnight - 1, 0), false)
                .is_none()
        );
        rt.mark_emitted(summary(midnight - 1, 0));
        assert!(rt.changed_summary(summary(midnight, 0), false).is_some());
        let utc = midnight + 8 * 3600;
        rt.mark_emitted(summary(utc - 1, 0));
        assert!(rt.changed_summary(summary(utc, 0), false).is_some());
        rt.mark_emitted(summary(utc, 0));
        assert!(rt.changed_summary(summary(utc, 3600), false).is_some());
        let mut changed = summary(utc + 1, 0);
        changed.today.proxy_down = 1;
        assert_eq!(rt.changed_summary(changed.clone(), false), Some(changed));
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
    fn mixed_v2_series_roundtrip_preserves_every_quarter_and_saturates_legacy_totals() {
        use serde_json::json;
        for anchor_slot in 0..4 {
            let at = 3600 + anchor_slot * 900 + 77;
            let mut v2 = json!({
                "schema_version": 2, "updated_at_unix": 7201,
                "hourly_buckets": {"1": {"direct_up": 13, "proxy_down": u64::MAX - 5}},
                "intervals": {},
                "subscription_usage": {"a": {
                    "hourly": {"1": {"upload": 0, "download": 9, "weighted": u64::MAX - 3}},
                    "intervals": {}, "anchor_slot_delta": 3,
                    "calibration": {"calibrated_at_unix": at, "source": "manual"}
                }}
            });
            let mut later = 0;
            for (slot, bytes) in [1, 2, 4, 8, 16].into_iter().enumerate() {
                let key = (slot + 4).to_string();
                v2["intervals"][&key] = json!({
                    "split":{"proxy_down":bytes,"direct_up":bytes}, "unclassified_bytes":bytes
                });
                v2["subscription_usage"]["a"]["intervals"][&key] =
                    json!({"upload":0,"download":bytes,"weighted":bytes});
                if slot > anchor_slot && slot < 4 {
                    later += bytes;
                }
            }
            let ledger: TrafficLedger = serde_json::from_str(&v2.to_string()).unwrap();
            let saved = serde_json::to_value(&ledger).unwrap();
            assert!(saved.get("intervals").is_none());
            let hours = &saved["hourly_buckets"];
            assert_eq!(hours["1"]["direct_up"], 28);
            assert_eq!(hours["1"]["proxy_down"], u64::MAX);
            assert_eq!(hours["2"]["direct_up"], 16);
            assert_eq!(saved["original_hours"]["1"]["direct_up"], 13);
            assert_eq!(saved["quarter_hours"]["7"]["unclassified_bytes"], 8);
            let plan = &saved["subscription_usage"]["a"];
            assert!(plan.get("intervals").is_none());
            assert_eq!(plan["hourly"]["1"]["download"], 24);
            assert_eq!(plan["hourly"]["1"]["weighted"], u64::MAX);
            assert_eq!(plan["hourly"]["2"]["weighted"], 16);
            assert_eq!(plan["anchor_slot_delta"], 3 + later);
            assert_eq!(plan.get("original_anchor_slot_delta").is_some(), later != 0);
            let restored: TrafficLedger = serde_json::from_str(&saved.to_string()).unwrap();
            assert_eq!(restored, ledger);
            let summary = restored.summarize(7201, &[], Some("a"));
            assert_eq!(summary.hourly_bucket_count, 2);
            assert_eq!(summary.today.direct_up, 44);
            assert_eq!(summary.unclassified_by_day, [(0, 31)]);
            assert_eq!(
                summary.subscription_usages["a"].estimated_used_bytes,
                3 + later + 16
            );
        }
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
