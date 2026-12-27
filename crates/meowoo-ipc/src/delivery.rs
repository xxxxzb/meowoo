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
                Delivery::Snapshot => {
                    if let BackendEvent::Connections(next) = &mut *event
                        && !next.rates_sampled
                        && let Some(previous) =
                            self.events.iter().rev().find_map(|old| match &**old {
                                BackendEvent::Connections(snapshot) => Some(snapshot),
                                _ => None,
                            })
                    {
                        next.measure_rates(&previous.byte_totals());
                    }
                    // Append the newest sample after any intervening results.
                    self.events.retain(|old| {
                        discriminant(&**old) != discriminant(&*event)
                            || delivery(old) != Delivery::Snapshot
                    });
                }
                Delivery::Reliable if self.events.len() >= self.capacity => {
                    let Some(index) = self
                        .events
                        .iter()
                        .position(|e| delivery(e) == Delivery::Log)
                    else {
                        return Err(event);
                    };
                    self.events.remove(index);
                }
                Delivery::Reliable => {}
            }
        }
        self.events.push_back(event);
        Ok(true)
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

    #[test]
    fn merged_connections_report_the_last_interval_even_when_idle() {
        let reading = |download| {
            BackendEvent::Connections(ConnectionsSnapshot {
                connections: vec![ConnectionEntry {
                    id: "one".into(),
                    download,
                    ..Default::default()
                }],
                ..Default::default()
            })
        };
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
