use std::sync::{Arc, Condvar, Mutex};

use meowoo_ipc::delivery::EventQueue;
use meowoo_model::BackendEvent;
use tokio::sync::mpsc;

struct Shared {
    queue: Mutex<EventQueue>,
    room: Condvar,
}

pub struct EventSender {
    shared: Arc<Shared>,
    ready: mpsc::Sender<()>,
}

pub struct EventReceiver {
    shared: Arc<Shared>,
    ready: mpsc::Receiver<()>,
}

pub fn channel(capacity: usize) -> (EventSender, EventReceiver) {
    let shared = Arc::new(Shared {
        queue: Mutex::new(EventQueue::new(capacity / 2, capacity)),
        room: Condvar::new(),
    });
    let (tx, rx) = mpsc::channel(1);
    (
        EventSender {
            shared: Arc::clone(&shared),
            ready: tx,
        },
        EventReceiver { shared, ready: rx },
    )
}

impl EventSender {
    pub fn try_send(&self, event: BackendEvent) -> Result<bool, Box<BackendEvent>> {
        self.enqueue(event, false)
    }

    /// Only the dedicated resident pump can apply backpressure to producers.
    pub fn send(&self, event: BackendEvent) -> bool {
        self.enqueue(event, true).unwrap_or(false)
    }

    fn enqueue(&self, event: BackendEvent, wait: bool) -> Result<bool, Box<BackendEvent>> {
        let mut queue = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
        let mut event = Box::new(event);
        while !self.ready.is_closed() {
            let empty = queue.is_empty();
            match queue.push(event) {
                Ok(accepted) => {
                    drop(queue);
                    if empty && accepted {
                        let _ = self.ready.try_send(());
                    }
                    return Ok(accepted);
                }
                Err(full) if wait => {
                    event = full;
                    queue = self
                        .shared
                        .room
                        .wait(queue)
                        .unwrap_or_else(|e| e.into_inner());
                }
                Err(full) => return Err(full),
            }
        }
        Ok(false)
    }
}

impl EventReceiver {
    fn pop(&self) -> Option<BackendEvent> {
        let event = self
            .shared
            .queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop()?;
        self.shared.room.notify_one();
        Some(*event)
    }

    pub fn blocking_recv(&mut self) -> Option<BackendEvent> {
        loop {
            if let Some(event) = self.pop() {
                return Some(event);
            }
            self.ready.blocking_recv()?;
        }
    }

    pub(super) async fn recv(&mut self) -> Option<BackendEvent> {
        loop {
            if let Some(event) = self.pop() {
                return Some(event);
            }
            self.ready.recv().await?;
        }
    }
}

impl Drop for EventReceiver {
    fn drop(&mut self) {
        let _guard = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
        self.ready.close();
        self.shared.room.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use super::{BackendEvent, channel};

    #[test]
    fn stalled_reliable_producer_resumes_on_drain_or_receiver_drop() {
        for close in [false, true] {
            let (tx, mut rx) = channel(1);
            assert!(tx.send(BackendEvent::ExitChecking(1)));
            let (done, result) = mpsc::channel();
            let writer = std::thread::spawn(move || {
                done.send(tx.send(BackendEvent::ExitChecking(2))).unwrap();
            });
            assert_eq!(
                result.recv_timeout(Duration::from_millis(30)),
                Err(mpsc::RecvTimeoutError::Timeout)
            );
            if close {
                drop(rx);
            } else {
                assert_eq!(rx.blocking_recv(), Some(BackendEvent::ExitChecking(1)));
                assert_eq!(rx.blocking_recv(), Some(BackendEvent::ExitChecking(2)));
                assert_eq!(rx.blocking_recv(), None);
            }
            assert_eq!(result.recv_timeout(Duration::from_secs(2)).unwrap(), !close);
            writer.join().unwrap();
        }
    }
}
