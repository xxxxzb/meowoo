use std::collections::VecDeque;
use std::mem::discriminant;

use meowoo_model::{AppUpdateStatus, BackendEvent};

pub const WINDOW_EVENT_CAPACITY: usize = 512;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Delivery {
    Reliable,
    Snapshot,
    Log,
}

fn delivery(event: &BackendEvent) -> Delivery {
    match event {
        BackendEvent::LogsBatch(_) => Delivery::Log,
        BackendEvent::Traffic(_)
        | BackendEvent::TrafficAccounting(_)
        | BackendEvent::ProcessMemory(_)
        | BackendEvent::Statistics(_)
        | BackendEvent::Connections(_)
        | BackendEvent::AppUpdateStatus(AppUpdateStatus::Downloading { .. })
        | BackendEvent::CoreUpgradeProgress { .. } => Delivery::Snapshot,
        _ => Delivery::Reliable,
    }
}

/// FIFO with space reserved for results and at most one extra entry per snapshot kind.
pub struct EventQueue {
    events: VecDeque<Box<BackendEvent>>,
    log_limit: usize,
    capacity: usize,
}

impl EventQueue {
    #[must_use]
    pub fn new(log_limit: usize, capacity: usize) -> Self {
        assert!(log_limit < capacity);
        Self {
            events: VecDeque::new(),
            log_limit,
            capacity,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    /// Returns false for discarded logs, or the undelivered event on reliable overflow.
    pub fn push(&mut self, mut event: Box<BackendEvent>) -> Result<bool, Box<BackendEvent>> {
        if self.events.len() >= self.log_limit {
            match delivery(&event) {
                Delivery::Log => return Ok(false),
                Delivery::Snapshot if self.merge_snapshot(&mut event) => {}
                _ if self.events.len() >= self.capacity => {
                    let Some(index) = self
                        .events
                        .iter()
                        .position(|e| delivery(e) == Delivery::Log)
                    else {
                        return Err(event);
                    };
                    self.events.remove(index);
                }
                _ => {}
            }
        }
        self.events.push_back(event);
        Ok(true)
    }

    // A new interval after a possible baseline reset needs its own queue slot.
    fn merge_snapshot(&mut self, event: &mut BackendEvent) -> bool {
        if let BackendEvent::Connections(next) = event {
            for (index, old) in self.events.iter().enumerate().rev() {
                match &**old {
                    BackendEvent::Connections(previous) => {
                        next.measure_rates_from(previous);
                        self.events.remove(index);
                        return true;
                    }
                    BackendEvent::Settings(_)
                    | BackendEvent::Subscriptions(..)
                    | BackendEvent::CoreStatus(_)
                    | BackendEvent::CoreUpgradeStage(_) => return false,
                    _ => {}
                }
            }
        } else {
            let same = |old: &BackendEvent| {
                discriminant(old) == discriminant(event) && delivery(old) == Delivery::Snapshot
            };
            if let Some(index) = self.events.iter().rposition(|old| same(old)) {
                // Entries at or beyond log_limit were already merged on insertion.
                if index < self.log_limit {
                    self.events.retain(|old| !same(old));
                } else if self.events.len() - index <= 2 {
                    // Swapping with the back preserves FIFO order for the final two slots.
                    self.events.swap_remove_back(index);
                } else {
                    self.events.remove(index);
                }
            }
        }
        true
    }

    pub fn pop(&mut self) -> Option<Box<BackendEvent>> {
        self.events.pop_front()
    }

    pub(crate) fn restore_front(&mut self, event: Box<BackendEvent>) {
        self.events.push_front(event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{IpcMessage, decode_frame, encode_frame};
    use meowoo_model::{AppState, ConnectionEntry, ConnectionsSnapshot};

    fn reading(download: u64) -> BackendEvent {
        BackendEvent::Connections(ConnectionsSnapshot {
            connections: vec![ConnectionEntry {
                id: "one".into(),
                download,
                ..Default::default()
            }],
            ..Default::default()
        })
    }

    #[test]
    fn fast_replacement_only_applies_to_an_already_merged_tail() {
        let mut queue = EventQueue::new(4, 8);
        let tick = |down| {
            BackendEvent::Traffic(meowoo_model::TrafficSample {
                down,
                ..Default::default()
            })
        };
        let marker = BackendEvent::ExitChecking(42);
        for event in [tick(1), marker.clone(), tick(2), tick(3), tick(4), tick(5)] {
            assert_eq!(queue.push(Box::new(event)), Ok(true));
        }
        // Dropping below the threshold allows unmerged samples again.
        for sample in 6..=10 {
            assert_eq!(queue.push(Box::new(tick(sample))), Ok(true));
        }
        assert_eq!(queue.pop().as_deref(), Some(&marker));
        assert_eq!(queue.pop().as_deref(), Some(&tick(10)));
        assert!(queue.is_empty());
    }

    #[test]
    fn mixed_bursts_and_partial_drains_match_full_snapshot_scans() {
        for threshold in [0, 1, 4, 16] {
            let mut expected = EventQueue::new(threshold, 24);
            let mut actual = EventQueue::new(threshold, 24);
            let mut seed = 7_u64;
            for i in 0..5000 {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                let event = match seed >> 60 {
                    0 => BackendEvent::Settings(Box::default()),
                    1 => BackendEvent::LogsBatch(vec![]),
                    2 => BackendEvent::AppUpdateStatus(AppUpdateStatus::Checking { manual: true }),
                    3 => BackendEvent::ExitChecking(i),
                    4 => reading(i),
                    5..=7 => BackendEvent::AppUpdateStatus(AppUpdateStatus::Downloading {
                        version: String::new(),
                        received_bytes: i,
                        total_bytes: 5000,
                    }),
                    8..=10 => BackendEvent::ProcessMemory(Default::default()),
                    _ => BackendEvent::Traffic(meowoo_model::TrafficSample {
                        down: i,
                        ..Default::default()
                    }),
                };
                let got = actual.push(Box::new(event.clone()));
                let result = if expected.events.len() >= threshold
                    && delivery(&event) == Delivery::Snapshot
                    && !matches!(event, BackendEvent::Connections(_))
                {
                    expected.events.retain(|old| {
                        discriminant(&**old) != discriminant(&event)
                            || delivery(old) != Delivery::Snapshot
                    });
                    expected.events.push_back(Box::new(event));
                    Ok(true)
                } else {
                    expected.push(Box::new(event))
                };
                assert_eq!(got, result);
                if seed & 3 == 0 {
                    assert_eq!(actual.pop(), expected.pop());
                } else if seed & 7 == 1
                    && let Some(front) = actual.pop()
                {
                    actual.restore_front(front);
                }
                assert_eq!(
                    actual.events, expected.events,
                    "step {i}, threshold {threshold}"
                );
            }
        }
    }

    #[test]
    fn connection_sampling_respects_subscription_and_core_transitions() {
        for (transition, expected) in [
            (
                BackendEvent::Subscriptions(vec![], Some("second".into())),
                0,
            ),
            (BackendEvent::Settings(Box::default()), 0),
            (
                BackendEvent::CoreStatus(meowoo_model::CoreStatus::Stopped),
                0,
            ),
            (
                BackendEvent::Subscriptions(vec![], Some("first".into())),
                200,
            ),
        ] {
            let mut state = AppState::default();
            state.settings.active_subscription_id = Some("first".into());
            state.apply_event(reading(100));
            let mut queue = EventQueue::new(1, 4);
            for event in [reading(150), reading(200), transition, reading(400)] {
                assert_eq!(queue.push(Box::new(event)), Ok(true));
            }
            while let Some(event) = queue.pop() {
                state.apply_event(*event);
            }
            assert_eq!(state.connections.connections[0].down_speed, expected);
        }
    }

    #[test]
    fn coalescing_matches_totals_with_duplicates_resets_and_presampled_rates() {
        let row = |id: &str, upload, download| ConnectionEntry {
            id: id.into(),
            upload,
            download,
            ..Default::default()
        };
        let previous = ConnectionsSnapshot {
            connections: vec![row("x", 60, 1), row("a", 88, 200), row("x", 20, 15)],
            ..Default::default()
        };
        let next = ConnectionsSnapshot {
            connections: vec![
                row("x", 31, 17),
                row("a", 9, 201),
                row("new", 800, 700),
                row("x", 22, 10),
            ],
            ..Default::default()
        };
        let mut expected = next.clone();
        expected.measure_rates(&previous.byte_totals());
        for mut snapshot in [next, expected.clone()] {
            if snapshot.rates_sampled {
                snapshot.connections[0].up_speed = 99;
                expected.connections[0].up_speed = 99;
            }
            let mut queue = EventQueue::new(1, 2);
            for data in [previous.clone(), snapshot] {
                queue
                    .push(Box::new(BackendEvent::Connections(data)))
                    .unwrap();
            }
            assert_eq!(
                *queue.pop().unwrap(),
                BackendEvent::Connections(expected.clone())
            );
            assert!(queue.is_empty());
        }
    }

    #[test]
    fn repeated_connection_baseline_changes_cannot_grow_the_queue() {
        let mut queue = EventQueue::new(1, 2);
        assert_eq!(queue.push(Box::new(reading(100))), Ok(true));
        assert_eq!(
            queue.push(Box::new(BackendEvent::Settings(Box::default()))),
            Ok(true)
        );
        assert_eq!(
            queue.push(Box::new(reading(200))),
            Err(Box::new(reading(200)))
        );
    }

    #[test]
    fn merged_connections_report_the_last_interval_even_when_idle() {
        for (last, expected) in [(400, 100), (300, 0), (10, 0)] {
            let mut state = AppState::default();
            state.apply_event(reading(100));
            let mut queue = EventQueue::new(1, 4);
            for total in [200, 300, last] {
                assert_eq!(queue.push(Box::new(reading(total))), Ok(true));
            }
            let frame = encode_frame(&IpcMessage::Event {
                event: queue.pop().expect("latest snapshot"),
            })
            .expect("encode");
            assert!(queue.is_empty());
            let IpcMessage::Event { event } = decode_frame(&frame).expect("decode") else {
                panic!("expected connection event");
            };
            state.apply_event(*event);
            assert_eq!(state.connections.connections[0].down_speed, expected);
            state.apply_event(reading(last + 5));
            assert_eq!(state.connections.connections[0].down_speed, 5);
        }
    }
}
