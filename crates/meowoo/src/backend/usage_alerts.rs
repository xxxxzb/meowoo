use std::collections::BTreeMap;

use meowoo_model::{StatsUsageConfig, TrafficAccountingSummary, resolve_usage_view};

use super::*;
use crate::traffic_accounting::UsageAlert;

const PENDING_ALERT_TTL_SECS: u64 = 30;

pub(super) fn apply_preferences(
    settings: &mut AppSettings,
    mut incoming: BTreeMap<String, StatsUsageConfig>,
) {
    // A window may still hold the snapshot from before the last background crossing.
    for config in incoming.values_mut() {
        config.fired_alerts_by_cycle.clear();
    }
    for (id, config) in std::mem::take(&mut settings.usage_estimates) {
        if !config.fired_alerts_by_cycle.is_empty() {
            incoming.entry(id).or_default().fired_alerts_by_cycle = config.fired_alerts_by_cycle;
        }
    }
    settings.usage_estimates = incoming;
}

// The final sample on the outgoing plan can fire after a switch was prepared.
pub(super) fn carry_over_alerts(current: &AppSettings, next: &mut AppSettings) -> bool {
    let mut changed = false;
    for scope in next
        .subscriptions
        .iter()
        .map(|s| s.id.as_str())
        .chain([AppSettings::rule_scope_key(None)])
    {
        if let Some(cfg) = current.usage_estimates.get(scope)
            && !cfg.fired_alerts_by_cycle.is_empty()
            && next.usage_estimates.get(scope) != Some(cfg)
        {
            next.usage_estimates.insert(scope.to_owned(), cfg.clone());
            changed = true;
        }
    }
    changed
}

pub(super) enum UsageRefresh {
    Sample,
    Snapshot,
    Reopen,
}

pub(super) fn refresh(
    dirs: &AppDirs,
    settings: &mut AppSettings,
    accounting: &mut TrafficAccountingRuntime,
    visible: bool,
    reason: UsageRefresh,
    emit: &Emitter,
    mut notify_system: impl FnMut(u8),
) {
    let now = unix_now();
    retry_pending(accounting, settings, now, visible, emit);
    let force = !matches!(reason, UsageRefresh::Sample);
    let next = if visible {
        accounting.next_summary_to_emit(true, force, now, settings)
    } else {
        accounting.background_budget(force, now, settings)
    };
    let Some(summary) = next else {
        return;
    };
    let result = record(dirs, settings, &summary);
    let delivered = if visible {
        emit.try_send(BackendEvent::TrafficAccounting(Box::new(summary.clone())))
    } else {
        if let Some(tray) = &accounting.tray_usage {
            tray(&summary);
        }
        true
    };
    if delivered && result.is_ok() {
        accounting.mark_emitted(summary);
    }
    let alerts = match result {
        Ok(alerts) => alerts,
        Err(error) => {
            warn!(%error, "failed to persist usage alerts");
            return;
        }
    };
    if visible && (!alerts.is_empty() || matches!(reason, UsageRefresh::Reopen)) {
        emit.send(BackendEvent::Settings(Box::new(settings.clone())));
    }
    for alert in alerts {
        if visible {
            if !emit.try_send(BackendEvent::Toast(alert.toast.clone())) {
                accounting.pending_usage_alerts.push(alert);
            }
        } else if alert.notify_system {
            notify_system(alert.threshold);
        }
    }
}

fn retry_pending(
    accounting: &mut TrafficAccountingRuntime,
    settings: &AppSettings,
    now: u64,
    visible: bool,
    emit: &Emitter,
) {
    accounting.pending_usage_alerts.retain(|alert| {
        let Some(cfg) = settings.usage_estimates.get(&alert.scope) else {
            return false;
        };
        let exists = if alert.scope == AppSettings::rule_scope_key(None) {
            settings.active_subscription_id.is_none()
        } else {
            settings
                .subscriptions
                .iter()
                .any(|sub| sub.id == alert.scope)
        };
        exists
            && cfg.alerts_enabled
            && cfg.alert_thresholds_pct.contains(&alert.threshold)
            && now.saturating_sub(alert.recorded_at) < PENDING_ALERT_TTL_SECS
            && cfg.reset_offset.cycle_key(now, cfg.reset_day) == alert.cycle
            && (!visible || !emit.try_send(BackendEvent::Toast(alert.toast.clone())))
    });
}

