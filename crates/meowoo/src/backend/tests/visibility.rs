use super::*;

#[test]
fn process_memory_sampler_handles_stopped_dead_pid_os_priority_and_channel_dedup() {
    let stopped = sample_process_memory(false, Some(std::process::id()), Some(12_345_678));
    assert!(
        stopped.client_bytes.is_some_and(|b| b >= 256 * 1024),
        "client memory should remain live even while core is stopped: {stopped:?}"
    );
    assert_eq!(
        stopped.core_bytes, None,
        "core memory must be None when core is not running"
    );

    // Live owned PID must prefer OS `phys_footprint` over `/memory` WS fallback.
    let huge_fake_ws_rss = 999_999_999u64;
    let os_priority = sample_process_memory(true, Some(std::process::id()), Some(huge_fake_ws_rss));
    assert!(
        os_priority
            .core_bytes
            .is_some_and(|b| b != huge_fake_ws_rss && b >= 256 * 1024),
        "live PID must prefer OS phys_footprint over WS RSS fallback: {os_priority:?}"
    );

    // Exited/dead managed PID must NEVER fall back to stale WS RSS and poison peak memory.
    #[cfg(unix)]
    {
        let mut child = std::process::Command::new("/usr/bin/true")
            .spawn()
            .expect("spawn /usr/bin/true");
        let dead_pid = child.id();
        let _ = child.wait();
        let dead = sample_process_memory(true, Some(dead_pid), Some(huge_fake_ws_rss));
        assert_eq!(
            dead.core_bytes, None,
            "exited child pid {dead_pid} must return None instead of falling back to stale WS RSS"
        );
    }

    // Only when no local PID is known (e.g. privileged helper) or permission denied does WS fallback apply.
    let fallback = sample_process_memory(true, None, Some(12_345_678));
    assert_eq!(fallback.core_bytes, Some(12_345_678));

    let no_fallback = sample_process_memory(true, None, Some(0));
    assert_eq!(no_fallback.core_bytes, None);

    // Deduplication suppresses identical frames and does NOT advance `last_emitted` on channel drop.
    let (tx, rx) = mpsc::sync_channel::<BackendEvent>(1);
    let emit = Emitter {
        tx: tx.into(),
        waker: Some(Default::default()),
    };
    let mut last = None;
    assert!(emit_memory_if_changed(&mut last, stopped, &emit));
    assert!(
        !emit_memory_if_changed(&mut last, stopped, &emit),
        "identical memory snapshot must not trigger redundant UI redraws"
    );
    // Channel is now full (cap = 1); a changed snapshot must fail send WITHOUT caching `last`.
    assert!(
        !emit_memory_if_changed(&mut last, fallback, &emit),
        "full channel must not mark unsent snapshot as emitted"
    );
    assert_eq!(last, Some(stopped));
    let _ = rx.try_recv();
    assert!(emit_memory_if_changed(&mut last, fallback, &emit));
    assert_eq!(last, Some(fallback));
}

#[tokio::test]
async fn cancellation_priority_and_superseded_probe_results_are_distinct() {
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert_eq!(cancel_first(&cancelled, async { 1 }).await, None);

    let shutdown = CancellationToken::new();
    let complete = async {
        shutdown.cancel();
        2
    };
    assert_eq!(cancel_first(&shutdown, complete).await, Some(2));

    let probe = CancellationToken::new();
    let superseded = async {
        probe.cancel();
        3
    };
    assert_eq!(while_current(&probe, superseded).await, None);
}

