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
    pub fn push(&mut self, event: Box<BackendEvent>) -> Result<bool, Box<BackendEvent>> {
        if self.events.len() >= self.log_limit {
            match delivery(&event) {
                Delivery::Log => return Ok(false),
                Delivery::Snapshot => {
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
