use std::collections::VecDeque;

use meowoo_model::{AppState, BackendEvent, LogEntry, LogLevel};

const WINDOW_SECS: u64 = 300;

#[derive(Default)]
pub(crate) struct ExitStability {
    node: String,
    download: Option<u64>,
    last_flow: Option<u64>,
    failures: VecDeque<(u64, usize)>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Observation {
    Waiting,
    Flowing,
    Failures(usize),
}

impl ExitStability {
    fn track_exit(&mut self, app: &AppState) -> bool {
        let name = app.resolved_exit().name;
        let enabled = can_observe(app, &name);
        if !enabled || self.node != name {
            *self = Self {
                node: name,
                ..Self::default()
            };
        }
        enabled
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
            BackendEvent::Statistics(stats) if self.track_exit(app) => {
                let Some(total) = stats.proxies.get(&self.node) else {
                    self.download.get_or_insert(0);
                    return;
                };
                if self
                    .download
                    .is_some_and(|previous| total.download > previous)
                {
                    self.last_flow = Some(now);
                }
                self.download = Some(total.download);
            }
            BackendEvent::LogsBatch(entries) if self.track_exit(app) => {
                let count = entries
                    .iter()
                    .filter(|entry| dial_failed(entry, &self.node))
                    .count();
                if count == 0 {
                    return;
                }
                if let Some((second, total)) = self.failures.back_mut()
                    && *second == now
                {
                    *total += count;
                } else {
                    self.failures.push_back((now, count));
                }
            }
            _ => {}
        }
    }

    pub(crate) fn expire(&mut self, now: u64) -> bool {
        let expired = |second: u64| now < second || now - second >= WINDOW_SECS;
        let previous = (self.last_flow, self.failures.len());
        if self.last_flow.is_some_and(expired) {
            self.last_flow = None;
        }
        while self
            .failures
            .front()
            .is_some_and(|&(second, _)| expired(second))
        {
            self.failures.pop_front();
        }
        previous != (self.last_flow, self.failures.len())
    }

    pub(crate) fn status(&self, app: &AppState, node: &str) -> Option<Observation> {
        if !can_observe(app, node) {
            return None;
        }
        if self.node == node && !self.failures.is_empty() {
            return Some(Observation::Failures(
                self.failures.iter().map(|(_, count)| count).sum(),
            ));
        }
        if self.node == node && self.last_flow.is_some() {
            return Some(Observation::Flowing);
        }
        Some(Observation::Waiting)
    }
}

fn can_observe(app: &AppState, node: &str) -> bool {
    app.core_status.is_running()
        && app.settings.log_level <= LogLevel::Warning
        && app
            .proxies
            .proxies
            .get(node)
            .is_some_and(|proxy| !proxy.is_builtin() && !proxy.is_group())
}

fn dial_failed(entry: &LogEntry, node: &str) -> bool {
    let Some((_, detail)) = entry.message.split_once(" dial error using ") else {
        return false;
    };
    matches!(entry.level, LogLevel::Warning | LogLevel::Error)
        && detail
            .split_once(": ")
            .is_some_and(|(route, _)| route.rsplit(" → ").next() == Some(node))
}
