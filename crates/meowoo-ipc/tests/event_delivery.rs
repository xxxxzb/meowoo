#![allow(clippy::unwrap_used)]

use std::io::Write;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::mpsc;
use std::time::Duration;

use meowoo_ipc::delivery::EventQueue;
use meowoo_ipc::{
    IpcMessage, IpcUiSession, WindowControlMessage, connect_ui_session, encode_frame, read_frame,
    write_frame,
};
use meowoo_model::{AppState, AppUpdateStatus, BackendEvent, Page, TrafficSample, UiCommand};

const TIMEOUT: Duration = Duration::from_secs(3);

fn session() -> (UnixStream, IpcUiSession) {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("ui.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream.set_write_timeout(Some(TIMEOUT)).unwrap();
        assert!(matches!(
            read_frame(&mut stream),
            Ok(Some(IpcMessage::Hello { .. }))
        ));
        write_frame(&mut stream, &IpcMessage::welcome(AppState::default())).unwrap();
        stream
    });
    let client = connect_ui_session(&path).unwrap();
    (server.join().unwrap(), client)
}

#[test]
fn reader_callback_panic_still_closes_writer_before_disconnect() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let (mut peer, mut client) = session();
    let sender = client.command_tx.clone();
    let first = AtomicBool::new(true);
    client.on_waker_ready.take().unwrap()(Box::new(move || {
        assert!(!first.swap(false, Ordering::SeqCst), "test waker panic");
    }));
    write_frame(&mut peer, &IpcMessage::event(import_result(1))).unwrap();
    assert_eq!(
        client.event_rx.recv_timeout(TIMEOUT).unwrap(),
        import_result(1)
    );
    assert_eq!(
        client.control_rx.recv_timeout(TIMEOUT).unwrap(),
        WindowControlMessage::Disconnected
    );
    assert!(!client.handle.is_connected());
    assert!(matches!(
        sender.try_send(UiCommand::Quit),
        Err(mpsc::TrySendError::Disconnected(_))
    ));
    peer.set_read_timeout(Some(TIMEOUT)).unwrap();
    assert_eq!(read_frame(&mut peer).unwrap(), None);
    client.disconnect_and_join();
}

#[test]
fn quit_hook_flushes_commands_in_order_before_disconnect() {
    let (mut stream, mut client) = session();
    stream.set_read_timeout(Some(TIMEOUT)).unwrap();
    let sender = client.command_tx.clone();
    sender.send(UiCommand::ToggleSystemProxy).unwrap();
    sender.send(UiCommand::Quit).unwrap();
    client.on_quit_flush.take().unwrap()();
    for cmd in [UiCommand::ToggleSystemProxy, UiCommand::Quit] {
        assert_eq!(
            read_frame(&mut stream).unwrap(),
            Some(IpcMessage::command(cmd))
        );
    }
    assert_eq!(read_frame(&mut stream).unwrap(), None);
    assert_eq!(
        client.control_rx.recv_timeout(TIMEOUT).unwrap(),
        WindowControlMessage::Disconnected
    );
    assert!(matches!(
        sender.try_send(UiCommand::Quit),
        Err(mpsc::TrySendError::Disconnected(_))
    ));
    client.disconnect_and_join();
}

fn import_result(request_id: u64) -> BackendEvent {
    BackendEvent::SubscriptionImportResult {
        request_id,
        result: Ok(format!("sub-{request_id}")),
    }
}

fn traffic(down: u64) -> BackendEvent {
    BackendEvent::Traffic(TrafficSample {
        down,
        ..Default::default()
    })
}

fn pause_with_backlog(stream: &mut UnixStream, client: &IpcUiSession) {
    for _ in 0..1024 {
        write_frame(stream, &IpcMessage::event(BackendEvent::LogsBatch(vec![]))).unwrap();
    }
    for event in [import_result(1), traffic(10), import_result(2), traffic(20)] {
        write_frame(stream, &IpcMessage::event(event)).unwrap();
    }
    write_frame(stream, &IpcMessage::OpenMainWindow { page: None }).unwrap();
    assert_eq!(
        client.control_rx.recv_timeout(TIMEOUT).unwrap(),
        WindowControlMessage::OpenMainWindow { page: None }
    );
}

#[test]
fn paused_window_retains_import_result_after_256_log_batches() {
    let (mut stream, mut client) = session();
    let (wake, woke) = mpsc::channel();
    client.on_waker_ready.take().unwrap()(Box::new(move || {
        let _ = wake.send(());
    }));
    for _ in 0..256 {
        write_frame(
            &mut stream,
            &IpcMessage::event(BackendEvent::LogsBatch(vec![])),
        )
        .unwrap();
        woke.recv_timeout(TIMEOUT).unwrap();
    }
    write_frame(&mut stream, &IpcMessage::event(import_result(42))).unwrap();
    woke.recv_timeout(TIMEOUT).unwrap();

    let page = Some(Page::Proxies);
    write_frame(&mut stream, &IpcMessage::OpenMainWindow { page }).unwrap();
    assert_eq!(
        client.control_rx.recv_timeout(TIMEOUT).unwrap(),
        WindowControlMessage::OpenMainWindow { page }
    );
    let results: Vec<_> = client
        .event_rx
        .try_iter()
        .filter(|event| !matches!(event, BackendEvent::LogsBatch(_)))
        .collect();
    assert_eq!(results, [import_result(42)]);
    client.disconnect_and_join();
}

