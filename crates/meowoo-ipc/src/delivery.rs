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
                        if !next.rates_sampled {
                            next.measure_rates(&previous.byte_totals());
                        }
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
            self.events.retain(|old| {
                discriminant(&**old) != discriminant(event) || delivery(old) != Delivery::Snapshot
            });
        }
        true
    }

    pub fn pop(&mut self) -> Option<Box<BackendEvent>> {
        self.events.pop_front()
    }

    pub(crate) fn restore_front(&mut self, event: BackendEvent) {
        self.events.push_front(Box::new(event));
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