fn record(
    dirs: &AppDirs,
    settings: &mut AppSettings,
    summary: &TrafficAccountingSummary,
) -> std::io::Result<Vec<UsageAlert>> {
    let mut pending = Vec::new();
    let mut next = None;
    let plans = settings
        .subscriptions
        .iter()
        .map(Some)
        .chain(settings.active_subscription_id.is_none().then_some(None));
    for sub in plans {
        let id = sub.map(|s| s.id.as_str());
        let mut cfg = settings.usage_estimate_for(id);
        if !cfg.alerts_enabled
            || (cfg.quota_bytes.is_none()
                && sub.and_then(|meta| meta.total_bytes).is_none()
                && summary
                    .subscription_usages
                    .get(AppSettings::rule_scope_key(id))
                    .and_then(|usage| usage.config.quota_bytes)
                    .is_none())
        {
            continue;
        }
        let usage = resolve_usage_view(sub, &cfg, None, Some(summary), None);
        cfg.reset_day = usage.reset_day;
        cfg.reset_offset = usage.reset_offset;
        let Some((threshold, toast)) = usage.take_usage_alert_at(&mut cfg, summary.as_of_unix)
        else {
            continue;
        };
        pending.push(UsageAlert {
            scope: AppSettings::rule_scope_key(id).to_owned(),
            cycle: usage.cycle_key,
            recorded_at: summary.as_of_unix,
            toast,
            threshold,
            notify_system: cfg.system_notifications_enabled,
        });
        *next
            .get_or_insert_with(|| settings.clone())
            .usage_estimate_mut(id) = cfg;
    }
    if let Some(updated) = next {
        save_settings(dirs, &updated)?;
        *settings = updated;
    }
    Ok(pending)
}