#[test]
fn coalesce_visibility_commands_collapses_rapid_transitions_and_respects_quit() {
    let open = UiCommand::SetUiVisibility {
        main_visible: true,
        popover_visible: false,
    };
    let popover = UiCommand::SetUiVisibility {
        main_visible: false,
        popover_visible: true,
    };
    let close = UiCommand::SetUiVisibility {
        main_visible: false,
        popover_visible: false,
    };

    let batch = vec![
        UiCommand::ReloadConfig,
        open.clone(),
        UiCommand::SetIpv6(true),
        close.clone(),
        UiCommand::Quit,
        open.clone(),
        close.clone(),
    ];
    let buffer = batch.as_ptr();
    let coalesced = coalesce_visibility_commands(batch);
    assert_eq!(coalesced.as_ptr(), buffer);
    assert_eq!(
        coalesced,
        [
            UiCommand::ReloadConfig,
            close.clone(),
            UiCommand::SetIpv6(true),
            UiCommand::Quit,
            open.clone(),
            close.clone()
        ]
    );
    assert_eq!(
        coalesce_visibility_commands(vec![open.clone(), close.clone()]),
        vec![close.clone()]
    );
    assert_eq!(
        coalesce_visibility_commands(vec![
            open.clone(),
            UiCommand::SetAllowLan(true),
            popover,
            close.clone(),
        ]),
        vec![close.clone(), UiCommand::SetAllowLan(true)]
    );
    assert_eq!(
        coalesce_visibility_commands(vec![
            open.clone(),
            close.clone(),
            UiCommand::Quit,
            open.clone(),
        ]),
        vec![close, UiCommand::Quit, open]
    );
    assert_eq!(
        coalesce_visibility_commands(vec![UiCommand::ReloadConfig]),
        vec![UiCommand::ReloadConfig]
    );
}

#[tokio::test]
async fn bootstrap_main_visible_state_cancels_mid_flight_without_leaking_or_marking_done() {
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server_cancel = CancellationToken::new();
    let srv_cancel = server_cancel.clone();
    let server = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = srv_cancel.cancelled() => break,
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { continue };
                    let conn_cancel = srv_cancel.clone();
                    tokio::spawn(async move {
                        let (r, mut w) = stream.into_split();
                        let mut reader = BufReader::new(r);
                        let mut req = String::new();
                        if reader.read_line(&mut req).await.unwrap_or(0) == 0 {
                            return;
                        }
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).await.unwrap_or(0) == 0
                                || line.trim().is_empty()
                            {
                                break;
                            }
                        }
                        tokio::select! {
                            _ = conn_cancel.cancelled() => return,
                            _ = tokio::time::sleep(Duration::from_millis(120)) => {}
                        }
                        let body = "{}";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = w.write_all(resp.as_bytes()).await;
                        let _ = w.flush().await;
                    });
                }
            }
        }
    });

    let client = CoreClient::new(ControlEndpoint::Tcp(addr), None);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(64);
    let wake_count = Arc::new(AtomicUsize::new(0));
    let wake_counter = Arc::clone(&wake_count);
    let emit = Arc::new(Emitter {
        tx: ev_tx.into(),
        waker: Some(Arc::new(Mutex::new(Some(Box::new(move || {
            wake_counter.fetch_add(1, Ordering::Relaxed);
        }))))),
    });
    let cancel = CancellationToken::new();
    let done = Arc::new(AtomicBool::new(false));

    let task = tokio::spawn({
        let client = client.clone();
        let emit = Arc::clone(&emit);
        let cancel = cancel.clone();
        let done = Arc::clone(&done);
        async move {
            bootstrap_main_visible_state(&client, &emit, true, cancel, done).await;
        }
    });

    tokio::time::sleep(Duration::from_millis(30)).await;
    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .expect("bootstrap cancel timeout")
        .expect("bootstrap task panic");

    assert!(drain_events(&ev_rx).is_empty());
    assert_eq!(wake_count.load(Ordering::Relaxed), 0);
    assert!(!done.load(Ordering::Acquire));

    server_cancel.cancel();
    let _ = server.await;
}