#[test]
fn backlog_recovers_in_order_while_the_next_frame_is_incomplete() {
    let (mut stream, client) = session();
    pause_with_backlog(&mut stream, &client);
    let next = encode_frame(&IpcMessage::event(import_result(3))).unwrap();
    stream.write_all(&next[..2]).unwrap();
    let mut received = Vec::new();
    while received.len() < 3 {
        let event = client.event_rx.recv_timeout(TIMEOUT).unwrap();
        if !matches!(event, BackendEvent::LogsBatch(_)) {
            received.push(event);
        }
    }
    assert_eq!(received, [import_result(1), import_result(2), traffic(20)]);
    stream.write_all(&next[2..]).unwrap();
    assert_eq!(
        client.event_rx.recv_timeout(TIMEOUT).unwrap(),
        import_result(3)
    );
    client.disconnect_and_join();
}

#[test]
fn shutdown_and_disconnected_share_one_wake_after_writer_closes() {
    let (mut stream, mut client) = session();
    let (tx, rx) = mpsc::channel();
    let handle = client.handle.clone();
    client.on_waker_ready.take().unwrap()(Box::new(move || {
        tx.send(handle.is_connected()).unwrap();
    }));
    write_frame(&mut stream, &IpcMessage::Shutdown { reason: None }).unwrap();
    assert!(!rx.recv_timeout(TIMEOUT).unwrap());
    assert_eq!(
        client.control_rx.try_recv().unwrap(),
        WindowControlMessage::Shutdown { reason: None }
    );
    assert_eq!(
        client.control_rx.try_recv().unwrap(),
        WindowControlMessage::Disconnected
    );
    assert!(matches!(
        client.command_tx.try_send(UiCommand::Quit),
        Err(mpsc::TrySendError::Disconnected(_))
    ));
    client.disconnect_and_join();
    assert_eq!(rx.try_iter().count(), 0);
}

#[test]
fn shutdown_and_disconnect_bypass_a_paused_event_receiver() {
    let (mut stream, mut client) = session();
    pause_with_backlog(&mut stream, &client);
    write_frame(&mut stream, &IpcMessage::Shutdown { reason: None }).unwrap();
    assert_eq!(
        client.control_rx.recv_timeout(TIMEOUT).unwrap(),
        WindowControlMessage::Shutdown { reason: None }
    );
    assert_eq!(
        client.control_rx.recv_timeout(TIMEOUT).unwrap(),
        WindowControlMessage::Disconnected
    );
    assert!(!client.handle.is_connected());
    client.take_threads().disconnect_and_join();
}

#[test]
fn reliable_overload_disconnects_instead_of_continuing_with_a_gap() {
    let (mut stream, client) = session();
    for id in 0..1024 {
        if write_frame(&mut stream, &IpcMessage::event(import_result(id))).is_err() {
            break;
        }
    }
    assert_eq!(
        client.control_rx.recv_timeout(TIMEOUT).unwrap(),
        WindowControlMessage::Disconnected
    );
    let save = UiCommand::SaveUsagePreferences {
        request_id: 777,
        subscription_id: "first".into(),
        preferences: None,
    };
    assert!(matches!(
        client.command_tx.try_send(save),
        Err(mpsc::TrySendError::Disconnected(_))
    ));
    assert!(!client.handle.is_connected());
    client.disconnect_and_join();
}

#[test]
fn disconnect_reaches_channels_that_outlive_the_session_handle() {
    let (stream, client) = session();
    let command_tx = client.command_tx.clone();
    let controls = client.control_rx;
    drop(client.handle);
    drop(stream);
    assert_eq!(
        controls.recv_timeout(TIMEOUT).unwrap(),
        WindowControlMessage::Disconnected
    );
    assert!(matches!(
        command_tx.try_send(UiCommand::Quit),
        Err(mpsc::TrySendError::Disconnected(_))
    ));
}

#[test]
fn reliable_events_reclaim_log_slots_without_coalescing_update_transitions() {
    let mut queue = EventQueue::new(2, 4);
    let progress = |received_bytes| {
        BackendEvent::AppUpdateStatus(AppUpdateStatus::Downloading {
            version: "1.0.1".into(),
            received_bytes,
            total_bytes: 100,
        })
    };
    let checking = BackendEvent::AppUpdateStatus(AppUpdateStatus::Checking { manual: true });
    for _ in 0..256 {
        queue
            .push(Box::new(BackendEvent::LogsBatch(vec![])))
            .unwrap();
    }
    for event in [
        checking.clone(),
        progress(10),
        import_result(1),
        progress(20),
        import_result(2),
    ] {
        assert!(queue.push(Box::new(event)).unwrap());
    }
    assert_eq!(
        queue.push(Box::new(import_result(3))),
        Err(Box::new(import_result(3)))
    );
    let events: Vec<_> = std::iter::from_fn(|| queue.pop().map(|event| *event)).collect();
    assert_eq!(
        events,
        [checking, import_result(1), progress(20), import_result(2)]
    );
}

#[test]
fn local_disconnect_joins_while_receiver_is_alive_and_full() {
    let (mut stream, mut client) = session();
    pause_with_backlog(&mut stream, &client);
    let threads = client.take_threads();
    let (done, joined) = mpsc::channel();
    let joiner = std::thread::spawn(move || {
        threads.disconnect_and_join();
        done.send(()).unwrap();
    });
    joined.recv_timeout(TIMEOUT).unwrap();
    assert_eq!(
        client.control_rx.recv_timeout(TIMEOUT).unwrap(),
        WindowControlMessage::Disconnected
    );
    joiner.join().unwrap();
}
