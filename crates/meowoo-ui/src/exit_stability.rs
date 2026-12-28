use std::collections::BTreeMap;

use meowoo_model::format::parse_rfc3339_unix_secs;
use meowoo_model::{AppState, BackendEvent, LogEntry, LogLevel};

const WINDOW_SECS: u64 = 300;

#[derive(Default)]
pub(crate) struct ExitStability {
    since: u64,
    switching: bool,
    node: String,
    download: Option<(u64, u64)>,
    last_flow: Option<u64>,
    failures: BTreeMap<u64, usize>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Observation {
    Waiting,
    Flowing,
    Failures(usize),
}

impl ExitStability {
    pub(crate) fn reset(&mut self, since: u64, switching: bool) {
        *self = Self {
            since,
            switching,
            ..Self::default()
        };
    }

    fn track_exit(&mut self, name: &str) {
        if self.node != name {
            self.reset(self.since, false);
            self.node = name.to_owned();
        }
    }

    pub(crate) fn observe(&mut self, app: &AppState, event: &BackendEvent, now: u64) {
        use BackendEvent::*;
        match event {
            CoreStatus(status) if status != &app.core_status => self.reset(now, false),
            Subscriptions(..) | Settings(_)
                if self.switching || crate::state::subscription_changed(app, event) =>
            {
                self.reset(now, false);
            }
            _ if self.switching => {}
            Statistics(stats) => {
                let name = app.resolved_exit().name;
                self.track_exit(&name);
                if !can_observe(app, &name) || app.settings.log_level > LogLevel::Warning {
                    self.download = None;
                    self.last_flow = None;
                    return;
                }
                let previous = self.download.filter(|(sampled, _)| recent(*sampled, now));
                if let Some(total) = stats.proxies.get(&self.node) {
                    if previous.is_some_and(|(_, bytes)| total.download > bytes) {
                        self.last_flow = Some(now);
                    }
                    self.download = Some((now, total.download));
                } else if previous.is_none_or(|(_, bytes)| bytes == 0) {
                    self.download = Some((now, 0));
                }
            }
            LogsBatch(entries) => {
                let mut exit = None;
                for entry in entries {
                    let Some(node) = failed_node(app, entry) else {
                        continue;
                    };
                    let Some(name) = exit.get_or_insert_with(|| {
                        let name = app.resolved_exit().name;
                        can_observe(app, &name).then_some(name)
                    }) else {
                        return;
                    };
                    if node != name.as_str() {
                        continue;
                    }
                    let second = log_second(&entry.timestamp, now);
                    if second >= self.since && recent(second, now) {
                        self.track_exit(name);
                        *self.failures.entry(second).or_default() += 1;
                    }
                }
            }
            _ => {}
        }
    }

    pub(crate) fn expire(&mut self, now: u64) -> bool {
        let previous = (self.last_flow, self.failures.len());
        self.last_flow = self.last_flow.filter(|&second| recent(second, now));
        let failures = &mut self.failures;
        while failures
            .first_key_value()
            .is_some_and(|(&t, _)| !recent(t, now))
        {
            failures.pop_first();
        }
        while failures.last_key_value().is_some_and(|(&t, _)| t > now) {
            failures.pop_last();
        }
        previous != (self.last_flow, self.failures.len())
    }

    pub(crate) fn status(&self, app: &AppState, node: &str) -> Option<Observation> {
        if !can_observe(app, node) {
            return None;
        }
        if self.node == node && !self.failures.is_empty() {
            return Some(Observation::Failures(self.failures.values().sum()));
        }
        if app.settings.log_level > LogLevel::Warning {
            return None;
        }
        if self.node == node && self.last_flow.is_some() {
            return Some(Observation::Flowing);
        }
        Some(Observation::Waiting)
    }
}

fn can_observe(app: &AppState, node: &str) -> bool {
    app.core_is_serving()
        && app
            .proxies
            .proxies
            .get(node)
            .is_some_and(|proxy| !proxy.is_builtin() && !proxy.is_group())
}

fn recent(second: u64, now: u64) -> bool {
    now.checked_sub(second).is_some_and(|age| age < WINDOW_SECS)
}

fn log_second(timestamp: &str, now: u64) -> u64 {
    if let Some(second) = parse_rfc3339_unix_secs(timestamp) {
        return second.max(0) as u64;
    }
    let clock = timestamp.split('.').next().unwrap_or_default();
    let mut parts = clock.split(':').map(str::parse::<u64>);
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(Ok(hour @ 0..24)), Some(Ok(minute @ 0..60)), Some(Ok(second @ 0..60)), None) => {
            let utc = hour * 3600 + minute * 60 + second;
            now.saturating_sub((now % 86400 + 86400 - utc) % 86400)
        }
        _ => now,
    }
}

