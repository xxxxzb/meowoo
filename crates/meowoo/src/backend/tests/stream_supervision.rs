use super::*;

#[tokio::test]
async fn stream_supervisor_converges_three_visibility_states_and_reconciles_restarts_and_log_level()
{
    use meowoo_model::LogLevel;

    let server = MockControlWsServer::spawn().await;
    let client = CoreClient::new(
        ControlEndpoint::Tcp(server.addr),
        Some("test-secret".into()),
    );
    let (emit, ev_rx) = test_emitter();
    let mut streams = StreamSupervisor::new();

    let t_bg = streams.update(
        StreamChange::Visibility(UiVisibility {
            main_visible: false,
            popover_visible: false,
        }),
        Some(&client),
        LogLevel::Info,
        &emit,
    );
    assert!(!t_bg.main_became_visible);
    assert!(!t_bg.popover_became_visible_alone);
    assert_eq!(streams.active_profile(), StreamProfile::Hibernate);
    server.wait_for_routes(&[]).await;

    let t_pop = streams.update(
        StreamChange::Visibility(UiVisibility {
            main_visible: false,
            popover_visible: true,
        }),
        Some(&client),
        LogLevel::Info,
        &emit,
    );
    assert!(!t_pop.main_became_visible);
    assert!(t_pop.popover_became_visible_alone);
    assert_eq!(streams.active_profile(), StreamProfile::TrafficOnly);
    server.wait_for_routes(&[("/traffic", 1)]).await;

    let dl = tokio::time::Instant::now() + Duration::from_secs(2);
    let mut saw_traffic = false;
    while tokio::time::Instant::now() < dl {
        if let Ok(BackendEvent::Traffic(s)) = ev_rx.try_recv()
            && s.up == 123
            && s.down == 456
        {
            saw_traffic = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        saw_traffic,
        "popover-only profile must deliver /traffic frames"
    );

    streams.update(
        StreamChange::Reconcile,
        Some(&client),
        LogLevel::Warning,
        &emit,
    );
    tokio::time::sleep(Duration::from_millis(60)).await;
    server.wait_for_routes(&[("/traffic", 1)]).await;

    streams.update(
        StreamChange::Reconnect,
        Some(&client),
        LogLevel::Warning,
        &emit,
    );
    server.wait_for_routes(&[("/traffic", 1)]).await;

    let t_main = streams.update(
        StreamChange::Visibility(UiVisibility {
            main_visible: true,
            popover_visible: false,
        }),
        Some(&client),
        LogLevel::Info,
        &emit,
    );
    assert!(t_main.main_became_visible);
    assert!(!t_main.popover_became_visible_alone);
    assert_eq!(streams.active_profile(), StreamProfile::Full);
    server
        .wait_for_routes(&[
            ("/traffic", 1),
            ("/memory", 1),
            ("/connections", 1),
            ("/logs", 1),
        ])
        .await;

    streams.update(
        StreamChange::Reconcile,
        Some(&client),
        LogLevel::Debug,
        &emit,
    );
    server
        .wait_for_path("/logs?level=debug&format=structured")
        .await;
    server
        .wait_for_routes(&[
            ("/traffic", 1),
            ("/memory", 1),
            ("/connections", 1),
            ("/logs", 1),
        ])
        .await;

    streams.update(
        StreamChange::Visibility(UiVisibility {
            main_visible: false,
            popover_visible: false,
        }),
        Some(&client),
        LogLevel::Debug,
        &emit,
    );
    assert_eq!(streams.active_profile(), StreamProfile::Hibernate);
    server.wait_for_routes(&[]).await;

    streams.update(
        StreamChange::Reconnect,
        Some(&client),
        LogLevel::Debug,
        &emit,
    );
    tokio::time::sleep(Duration::from_millis(60)).await;
    server.wait_for_routes(&[]).await;

    server.shutdown().await;
}

#[tokio::test]
async fn stream_pump_never_busy_waits_when_receivers_are_disabled_or_closed() {
    let (emit, ev_rx) = test_emitter();

    let (traffic_tx, traffic_rx) = async_mpsc::channel(4);
    let cancel_a = CancellationToken::new();
    let sink_a = Arc::new(AtomicU64::new(0));
    let ready_a = Arc::new(Notify::new());
    let handle_a = tokio::spawn(run_stream_pump(
        cancel_a.clone(),
        StreamReceivers {
            traffic: Some(traffic_rx),
            memory: None,
            connections: None,
            logs: None,
        },
        Arc::clone(&sink_a),
        Arc::clone(&ready_a),
        Arc::clone(&emit),
    ));
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(
        !handle_a.is_finished(),
        "pump must remain alive while traffic_rx is open"
    );
    traffic_tx
        .send(meowoo_model::TrafficSample {
            up: 11,
            down: 22,
            ..meowoo_model::TrafficSample::default()
        })
        .await
        .expect("send traffic");
    let dl = tokio::time::Instant::now() + Duration::from_secs(1);
    let mut delivered = false;
    while tokio::time::Instant::now() < dl {
        if let Ok(BackendEvent::Traffic(s)) = ev_rx.try_recv()
            && s.up == 11
            && s.down == 22
        {
            delivered = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(delivered, "expected traffic sample from pump");
    cancel_a.cancel();
    tokio::time::timeout(Duration::from_secs(1), handle_a)
        .await
        .expect("pump cancel timeout")
        .expect("pump panic");

    let (traffic_tx2, traffic_rx2) = async_mpsc::channel(4);
    let (mem_tx2, mem_rx2) = async_mpsc::channel(4);
    let cancel_b = CancellationToken::new();
    let sink_b = Arc::new(AtomicU64::new(0));
    let ready_b = Arc::new(Notify::new());
    let handle_b = tokio::spawn(run_stream_pump(
        cancel_b,
        StreamReceivers {
            traffic: Some(traffic_rx2),
            memory: Some(mem_rx2),
            connections: None,
            logs: None,
        },
        Arc::clone(&sink_b),
        Arc::clone(&ready_b),
        Arc::clone(&emit),
    ));

    drop(traffic_tx2);
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(
        !handle_b.is_finished(),
        "pump must stay alive while memory_rx is open"
    );
    mem_tx2
        .send(meowoo_model::MemorySample {
            inuse: 8192,
            oslimit: 0,
        })
        .await
        .expect("send memory");
    let dl = tokio::time::Instant::now() + Duration::from_secs(1);
    while tokio::time::Instant::now() < dl && sink_b.load(Ordering::Relaxed) != 8192 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(sink_b.load(Ordering::Relaxed), 8192);

    drop(mem_tx2);
    tokio::time::timeout(Duration::from_secs(1), handle_b)
        .await
        .expect("pump must exit promptly once all receivers close")
        .expect("pump panic");
}

#[tokio::test]
async fn stream_supervisor_keeps_traffic_stream_when_hidden_and_taking_over_and_hibernates_otherwise()
 {
    use std::collections::BTreeMap;

    use base64::Engine as _;
    use meowoo_model::LogLevel;
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock ws server");
    let addr = listener.local_addr().expect("mock ws local addr");
    let active_by_route: Arc<Mutex<BTreeMap<String, usize>>> =
        Arc::new(Mutex::new(BTreeMap::new()));
    let server_cancel = CancellationToken::new();

    let srv_active = Arc::clone(&active_by_route);
    let srv_cancel = server_cancel.clone();
    let server = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = srv_cancel.cancelled() => break,
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { continue };
                    let active = Arc::clone(&srv_active);
                    let conn_cancel = srv_cancel.clone();
                    tokio::spawn(async move {
                        let (r, mut w) = stream.into_split();
                        let mut reader = BufReader::new(r);
                        let mut request_line = String::new();
                        if reader.read_line(&mut request_line).await.unwrap_or(0) == 0 {
                            return;
                        }
                        let route = request_line
                            .split_whitespace()
                            .nth(1)
                            .unwrap_or("/")
                            .split('?')
                            .next()
                            .unwrap_or("/")
                            .to_string();
                        let mut ws_key = String::new();
                        loop {
                            let mut hdr = String::new();
                            if reader.read_line(&mut hdr).await.unwrap_or(0) == 0 {
                                break;
                            }
                            let trimmed = hdr.trim();
                            if trimmed.is_empty() {
                                break;
                            }
                            if let Some((k, v)) = trimmed.split_once(':')
                                && k.eq_ignore_ascii_case("sec-websocket-key")
                            {
                                ws_key = v.trim().to_string();
                            }
                        }
                        if ws_key.is_empty() {
                            return;
                        }
                        let accept_input = format!("{ws_key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
                        let accept = base64::engine::general_purpose::STANDARD
                            .encode(sha1_digest(accept_input.as_bytes()));
                        let response = format!(
                            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                        );
                        if w.write_all(response.as_bytes()).await.is_err() {
                            return;
                        }
                        {
                            let mut map = active.lock().expect("lock active");
                            *map.entry(route.clone()).or_insert(0) += 1;
                        }
                        if route == "/traffic" {
                            let _ = w.write_all(&ws_text_frame(br#"{"up":2048,"down":8192}"#)).await;
                            let _ = w.flush().await;
                        }
                        let mut drain = [0u8; 64];
                        loop {
                            tokio::select! {
                                _ = conn_cancel.cancelled() => break,
                                res = reader.read(&mut drain) => {
                                    if matches!(res, Ok(0) | Err(_)) {
                                        break;
                                    }
                                }
                            }
                        }
                        let mut map = active.lock().expect("lock active");
                        if let Some(count) = map.get_mut(&route) {
                            *count = count.saturating_sub(1);
                            if *count == 0 {
                                map.remove(&route);
                            }
                        }
                    });
                }
            }
        }
    });

    async fn wait_routes(active: &Arc<Mutex<BTreeMap<String, usize>>>, expected: &[(&str, usize)]) {
        let target: BTreeMap<String, usize> = expected
            .iter()
            .filter(|(_, c)| *c > 0)
            .map(|(k, c)| ((*k).to_string(), *c))
            .collect();
        let dl = tokio::time::Instant::now() + Duration::from_secs(4);
        while tokio::time::Instant::now() < dl {
            if *active.lock().expect("lock active") == target {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!(
            "timed out waiting for routes {target:?}, actual={:?}",
            *active.lock().expect("lock active")
        );
    }

    let client = CoreClient::new(ControlEndpoint::Tcp(addr), Some("secret".into()));
    let (emit, ev_rx) = test_emitter();
    let mut streams = StreamSupervisor::new();

    streams.update(
        StreamChange::Visibility(UiVisibility {
            main_visible: false,
            popover_visible: false,
        }),
        Some(&client),
        LogLevel::Info,
        &emit,
    );
    assert_eq!(streams.active_profile(), StreamProfile::Hibernate);
    wait_routes(&active_by_route, &[]).await;

    streams.update(
        StreamChange::Takeover(true),
        Some(&client),
        LogLevel::Info,
        &emit,
    );
    assert_eq!(streams.active_profile(), StreamProfile::TrafficOnly);
    wait_routes(&active_by_route, &[("/traffic", 1)]).await;

    let dl = tokio::time::Instant::now() + Duration::from_secs(2);
    let mut saw_frame = false;
    while tokio::time::Instant::now() < dl {
        if let Ok(BackendEvent::Traffic(s)) = ev_rx.try_recv()
            && s.up == 2048
            && s.down == 8192
        {
            saw_frame = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert!(saw_frame, "hidden takeover must deliver /traffic samples");

    streams.update(
        StreamChange::Visibility(UiVisibility {
            main_visible: true,
            popover_visible: false,
        }),
        Some(&client),
        LogLevel::Info,
        &emit,
    );
    wait_routes(
        &active_by_route,
        &[
            ("/traffic", 1),
            ("/memory", 1),
            ("/connections", 1),
            ("/logs", 1),
        ],
    )
    .await;
    streams.update(
        StreamChange::Visibility(UiVisibility {
            main_visible: false,
            popover_visible: false,
        }),
        Some(&client),
        LogLevel::Info,
        &emit,
    );
    assert_eq!(streams.active_profile(), StreamProfile::TrafficOnly);
    wait_routes(&active_by_route, &[("/traffic", 1)]).await;

    streams.update(
        StreamChange::Takeover(false),
        Some(&client),
        LogLevel::Info,
        &emit,
    );
    assert_eq!(streams.active_profile(), StreamProfile::Hibernate);
    wait_routes(&active_by_route, &[]).await;

    server_cancel.cancel();
    let _ = server.await;
}

#[tokio::test]
async fn closing_log_stream_drains_one_partial_batch_but_cancellation_wins_over_queued_frames() {
    for cancelled in [false, true] {
        let (emit, events) = test_emitter();
        let (logs, rx) = async_mpsc::channel(33);
        for id in 0..33 {
            logs.try_send(LogEntry {
                id,
                ..Default::default()
            })
            .unwrap();
        }
        drop(logs);
        let token = CancellationToken::new();
        if cancelled {
            token.cancel();
        }
        let pump = run_stream_pump(
            token,
            StreamReceivers {
                logs: Some(rx),
                ..Default::default()
            },
            Arc::default(),
            Arc::default(),
            emit,
        );
        tokio::time::timeout(Duration::from_secs(1), pump)
            .await
            .unwrap();
        if !cancelled {
            for ids in [0..32, 32..33] {
                let BackendEvent::LogsBatch(batch) = events.try_recv().unwrap() else {
                    panic!("expected a log batch");
                };
                assert!(batch.iter().map(|entry| entry.id).eq(ids));
            }
        }
        assert!(events.try_recv().is_err());
    }
}

#[tokio::test]
async fn losing_a_client_stops_polling_without_cancelling_probes_until_reconnect() {
    let mut streams = StreamSupervisor::new();
    let (emit, _events) = test_emitter();
    let exit = streams.begin_exit_probe();
    let site = streams.begin_site_probe();
    streams.snapshots.spawn(std::future::pending());
    streams.update(StreamChange::Reconcile, None, Default::default(), &emit);
    assert!(streams.snapshots.is_empty());
    assert_eq!(streams.active_profile(), StreamProfile::Hibernate);
    assert!(!exit.is_cancelled() && !site.is_cancelled());
    streams.update(StreamChange::Reconnect, None, Default::default(), &emit);
    assert!(exit.is_cancelled() && site.is_cancelled());
}

#[test]
fn visibility_coalescing_keeps_the_first_position_and_never_crosses_quit() {
    let commands = [
        UiCommand::SetUiVisibility {
            main_visible: true,
            popover_visible: false,
        },
        UiCommand::SetUiVisibility {
            main_visible: false,
            popover_visible: true,
        },
        UiCommand::SetIpv6(true),
        UiCommand::Quit,
    ];
    for mut sequence in 0..4_usize.pow(6) {
        let batch: Vec<_> = (0..6)
            .map(|_| {
                let command = commands[sequence % commands.len()].clone();
                sequence /= commands.len();
                command
            })
            .collect();
        let mut expected = Vec::new();
        let mut first = None;
        let mut stopped = false;
        for cmd in &batch {
            stopped |= matches!(cmd, UiCommand::Quit);
            if !stopped && matches!(cmd, UiCommand::SetUiVisibility { .. }) {
                if let Some(index) = first {
                    expected[index] = cmd.clone();
                    continue;
                }
                first = Some(expected.len());
            }
            expected.push(cmd.clone());
        }
        let buffer = batch.as_ptr();
        let actual = coalesce_visibility_commands(batch);
        assert_eq!(actual.as_ptr(), buffer);
        assert_eq!(actual, expected);
    }
}
