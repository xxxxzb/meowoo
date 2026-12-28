//! Coalescing two received connection snapshots on a saturated IPC queue.
use meowoo_ipc::delivery::EventQueue;
use meowoo_model::{BackendEvent, ConnectionEntry, ConnectionsSnapshot};
use std::hint::black_box;
use std::time::{Duration, Instant};

fn batch(epoch: u64) -> Box<BackendEvent> {
    let connections = (0..4096u64)
        .map(|i| ConnectionEntry {
            id: format!("{:016x}-client", i.wrapping_mul(0x9e3779b97f4a7c15)),
            upload: epoch * 1000 + i,
            download: epoch * 2000 + 37 * i,
            ..Default::default()
        })
        .collect();
    Box::new(BackendEvent::Connections(ConnectionsSnapshot {
        connections,
        ..Default::default()
    }))
}

fn main() {
    let dump = std::env::args().any(|arg| arg == "--dump");
    let mut elapsed = Duration::ZERO;
    for i in 0..103 {
        let mut q = EventQueue::new(1, 2);
        assert_eq!(q.push(batch(i)), Ok(true));
        let next = batch(i + 1);
        let start = Instant::now();
        let result = black_box(q.push(black_box(next)));
        let duration = start.elapsed();
        assert_eq!(result, Ok(true));
        let latest = q.pop();
        assert!(q.is_empty());
        if dump {
            println!("{latest:?}");
            return;
        }
        black_box(latest);
        if i >= 3 {
            elapsed += duration
        }
    }
    println!("queue {}", elapsed.as_nanos() / 100);
}