#[tokio::test]
async fn privileged_helper_reopen_preserves_cached_ws_memory_and_wakes_on_fresh_frame() {
    use base64::Engine as _;
    use meowoo_model::LogLevel;
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio::net::TcpListener;

    if sample_os_process_memory(1) != ProcessMemorySample::PermissionDenied {
        return;
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server_cancel = CancellationToken::new();
    let mem_conn_seq = Arc::new(AtomicUsize::new(0));
    let srv_cancel = server_cancel.clone();
    let srv_seq = Arc::clone(&mem_conn_seq);
    let server = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = srv_cancel.cancelled() => break,
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { continue };
                    let conn_cancel = srv_cancel.clone();
                    let seq_ref = Arc::clone(&srv_seq);
                    tokio::spawn(async move {
                        let (r, mut w) = stream.into_split();
                        let mut reader = BufReader::new(r);
                        let mut req = String::new();
                        if reader.read_line(&mut req).await.unwrap_or(0) == 0 {
                            return;
                        }
                        let route = req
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
                            if reader.read_line(&mut hdr).await.unwrap_or(0) == 0
                                || hdr.trim().is_empty()
                            {
                                break;
                            }
                            if let Some((k, v)) = hdr.trim().split_once(':')
                                && k.eq_ignore_ascii_case("sec-websocket-key")
                            {
                                ws_key = v.trim().to_string();
                            }
                        }
                        if ws_key.is_empty() {
                            return;
                        }
                        let accept = base64::engine::general_purpose::STANDARD.encode(
                            sha1_digest(
                                format!("{ws_key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11")
                                    .as_bytes(),
                            ),
                        );
                        let _ = w
                            .write_all(
                                format!(
                                    "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                                )
                                .as_bytes(),
                            )
                            .await;
                        if route == "/memory" {
                            let n = seq_ref.fetch_add(1, Ordering::Relaxed);
                            tokio::time::sleep(Duration::from_millis(60)).await;
                            let payload = if n == 0 {
                                br#"{"inuse":12345678,"oslimit":0}"#.as_slice()
                            } else {
                                br#"{"inuse":23456789,"oslimit":0}"#.as_slice()
                            };
                            let _ = w.write_all(&ws_text_frame(payload)).await;
                        }
                        let _ = w.flush().await;
                        let mut buf = [0u8; 32];
                        loop {
                            tokio::select! {
                                _ = conn_cancel.cancelled() => break,
                                res = reader.read(&mut buf) => {
                                    if matches!(res, Ok(0) | Err(_)) { break; }
                                }
                            }
                        }
                    });
                }
            }
        }
    });

    let client = CoreClient::new(ControlEndpoint::Tcp(addr), None);
    let (emit, ev_rx) = test_emitter();
    let mut streams = StreamSupervisor::new();

    streams.update(
        StreamChange::Visibility(UiVisibility {
            main_visible: true,
            popover_visible: false,
        }),
        Some(&client),
        LogLevel::Info,
        &emit,
    );
    tokio::time::timeout(Duration::from_secs(2), streams.ws_memory_ready.notified())
        .await
        .expect("first /memory WS frame notification");
    sample_and_emit_memory(true, Some(1), &mut streams, &emit);
    assert_eq!(
        streams.last_emitted_memory.and_then(|m| m.core_bytes),
        Some(12_345_678)
    );

    streams.update(
        StreamChange::Visibility(UiVisibility {
            main_visible: false,
            popover_visible: false,
        }),
        Some(&client),
        LogLevel::Info,
        &emit,
    );
    let _ = drain_events(&ev_rx);

    streams.update(
        StreamChange::Visibility(UiVisibility {
            main_visible: true,
            popover_visible: false,
        }),
        Some(&client),
        LogLevel::Info,
        &emit,
    );
    streams.last_emitted_memory = None;
    sample_and_emit_memory(true, Some(1), &mut streams, &emit);
    assert_eq!(
        streams.last_emitted_memory.and_then(|m| m.core_bytes),
        Some(12_345_678)
    );

    tokio::time::timeout(Duration::from_secs(1), streams.ws_memory_ready.notified())
        .await
        .expect("reconnected /memory WS frame must wake promptly");
    sample_and_emit_memory(true, Some(1), &mut streams, &emit);
    assert_eq!(
        streams.last_emitted_memory.and_then(|m| m.core_bytes),
        Some(23_456_789)
    );

    let emitted: Vec<ProcessMemorySnapshot> = drain_events(&ev_rx)
        .into_iter()
        .filter_map(|ev| match ev {
            BackendEvent::ProcessMemory(m) => Some(m),
            _ => None,
        })
        .collect();
    assert_eq!(emitted.len(), 2);
    assert_eq!(emitted[0].core_bytes, Some(12_345_678));
    assert_eq!(emitted[1].core_bytes, Some(23_456_789));

    streams.disconnect();
    assert_eq!(streams.last_ws_memory_bytes(), None);

    server_cancel.cancel();
    let _ = server.await;
}