fn notification_script(threshold: u8) -> String {
    format!(r#"display notification "套餐用量已达 {threshold}%" with title "Meowoo""#)
}

pub(super) fn notify(threshold: u8) {
    if cfg!(test)
        || !cfg!(target_os = "macos")
        || [
            "MEOWOO_DEV",
            "MEOWOO_DATA_DIR",
            "MEOWOO_LIVE_HEADLESS",
            "MEOWOO_DEMO",
            "MEOWOO_NO_SYSPROXY",
            "MEOWOO_NO_TRAY",
        ]
        .iter()
        .any(|key| std::env::var_os(key).is_some())
    {
        return;
    }
    tokio::spawn(async move {
        let mut command = tokio::process::Command::new("/usr/bin/osascript");
        command
            .arg("-e")
            .arg(notification_script(threshold))
            .kill_on_drop(true);
        let result = tokio::time::timeout(Duration::from_secs(5), command.output()).await;
        if !matches!(result, Ok(Ok(output)) if output.status.success()) {
            warn!("failed to send system usage notification");
        }
    });
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use meowoo_model::{TrafficLedger, TrafficSplitBytes, billing_cycle_key_utc};

    fn plans() -> AppSettings {
        let mut settings = AppSettings {
            active_subscription_id: Some("active".into()),
            subscriptions: vec![
                SubscriptionMeta {
                    id: "active".into(),
                    name: "Private plan".into(),
                    ..Default::default()
                },
                SubscriptionMeta {
                    id: "other".into(),
                    name: "Private plan".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        settings.usage_estimate_mut(Some("active")).quota_bytes = Some(1000);
        settings.usage_estimate_mut(Some("other")).quota_bytes = Some(1000);
        settings
    }

    fn events(capacity: usize) -> (Emitter, mpsc::Receiver<BackendEvent>) {
        let (tx, rx) = mpsc::sync_channel(capacity);
        (
            Emitter {
                tx,
                waker: Arc::new(Mutex::new(None)),
            },
            rx,
        )
    }

    #[test]
    fn hidden_crossing_persists_before_one_private_notification_and_does_not_replay() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = AppDirs::from_root(tmp.path().into());
        let (emit, rx) = events(64);
        *emit.waker.lock().unwrap() = Some(Box::new(|| panic!("woke a hidden window")));
        let mut settings = plans();
        settings
            .usage_estimate_mut(Some("active"))
            .system_notifications_enabled = true;
        let stale = settings.clone();
        let now = unix_now();
        let cycle = billing_cycle_key_utc(now, 1);
        let mut accounting = TrafficAccountingRuntime::load(dirs.traffic_ledger_json.clone(), now);
        let (updates, background) = mpsc::channel();
        accounting.tray_usage = Some(Box::new(move |snapshot| {
            updates
                .send(snapshot.subscription_usages["active"].estimated_used_bytes)
                .unwrap();
        }));
        accounting.calibrate_subscription("active", 799, now);
        refresh(
            &dirs,
            &mut settings,
            &mut accounting,
            false,
            UsageRefresh::Sample,
            &emit,
            |_| panic!("below threshold"),
        );
        assert_eq!(background.try_recv().unwrap(), 799);
        assert!(rx.try_recv().is_err());
        assert!(!dirs.settings_json.exists());

        accounting.calibrate_subscription("active", 920, now);
        let read = || {
            serde_json::from_slice::<AppSettings>(&std::fs::read(&dirs.settings_json).unwrap())
                .unwrap()
        };
        let mut sent = Vec::new();
        refresh(
            &dirs,
            &mut settings,
            &mut accounting,
            false,
            UsageRefresh::Sample,
            &emit,
            |pct| {
                assert_eq!(
                    read().usage_estimates["active"].fired_alerts_by_cycle[&cycle],
                    vec![80, 90]
                );
                sent.push(notification_script(pct));
            },
        );
        assert_eq!(
            sent,
            [r#"display notification "套餐用量已达 90%" with title "Meowoo""#]
        );
        assert_eq!(background.try_recv().unwrap(), 920);
        assert!(
            rx.try_recv().is_err(),
            "background alerts must stay off the window channel"
        );

        apply_preferences(&mut settings, stale.usage_estimates);
        assert_eq!(settings, read());
        let mut restarted = read();
        let mut accounting = TrafficAccountingRuntime::load(dirs.traffic_ledger_json.clone(), now);
        refresh(
            &dirs,
            &mut restarted,
            &mut accounting,
            false,
            UsageRefresh::Sample,
            &emit,
            |_| panic!("replayed after restart"),
        );
        assert!(rx.try_recv().is_err());
        *emit.waker.lock().unwrap() = None;
        refresh(
            &dirs,
            &mut restarted,
            &mut accounting,
            true,
            UsageRefresh::Reopen,
            &emit,
            |_| panic!("system notification while visible"),
        );
        assert!(matches!(
            rx.try_recv(),
            Ok(BackendEvent::TrafficAccounting(_))
        ));
        assert!(matches!(rx.try_recv(), Ok(BackendEvent::Settings(saved)) if *saved == restarted));
        assert!(
            rx.try_recv().is_err(),
            "reopening must not replay a claimed alert"
        );
        accounting.calibrate_subscription("active", 1001, now);
        refresh(
            &dirs,
            &mut restarted,
            &mut accounting,
            true,
            UsageRefresh::Snapshot,
            &emit,
            |_| panic!("foreground must use a toast"),
        );
        let toasts: Vec<_> = rx
            .try_iter()
            .filter_map(|event| match event {
                BackendEvent::Toast(t) => Some(t),
                _ => None,
            })
            .collect();
        assert_eq!(toasts.len(), 1);
        assert_eq!(toasts[0].level, ToastLevel::Error);
        assert_eq!(toasts[0].title, "流量提醒 已超出本周期套餐上限");
        assert!(
            !toasts[0]
                .summary
                .as_deref()
                .unwrap()
                .contains("Private plan")
        );
        assert!(!toasts[0].summary.as_deref().unwrap().contains("1001"));
        assert_eq!(
            read().usage_estimates["active"].fired_alerts_by_cycle[&cycle],
            [80, 90, 100]
        );
    }

    #[test]
    fn provider_and_local_plans_have_independent_preferences_and_cycles() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = AppDirs::from_root(tmp.path().into());
        let mut settings = plans();
        settings.usage_estimates.remove("other");
        settings.subscriptions[1].used_bytes = Some(810);
        settings.subscriptions[1].total_bytes = Some(1000);
        let cfg = settings.usage_estimate_mut(Some("active"));
        cfg.system_notifications_enabled = true;
        cfg.alerts_enabled = false;
        cfg.reset_day = 15;
        cfg.alert_thresholds_pct = vec![95];
        let mut ledger = TrafficLedger::default();
        let dec14 = 1_796_131_200 + 13 * 86_400;
        let dec15 = dec14 + 86_400;
        let delta = TrafficSplitBytes {
            proxy_down: 950,
            ..Default::default()
        };
        ledger.record_delta(dec14, delta, Some("active"));
        let snapshot = ledger.summarize_with_settings(dec14, &settings);
        let provider = record(&dirs, &mut settings, &snapshot).unwrap();
        assert_eq!(provider.len(), 1);
        assert!(!provider[0].notify_system);
        assert!(
            settings.usage_estimates["active"]
                .fired_alerts_by_cycle
                .is_empty()
        );
        let mut stale = settings.usage_estimates.clone();
        stale.remove("other");
        apply_preferences(&mut settings, stale);
        assert_eq!(
            settings.usage_estimates["other"].fired_alerts_by_cycle["2026-12-01"],
            [80]
        );
        settings.usage_estimate_mut(Some("active")).alerts_enabled = true;
        let active = record(&dirs, &mut settings, &snapshot).unwrap();
        assert_eq!(active.len(), 1);
        assert!(active[0].notify_system);
        assert_eq!(active[0].threshold, 95);
        assert_eq!(
            settings.usage_estimates["active"].fired_alerts_by_cycle["2026-11-15"],
            [95]
        );
        assert!(record(&dirs, &mut settings, &snapshot).unwrap().is_empty());
        ledger.record_delta(dec15, delta, Some("active"));
        let next = ledger.summarize_with_settings(dec15, &settings);
        let reset = record(&dirs, &mut settings, &next).unwrap();
        assert_eq!(reset.len(), 1);
        assert!(reset[0].notify_system);
        assert_eq!(reset[0].threshold, 95);
        assert_eq!(
            settings.usage_estimates["active"].fired_alerts_by_cycle["2026-12-15"],
            [95]
        );
    }

    #[test]
    fn import_only_keeps_the_default_plan_and_its_ledger_billing_clock() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = AppDirs::from_root(tmp.path().into());
        let mut settings = plans();
        settings.active_subscription_id = None;
        let scope = AppSettings::rule_scope_key(None);
        let now = 1_796_131_200 + 13 * 86_400;
        let mut ledger = TrafficLedger::default();
        let config = meowoo_model::SubscriptionUsageConfig {
            enabled: true,
            quota_bytes: Some(1000),
            reset_day: Some(15),
            reset_offset: 480.into(),
        };
        ledger.configure_subscription(scope, config.clone(), now);
        ledger.calibrate_subscription(scope, 830, now);
        let snapshot = ledger.summarize_with_settings(now, &settings);
        assert_eq!(record(&dirs, &mut settings, &snapshot).unwrap().len(), 1);
        assert_eq!(ledger.effective_reset_day(scope, &settings), 15);
        assert_eq!(
            ledger.effective_reset_offset(scope, &settings),
            config.reset_offset
        );
        assert_eq!(
            settings.usage_estimates[scope].fired_alerts_by_cycle["2026-11-15"],
            [80]
        );
        let next = ledger.summarize_with_settings(now + 60, &settings);
        assert!(record(&dirs, &mut settings, &next).unwrap().is_empty());
    }

    #[test]
    fn one_slot_retries_each_persisted_toast_once_even_when_usage_is_unchanged() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = AppDirs::from_root(tmp.path().into());
        let (emit, rx) = events(1);
        let mut settings = plans();
        let now = unix_now();
        let mut accounting = TrafficAccountingRuntime::load(dirs.traffic_ledger_json.clone(), now);
        accounting.calibrate_subscription("active", 810, now);
        accounting.calibrate_subscription("other", 920, now);
        let mut poll = |visible| {
            refresh(
                &dirs,
                &mut settings,
                &mut accounting,
                visible,
                UsageRefresh::Sample,
                &emit,
                |_| panic!("foreground alert reached system notifications"),
            );
        };
        poll(true);
        let saved = crate::load_settings_with_env(&dirs, false, None);
        let cycle = billing_cycle_key_utc(now, 1);
        assert_eq!(
            saved.usage_estimates["active"].fired_alerts_by_cycle[&cycle],
            [80]
        );
        assert_eq!(
            saved.usage_estimates["other"].fired_alerts_by_cycle[&cycle],
            [80, 90]
        );
        assert!(matches!(
            rx.try_recv(),
            Ok(BackendEvent::TrafficAccounting(_))
        ));
        poll(true);
        assert!(matches!(rx.try_recv(), Ok(BackendEvent::Toast(t)) if t.title.contains("80%")));
        *emit.waker.lock().unwrap() = Some(Box::new(|| panic!("woke a hidden window")));
        poll(false);
        assert!(rx.try_recv().is_err());
        *emit.waker.lock().unwrap() = None;
        poll(true);
        assert!(matches!(rx.try_recv(), Ok(BackendEvent::Toast(t)) if t.title.contains("90%")));
        poll(true);
        assert!(!rx.try_iter().any(|e| matches!(e, BackendEvent::Toast(_))));
    }

    #[test]
    fn pending_toasts_expire_on_timeout_deletion_or_the_plans_local_reset() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = AppDirs::from_root(tmp.path().into());
        let (emit, rx) = events(1);
        let reset = "2026-12-15T00:00:00+08:00"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .as_second() as u64;
        for (at, elapsed, deleted, thresholds, deliver) in [
            (reset - 2, 1, false, vec![80], true),
            (reset - 1, 1, false, vec![80], false),
            (reset, PENDING_ALERT_TTL_SECS, false, vec![80], false),
            (reset, 1, true, vec![80], false),
            (reset, 1, false, vec![90], false),
        ] {
            let mut settings = plans();
            let cfg = settings.usage_estimate_mut(Some("active"));
            cfg.reset_offset = 480.into();
            cfg.reset_day = 15;
            let mut accounting =
                TrafficAccountingRuntime::load(dirs.traffic_ledger_json.clone(), at);
            accounting.calibrate_subscription("active", 810, at);
            let summary = accounting.background_budget(true, at, &settings).unwrap();
            accounting.pending_usage_alerts = record(&dirs, &mut settings, &summary).unwrap();
            assert_eq!(accounting.pending_usage_alerts.len(), 1);
            settings
                .usage_estimate_mut(Some("active"))
                .alert_thresholds_pct = thresholds;
            if deleted {
                accounting.remove_subscription("active", at);
            }
            retry_pending(&mut accounting, &settings, at + elapsed, true, &emit);
            assert_eq!(
                matches!(rx.try_recv(), Ok(BackendEvent::Toast(_))),
                deliver,
                "at={at} elapsed={elapsed} deleted={deleted}"
            );
            assert!(accounting.pending_usage_alerts.is_empty());
        }
    }

    #[test]
    fn failed_persistence_does_not_claim_or_deliver_and_retries_the_same_sample() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = AppDirs::from_root(tmp.path().into());
        std::fs::create_dir(&dirs.settings_json).unwrap();
        let (emit, rx) = events(64);
        let mut settings = plans();
        let now = unix_now();
        let mut accounting = TrafficAccountingRuntime::load(dirs.traffic_ledger_json.clone(), now);
        accounting.calibrate_subscription("active", 800, now);
        let mut poll = |settings: &mut AppSettings| {
            refresh(
                &dirs,
                settings,
                &mut accounting,
                true,
                UsageRefresh::Sample,
                &emit,
                |_| panic!("must never call macOS"),
            )
        };
        poll(&mut settings);
        assert!(
            settings.usage_estimates["active"]
                .fired_alerts_by_cycle
                .is_empty()
        );
        assert!(!rx.try_iter().any(|e| matches!(e, BackendEvent::Toast(_))));
        std::fs::remove_dir(&dirs.settings_json).unwrap();
        poll(&mut settings);
        assert_eq!(
            rx.try_iter()
                .filter(|e| matches!(e, BackendEvent::Toast(t) if t.title.contains("80%")))
                .count(),
            1
        );
        poll(&mut settings);
        assert!(rx.try_recv().is_err());
    }
}
