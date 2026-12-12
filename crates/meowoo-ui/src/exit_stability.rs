use std::collections::BTreeMap;

use meowoo_model::format::parse_rfc3339_unix_secs;
use meowoo_model::{AppState, BackendEvent, LogEntry, LogLevel};

const WINDOW_SECS: u64 = 300;

#[derive(Default)]
pub(crate) struct ExitStability {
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
    fn track_exit(&mut self, name: &str) {
        if self.node != name {
            *self = Self {
                node: name.to_owned(),
                ..Self::default()
            };
        }
    }

    pub(crate) fn observe(&mut self, app: &AppState, event: &BackendEvent, now: u64) {
        match event {
            BackendEvent::CoreStatus(status) if status != &app.core_status => {
                *self = Self::default();
            }
            BackendEvent::Subscriptions(_, active)
                if active != &app.settings.active_subscription_id =>
            {
                *self = Self::default();
            }
            BackendEvent::Settings(settings)
                if settings.active_subscription_id != app.settings.active_subscription_id =>
            {
                *self = Self::default();
            }
            BackendEvent::Statistics(stats) => {
                let name = app.resolved_exit().name;
                self.track_exit(&name);
                if !can_observe(app, &name) || app.settings.log_level > LogLevel::Warning {
                    self.download = None;
                    self.last_flow = None;
                    return;
                }
                let Some(total) = stats.proxies.get(&self.node) else {
                    self.download.get_or_insert((now, 0));
                    return;
                };
                if let Some((sampled, previous)) = self.download
                    && recent(sampled, now)
                    && total.download > previous
                {
                    self.last_flow = Some(now);
                }
                self.download = Some((now, total.download));
            }
            BackendEvent::LogsBatch(entries) => {
                let mut exit = None;
                for entry in entries {
                    let Some(node) = failed_node(app, entry) else {
                        continue;
                    };
                    let name = exit.get_or_insert_with(|| app.resolved_exit().name);
                    let second = log_second(&entry.timestamp, now);
                    if node == name.as_str() && can_observe(app, name) && recent(second, now) {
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
        if self.last_flow.is_some_and(|second| !recent(second, now)) {
            self.last_flow = None;
        }
        while self
            .failures
            .first_key_value()
            .is_some_and(|(&second, _)| !recent(second, now))
        {
            self.failures.pop_first();
        }
        while self
            .failures
            .last_key_value()
            .is_some_and(|(&second, _)| second > now)
        {
            self.failures.pop_last();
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
    app.core_status.is_running()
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
    let mut parts = timestamp.split(':').map(str::parse::<u64>);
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
    let delimiter = " → ";
    let candidates = detail
        .match_indices(delimiter)
        .map(|(at, _)| &detail[at + delimiter.len()..]);
    for candidate in candidates.chain(std::iter::once(detail)) {
        for (end, _) in candidate.rmatch_indices(": ") {
            let name = &candidate[..end];
            if app
                .proxies
                .proxies
                .get(name)
                .is_some_and(|proxy| !proxy.is_group())
            {
                return Some(name);
            }
        }
    }
    None
}