#[tokio::test]
async fn root_shutdown_token_cancels_spawned_tasks_so_emitter_channel_closes_promptly() {
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accept_task = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((sock, _)) = listener.accept().await {
            held.push(sock);
        }
    });

    let tmp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(tmp.path().to_path_buf());
    dirs.ensure_layout().unwrap();
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(64);
    let emit = Arc::new(Emitter {
        tx: ev_tx.into(),
        waker: Some(Default::default()),
    });
    let shutdown = CancellationToken::new();
    let (internal_tx, _internal_rx) = async_mpsc::channel(8);
    let mut machine = CoreMachine::new();
    let _ = step_supervision_running(&mut machine, "0.30.0".into(), Some(1), false);
    let mut streams = StreamSupervisor::with_shutdown(shutdown.clone());
    streams.visibility = UiVisibility {
        main_visible: false,
        popover_visible: false,
    };

    let mut rt = BackendRuntime {
        dirs: dirs.clone(),
        store: CoreStore::new(dirs.clone(), None),
        sysproxy_coord: SysproxyCoordinator::new(
            Arc::new(SystemProxyService::new(
                meowoo_platform::InMemorySystemProxy::new(),
            )),
            SystemProxyState::Off,
        ),
        system_hosts_path: dirs.root.join("system-hosts.isolated"),
        system_hosts: SystemHostsSnapshot::default(),
        system_hosts_fingerprint: None,
        keychain: Arc::new(meowoo_platform::InMemoryCredentialStore::default()),
        settings: AppSettings::default(),
        active_port: AppSettings::default().mixed_port,
        mode: OutboundMode::Rule,
        machine,
        managed_core: None,
        pending_core: Default::default(),
        helper: isolated_helper(),
        client: Some(CoreClient::new(ControlEndpoint::Tcp(addr), None)),
        streams,
        accounting: TrafficAccountingRuntime::load(dirs.traffic_ledger_json.clone(), unix_now()),
        delay_test: None,
        backoff_deadline: None,
        internal_tx,
        app_updater: AppUpdateRuntime::new(&dirs, false, false, &emit),
        core_updates: CoreUpdateJobs::default(),
        subscriptions: SubscriptionJobs::default(),
        queries: QueryJobs::default(),
        shutdown: shutdown.clone(),
        emit,
    };

    rt.handle_command(UiCommand::TestGroupDelay {
        subscription_id: None,
        group: "Proxy".into(),
    })
    .await;
    rt.handle_command(UiCommand::RefreshAllRuleProviders).await;
    rt.handle_command(UiCommand::SetUiVisibility {
        main_visible: false,
        popover_visible: true,
    })
    .await;
    tokio::time::sleep(Duration::from_millis(40)).await;

    shutdown.cancel();
    drop(rt);

    let closed = tokio::task::spawn_blocking(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if let Err(mpsc::RecvTimeoutError::Disconnected) =
                ev_rx.recv_timeout(Duration::from_millis(50))
            {
                return true;
            }
        }
        false
    })
    .await
    .unwrap();
    assert!(
        closed,
        "cancelling root shutdown token must promptly release all Arc<Emitter> clones"
    );

    accept_task.abort();
}

#[tokio::test]
async fn opening_and_immediate_close_in_separate_bridge_wakes_stay_hidden() {
    let open = UiCommand::SetUiVisibility {
        main_visible: true,
        popover_visible: false,
    };
    let close = UiCommand::SetUiVisibility {
        main_visible: false,
        popover_visible: false,
    };
    let (tx, mut rx) = async_mpsc::channel(8);
    let (batch, ()) = tokio::join!(biased;
        command_batch(open.clone(), &mut rx, false),
        async {
            tx.try_send(close.clone()).unwrap();
            tx.try_send(UiCommand::ReloadConfig).unwrap();
        },
    );
    assert!(batch.eq([close, UiCommand::ReloadConfig]));
    assert!(command_batch(open.clone(), &mut rx, false).await.eq([open]));
}

#[tokio::test]
async fn startup_bridge_preserves_the_bounded_prefix_and_drains_visibility_after_overflow() {
    for (count, cancelled) in [(127, true), (128, true), (129, false)] {
        let (tx, rx) = async_mpsc::channel(256);
        for id in 0..count {
            tx.try_send(UiCommand::DiscardSubscriptionPreview(id))
                .unwrap();
        }
        tx.try_send(UiCommand::Quit).unwrap();
        tx.try_send(UiCommand::SetUiVisibility {
            main_visible: false,
            popover_visible: true,
        })
        .unwrap();
        let shutdown = CancellationToken::new();
        let mut streams = StreamSupervisor::with_shutdown(shutdown.clone());
        let mut commands = streams.command_bridge(rx);
        assert_eq!(shutdown.is_cancelled(), cancelled);
        assert_eq!(
            streams.visibility,
            UiVisibility {
                main_visible: false,
                popover_visible: true
            }
        );
        for id in 0..count.min(128) {
            assert_eq!(
                commands.try_recv().unwrap(),
                UiCommand::DiscardSubscriptionPreview(id)
            );
        }
        if count < 128 {
            assert_eq!(commands.try_recv().unwrap(), UiCommand::Quit);
        }
        assert!(commands.is_empty());
        if !cancelled {
            tx.try_send(UiCommand::Quit).unwrap();
            assert_eq!(commands.recv().await, Some(UiCommand::Quit));
            assert!(shutdown.is_cancelled());
        }
    }
}

