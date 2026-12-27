//! Recover preferences dropped by an older settings writer before syncing billing clocks.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufReader, Read};
use std::path::PathBuf;

use meowoo::private_file::open_read_only;
use meowoo_core_manager::paths::{AppDirs, atomic_write_private};
use meowoo_model::{
    AppSettings, BOOTSTRAP_RULE_SCOPE, BillingOffset, StatsUsageConfig, SubscriptionMeta,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

const MAX_BYTES: u64 = 64 * 1024;

#[derive(Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Preferences {
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    privacy_mode: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    manual_exit_check: bool,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    reset_offset_minutes: BTreeMap<String, BillingOffset>,
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    other_subscription_ids: BTreeSet<String>,
}

fn path(dirs: &AppDirs) -> PathBuf {
    dirs.settings_json.with_extension("preferences-v1.json")
}

pub(crate) fn discard(dirs: &AppDirs) {
    let _ = std::fs::remove_file(path(dirs));
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id != BOOTSTRAP_RULE_SCOPE
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn has_plan(sub: &SubscriptionMeta, config: &StatsUsageConfig) -> bool {
    config.quota_bytes.is_some_and(|n| n > 0) || sub.total_bytes.is_some_and(|n| n > 0)
}

fn saved_preferences(dirs: &AppDirs) -> Option<Preferences> {
    // A failed privacy write can leave the resident in private mode for this session only.
    let file = open_read_only(&dirs.settings_json).ok()?;
    let settings: AppSettings = serde_json::from_reader(BufReader::new(file)).ok()?;
    let mut prefs = Preferences {
        privacy_mode: settings.privacy_mode,
        manual_exit_check: settings.manual_exit_check,
        ..Default::default()
    };
    for sub in settings.subscriptions {
        if !valid_id(&sub.id) {
            continue;
        }
        if let Some(config) = settings.usage_estimate(&sub.id)
            && has_plan(&sub, config)
            && config.reset_offset != BillingOffset::default()
        {
            prefs
                .reset_offset_minutes
                .insert(sub.id, config.reset_offset);
        } else if prefs.privacy_mode || prefs.manual_exit_check {
            prefs.other_subscription_ids.insert(sub.id);
        }
    }
    (prefs.privacy_mode || prefs.manual_exit_check || !prefs.reset_offset_minutes.is_empty())
        .then_some(prefs)
}

pub(crate) fn save(dirs: &AppDirs) {
    let Some(bytes) = saved_preferences(dirs).and_then(|prefs| serde_json::to_vec(&prefs).ok())
    else {
        discard(dirs);
        return;
    };
    if bytes.len() as u64 > MAX_BYTES || atomic_write_private(&path(dirs), &bytes).is_err() {
        discard(dirs);
        tracing::warn!("failed to preserve rollback preferences");
    }
}

fn read_snapshot(dirs: &AppDirs) -> Option<Preferences> {
    let file = open_read_only(&path(dirs)).ok()?;
    let meta = file.metadata().ok()?;
    let settings = open_read_only(&dirs.settings_json).ok()?.metadata().ok()?;
    if meta.len() > MAX_BYTES || settings.modified().ok()? < meta.modified().ok()? {
        return None;
    }
    serde_json::from_reader(BufReader::new(file.take(MAX_BYTES))).ok()
}

impl Preferences {
    fn matches(&self, settings: &AppSettings, raw: &Value) -> bool {
        // The old writer always emitted a complete settings object without either switch.
        let legacy_fields = [
            "mixed_port",
            "dns_strategy",
            "window_material",
            "system_proxy_bypass",
            "auto_check_app_update",
            "update_channel",
            "active_subscription_id",
            "subscriptions",
        ];
        let newer_fields = [
            "privacy_mode",
            "manual_exit_check",
            "node_favorites",
            "node_recents",
        ];
        if legacy_fields.iter().any(|key| raw.get(key).is_none())
            || newer_fields.iter().any(|key| raw.get(key).is_some())
        {
            return false;
        }
        if settings.subscriptions.is_empty() {
            return self.other_subscription_ids.is_empty() && self.reset_offset_minutes.is_empty();
        }
        settings.subscriptions.iter().any(|sub| {
            valid_id(&sub.id)
                && (self.reset_offset_minutes.contains_key(&sub.id)
                    || self.other_subscription_ids.contains(&sub.id))
        })
    }
}

pub(crate) fn restore(dirs: &AppDirs, raw: &str, settings: &mut AppSettings) {
    if let Some(prefs) = read_snapshot(dirs)
        && let Ok(mut doc) = serde_json::from_str::<Value>(raw)
        && prefs.matches(settings, &doc)
    {
        let mut changed = prefs.privacy_mode || prefs.manual_exit_check;
        settings.privacy_mode = prefs.privacy_mode;
        settings.manual_exit_check = prefs.manual_exit_check;
        doc["privacy_mode"] = prefs.privacy_mode.into();
        doc["manual_exit_check"] = prefs.manual_exit_check.into();
        for sub in &settings.subscriptions {
            let id = &sub.id;
            if let Some(&offset) = prefs.reset_offset_minutes.get(id)
                && offset != BillingOffset::default()
                && valid_id(id)
                && let Some(config) = settings
                    .subscription_states
                    .get_mut(id)
                    .and_then(|state| state.usage_estimate.as_mut())
                && has_plan(sub, config)
                && let Some(entry) = doc["usage_estimates"][id].as_object_mut()
                && !entry.contains_key("reset_offset_minutes")
                && !entry.contains_key("system_notifications_enabled")
            {
                config.reset_offset = offset;
                entry.insert("reset_offset_minutes".into(), i16::from(offset).into());
                changed = true;
            }
        }
        if changed
            && serde_json::to_vec_pretty(&doc)
                .map_err(std::io::Error::other)
                .and_then(|bytes| atomic_write_private(&dirs.settings_json, &bytes))
                .is_err()
        {
            tracing::warn!("failed to persist restored preferences");
            return;
        }
    }
    discard(dirs);
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::load_settings_with_env;
    use meowoo_model::{TrafficLedger, TrafficSplitBytes};
    use serde_json::json;
    use std::ffi::OsStr;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    const NOW: u64 = 20_500 * 86_400 + 18 * 3_600 + 46 * 60;

    fn configured(ids: &[&str]) -> AppSettings {
        let mut settings = AppSettings {
            privacy_mode: true,
            manual_exit_check: true,
            active_subscription_id: ids.first().map(|id| id.to_string()),
            ..Default::default()
        };
        for &id in ids {
            settings.subscriptions.push(SubscriptionMeta {
                id: id.into(),
                source_label: "private.example".into(),
                ..Default::default()
            });
            let cfg = settings.usage_estimate_mut(Some(id));
            cfg.quota_bytes = Some(100_000);
            cfg.reset_offset = "+05:30".parse().unwrap();
            cfg.reset_day = cfg.reset_offset.date(NOW).day;
            cfg.system_notifications_enabled = true;
            settings
                .subscription_states
                .entry(id.into())
                .or_default()
                .node_favorites = Some(vec!["private node".into()]);
        }
        settings
    }

    fn old_writer(settings: &AppSettings) -> Value {
        let mut doc = serde_json::to_value(settings).unwrap();
        for key in [
            "privacy_mode",
            "manual_exit_check",
            "node_favorites",
            "node_recents",
        ] {
            doc.as_object_mut().unwrap().remove(key);
        }
        if let Some(plans) = doc
            .get_mut("usage_estimates")
            .and_then(Value::as_object_mut)
        {
            for plan in plans.values_mut() {
                let fields = plan.as_object_mut().unwrap();
                fields.remove("reset_offset_minutes");
                fields.remove("system_notifications_enabled");
            }
        }
        doc
    }

    fn snapshot(dirs: &AppDirs, settings: &AppSettings) {
        rewrite(dirs, settings);
        save(dirs);
    }

    fn rewrite(dirs: &AppDirs, doc: &impl Serialize) {
        atomic_write_private(
            &dirs.settings_json,
            &serde_json::to_vec_pretty(doc).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn old_rewrite_keeps_switches_and_plan_midnight_across_restarts() {
        let temp = tempfile::tempdir().unwrap();
        let dirs = AppDirs::from_root(temp.path().into());
        let settings = configured(&["test"]);
        snapshot(&dirs, &settings);
        assert_eq!(
            fs::metadata(path(&dirs)).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let saved: Value = serde_json::from_slice(&fs::read(path(&dirs)).unwrap()).unwrap();
        assert_eq!(
            saved,
            json!({
                "privacy_mode": true, "manual_exit_check": true, "reset_offset_minutes": {"test":330}
            })
        );
        let mut old = old_writer(&settings);
        old["mixed_port"] = 17890.into();
        rewrite(&dirs, &old);

        let mut ledger = TrafficLedger::default();
        ledger.sync_subscription_clocks(&settings, NOW - 1200);
        for (time, proxy_down) in [(NOW - 1200, 8000), (NOW, 1000)] {
            ledger.record_delta(
                time,
                TrafficSplitBytes {
                    proxy_down,
                    ..Default::default()
                },
                Some("test"),
            );
        }
        let mut wire = serde_json::to_value(&ledger).unwrap();
        wire["subscription_usage"]["test"]["config"]
            .as_object_mut()
            .unwrap()
            .remove("reset_offset_minutes");
        for key in ["original_hours", "quarter_hours"] {
            wire.as_object_mut().unwrap().remove(key);
            wire["subscription_usage"]["test"]
                .as_object_mut()
                .unwrap()
                .remove(key);
        }
        let mut back: TrafficLedger = serde_json::from_value(wire).unwrap();
        assert!(back.restore_quarter_hours(ledger.quarter_hour_snapshot().unwrap(), NOW));
        for (env, port) in [(Some(OsStr::new("18999")), 18999), (None, 17890)] {
            let loaded = load_settings_with_env(&dirs, false, env);
            assert!(!path(&dirs).exists());
            assert!(loaded.privacy_mode && loaded.manual_exit_check);
            assert_eq!(loaded.mixed_port.get(), port);
            assert_eq!(
                loaded.usage_estimate("test").unwrap().reset_offset,
                330.into()
            );
            assert!(
                !loaded
                    .usage_estimate("test")
                    .unwrap()
                    .system_notifications_enabled
            );
            assert!(
                loaded
                    .subscription_states
                    .values()
                    .all(|state| state.node_favorites.is_none())
            );
            back.sync_subscription_clocks(&loaded, NOW + 1);
            let summary = back.summarize_with_settings(NOW + 1, &loaded);
            assert_eq!(
                summary.subscription_usages["test"].cycle_weighted_proxy_bytes,
                1000
            );
            assert_eq!(summary.last_90d.proxy_total(), 9000);
        }
    }

    #[test]
    fn current_switches_and_utc_win_and_defaults_clear_the_snapshot() {
        let temp = tempfile::tempdir().unwrap();
        let dirs = AppDirs::from_root(temp.path().into());
        let mut settings = configured(&["test"]);
        snapshot(&dirs, &settings);
        settings.privacy_mode = false;
        settings.manual_exit_check = false;
        settings.usage_estimate_mut(Some("test")).reset_offset = BillingOffset::default();
        rewrite(&dirs, &settings);
        assert_eq!(load_settings_with_env(&dirs, false, None), settings);
        assert!(!path(&dirs).exists());
        snapshot(&dirs, &configured(&["test"]));
        snapshot(&dirs, &settings);
        assert!(!path(&dirs).exists());
        rewrite(&dirs, &old_writer(&settings));
        let loaded = load_settings_with_env(&dirs, false, None);
        assert!(!loaded.privacy_mode && !loaded.manual_exit_check);
        assert_eq!(
            loaded.usage_estimate("test").unwrap().reset_offset,
            BillingOffset::default()
        );
    }

    #[test]
    fn only_live_configured_plans_missing_the_offset_are_restored() {
        let temp = tempfile::tempdir().unwrap();
        let dirs = AppDirs::from_root(temp.path().into());
        let mut settings = configured(&["kept", "removed", "no-plan", "cleared", "utc"]);
        snapshot(&dirs, &settings);
        settings.subscriptions.retain(|s| s.id != "removed");
        settings.remove_usage_estimate("no-plan");
        settings.usage_estimate_mut(Some("cleared")).quota_bytes = None;
        let mut old = old_writer(&settings);
        old["usage_estimates"]["utc"]["reset_offset_minutes"] = 0.into();
        rewrite(&dirs, &old);
        let loaded = load_settings_with_env(&dirs, false, None);
        assert_eq!(
            loaded.usage_estimate("kept").unwrap().reset_offset,
            330.into()
        );
        assert!(!loaded.subscriptions.iter().any(|s| s.id == "removed"));
        assert!(loaded.usage_estimate("no-plan").is_none());
        for id in ["removed", "cleared", "utc"] {
            assert_eq!(
                loaded.usage_estimate(id).unwrap().reset_offset,
                BillingOffset::default()
            );
        }
    }

    #[test]
    fn missing_corrupt_or_rebuilt_settings_discard_stale_preferences() {
        let temp = tempfile::tempdir().unwrap();
        let dirs = AppDirs::from_root(temp.path().into());
        let settings = configured(&["test"]);
        for replacement in [
            None,
            Some("{".into()),
            Some("{}".into()),
            Some(old_writer(&AppSettings::default()).to_string()),
            Some(old_writer(&configured(&["new"])).to_string()),
        ] {
            snapshot(&dirs, &settings);
            if let Some(raw) = replacement {
                atomic_write_private(&dirs.settings_json, raw.as_bytes()).unwrap();
            } else {
                fs::remove_file(&dirs.settings_json).unwrap();
            }
            let loaded = load_settings_with_env(&dirs, false, None);
            assert!(!loaded.privacy_mode && !loaded.manual_exit_check);
            assert!(!path(&dirs).exists());
            rewrite(&dirs, &old_writer(&settings));
            assert!(!load_settings_with_env(&dirs, false, None).privacy_mode);
        }
    }

    #[test]
    fn only_private_bounded_snapshots_from_saved_settings_are_used() {
        let temp = tempfile::tempdir().unwrap();
        let dirs = AppDirs::from_root(temp.path().into());
        let mut settings = configured(&[]);
        settings.manual_exit_check = false;
        save(&dirs);
        assert!(!path(&dirs).exists());
        snapshot(&dirs, &settings);
        let backup = path(&dirs);
        let bytes = fs::read(&backup).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap(),
            json!({"privacy_mode":true})
        );
        let target = temp.path().join("target");
        fs::rename(&backup, &target).unwrap();
        symlink(&target, &backup).unwrap();
        let load = || {
            rewrite(&dirs, &old_writer(&settings));
            load_settings_with_env(&dirs, false, None).privacy_mode
        };
        assert!(!load());
        assert_eq!(fs::read(&target).unwrap(), bytes);
        atomic_write_private(&backup, &bytes).unwrap();
        fs::set_permissions(&backup, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!load());
        let mut oversized = bytes.clone();
        oversized.resize(MAX_BYTES as usize + 1, b' ');
        atomic_write_private(&backup, &oversized).unwrap();
        assert!(!load());
        atomic_write_private(&backup, &bytes).unwrap();
        assert!(load());
    }
}