fn failed_node<'a>(app: &AppState, entry: &'a LogEntry) -> Option<&'a str> {
    if !matches!(entry.level, LogLevel::Warning | LogLevel::Error)
        || entry.module.eq_ignore_ascii_case("session")
    {
        return None;
    }
    let (_, detail) = entry.message.split_once(" dial error using ")?;
    let nodes = &app.proxies.proxies;
    let delimiter = " → ";
    for (end, _) in detail.rmatch_indices(": ") {
        let route = &detail[..end];
        let suffixes = route
            .match_indices(delimiter)
            .map(|(at, _)| &route[at + delimiter.len()..]);
        for name in std::iter::once(route).chain(suffixes) {
            if name == "DIRECT" {
                return None;
            }
            if nodes.get(name).is_some_and(|proxy| !proxy.is_group()) {
                return Some(name);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use meowoo_model::{StatisticsSnapshot, ThemePreference};

    #[test]
    fn missing_totals_preserve_only_a_recent_nonzero_baseline() {
        let app = AppState::demo_fixture(ThemePreference::Dark, false);
        let node = app.resolved_exit().name;
        let mut monitor = ExitStability::default();
        let mut stats = StatisticsSnapshot::default();
        stats.proxies.entry(node.clone()).or_default().download = 10;
        let empty = BackendEvent::Statistics(StatisticsSnapshot::default());
        monitor.observe(&app, &BackendEvent::Statistics(stats.clone()), 10);
        monitor.observe(&app, &empty, 309);
        assert_eq!(monitor.download, Some((10, 10)));
        monitor.observe(&app, &empty, 310);
        assert_eq!(monitor.download, Some((310, 0)));
        monitor.observe(&app, &empty, 311);
        assert_eq!(monitor.download, Some((311, 0)));
        monitor.observe(&app, &BackendEvent::Statistics(stats), 312);
        assert_eq!(monitor.status(&app, &node), Some(Observation::Flowing));
        assert!(monitor.expire(311));
        assert_eq!(monitor.status(&app, &node), Some(Observation::Waiting));
    }

    #[test]
    fn settings_confirmation_resumes_observation_even_when_switch_was_rejected() {
        let app = AppState::demo_fixture(ThemePreference::Dark, false);
        let node = app.resolved_exit().name;
        let mut monitor = ExitStability::default();
        let failure = |timestamp: &str| LogEntry {
            level: LogLevel::Warning,
            message: format!("Tun example.org:443 dial error using {node}: timed out"),
            timestamp: timestamp.into(),
            ..Default::default()
        };
        let batch = BackendEvent::LogsBatch(vec![
            failure("00:00:19"),
            failure("00:00:20"),
            failure("00:00:20"),
        ]);
        let same = BackendEvent::Settings(Box::new(app.settings.clone()));
        monitor.reset(10, true);
        monitor.observe(&app, &batch, 20);
        assert_eq!(monitor.status(&app, &node), Some(Observation::Waiting));
        monitor.observe(&app, &same, 20);
        monitor.observe(&app, &batch, 21);
        monitor.observe(&app, &same, 22);
        assert_eq!(monitor.status(&app, &node), Some(Observation::Failures(2)));
        let mut settings = app.settings.clone();
        settings.active_subscription_id = Some("other".into());
        monitor.observe(&app, &BackendEvent::Settings(Box::new(settings)), 23);
        assert_eq!(monitor.status(&app, &node), Some(Observation::Waiting));
    }

    #[test]
    fn resuming_observation_requires_fresh_flow_and_ignores_offline_failures() {
        let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
        let node = app.resolved_exit().name;
        let mut monitor = ExitStability::default();
        let sample = |bytes| {
            let mut stats = StatisticsSnapshot::default();
            stats.proxies.entry(node.clone()).or_default().download = bytes;
            BackendEvent::Statistics(stats)
        };
        monitor.observe(&app, &sample(10), 1);
        monitor.observe(&app, &sample(20), 2);
        assert_eq!(monitor.status(&app, &node), Some(Observation::Flowing));

        app.settings.log_level = LogLevel::Error;
        monitor.observe(&app, &sample(30), 3);
        assert_eq!(monitor.status(&app, &node), None);
        app.settings.log_level = LogLevel::Warning;
        let running = std::mem::replace(&mut app.core_status, meowoo_model::CoreStatus::Stopped);
        let failure = BackendEvent::LogsBatch(vec![LogEntry {
            level: LogLevel::Error,
            message: format!("Tun example.test:443 dial error using {node}: timed out"),
            timestamp: "00:00:04".into(),
            ..Default::default()
        }]);
        monitor.observe(&app, &failure, 4);
        app.core_status = running;
        monitor.observe(&app, &sample(40), 5);
        assert_eq!(monitor.status(&app, &node), Some(Observation::Waiting));
        monitor.observe(&app, &sample(41), 6);
        assert_eq!(monitor.status(&app, &node), Some(Observation::Flowing));
        monitor.observe(&app, &failure, 7);
        assert_eq!(monitor.status(&app, &node), Some(Observation::Failures(1)));
    }
}