#[test]
fn replacing_a_probe_cancels_only_its_own_request_and_shutdown_reaches_both() {
    let root = CancellationToken::new();
    let mut streams = StreamSupervisor::with_shutdown(root.clone());
    let exit = streams.begin_exit_probe();
    let site = streams.begin_site_probe();
    let next = streams.begin_exit_probe();
    assert!(exit.is_cancelled());
    assert!(!next.is_cancelled() && !site.is_cancelled());
    root.cancel();
    assert!(next.is_cancelled() && site.is_cancelled());
}

#[tokio::test]
async fn offline_exit_refresh_only_completes_the_latest_request() {
    let (_temp, mut rt, events) = validated_runtime();
    rt.client = None;
    rt.handle_command(UiCommand::RefreshExit).await;
    rt.handle_command(UiCommand::RefreshExit).await;
    let BackendEvent::ExitChecking(first) = events.try_recv().unwrap() else {
        panic!("missing first request");
    };
    let BackendEvent::ExitChecking(second) = events.try_recv().unwrap() else {
        panic!("missing replacement request");
    };
    assert_ne!(first, second);
    let _keep_probe = rt.streams.exit_probe.take();
    drop(rt);
    let results = tokio::task::spawn_blocking(move || events.into_iter().collect::<Vec<_>>());
    let results = tokio::time::timeout(Duration::from_secs(2), results)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(results.as_slice(), [BackendEvent::ExitIp {
        request, ip: None, location: None, country: None, ..
    }] if *request == second));
}

#[tokio::test]
async fn startup_bridge_keeps_a_full_queue_and_the_backlog_in_order() {
    let (tx, rx) = async_mpsc::channel(128);
    for id in 0..128 {
        tx.try_send(UiCommand::DiscardSubscriptionPreview(id))
            .unwrap();
    }
    let mut streams = StreamSupervisor::new();
    let mut commands = streams.command_bridge(rx);
    let send = async move {
        for id in 128..513 {
            tx.send(UiCommand::DiscardSubscriptionPreview(id))
                .await
                .unwrap();
        }
    };
    let receive = async {
        for id in 0..513 {
            assert_eq!(
                commands.recv().await,
                Some(UiCommand::DiscardSubscriptionPreview(id))
            );
        }
        assert_eq!(commands.recv().await, None);
    };
    tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(send, receive)
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn command_bridge_releases_an_idle_input_when_the_actor_exits() {
    let (tx, rx) = async_mpsc::channel(1);
    let mut streams = StreamSupervisor::new();
    let commands = streams.command_bridge(rx);
    tokio::task::yield_now().await;
    drop(commands);
    tokio::time::timeout(Duration::from_secs(1), tx.closed())
        .await
        .unwrap();
    assert!(tx.try_send(UiCommand::ReloadConfig).is_err());
}

#[tokio::test]
async fn command_bridge_cancels_before_a_blocked_quit_and_preserves_fifo() {
    let shutdown = CancellationToken::new();
    let mut streams = StreamSupervisor::with_shutdown(shutdown.clone());
    let (tx, rx) = async_mpsc::channel(1);
    let mut commands = streams.command_bridge(rx);
    tokio::time::timeout(Duration::from_secs(2), async {
        for id in 0..128 {
            tx.send(UiCommand::DiscardSubscriptionPreview(id))
                .await
                .unwrap();
        }
        tx.send(UiCommand::Quit).await.unwrap();
        shutdown.cancelled().await;
        assert_eq!(commands.len(), 128);
        tx.send(UiCommand::ReloadConfig).await.unwrap();
        for id in 0..128 {
            assert_eq!(
                commands.recv().await,
                Some(UiCommand::DiscardSubscriptionPreview(id))
            );
        }
        assert_eq!(commands.recv().await, Some(UiCommand::Quit));
        assert!(commands.recv().await.is_none());
        assert!(tx.is_closed());
    })
    .await
    .unwrap();
}
