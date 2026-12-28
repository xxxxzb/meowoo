use super::*;

#[tokio::test]
async fn live_backend_hibernation_traffic_accounting_persists_across_core_and_app_restart_and_prunes_90d()
 {
    use meowoo_model::{
        SECS_PER_HOUR, TRAFFIC_RETENTION_HOURS, TrafficAccountingSummary, TrafficLedger,
        TrafficSplitBytes,
    };
    use meowoo_platform::InMemoryCredentialStore;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().to_path_buf());
    if CoreStore::new(dirs.clone(), None).resolve_binary().is_err() {
        return;
    }
    dirs.ensure_layout().expect("layout");

    // Seed `traffic_ledger.json` in isolated MEOWOO_DATA_DIR with one expired (>90d) bucket
    // and one retained (10d) bucket to verify automatic startup & flush pruning.
    let now_seed = unix_now();
    let now_hour = now_seed / SECS_PER_HOUR;
    let expired_hour = now_hour - TRAFFIC_RETENTION_HOURS - 5;
    let retained_hour = now_hour - 10 * 24;
    let mut seed_ledger = TrafficLedger::default();
    seed_ledger.hourly_buckets.insert(
        expired_hour,
        TrafficSplitBytes {
            proxy_up: 99_999,
            proxy_down: 88_888,
            direct_up: 77_777,
            direct_down: 66_666,
        },
    );
    seed_ledger.hourly_buckets.insert(
        retained_hour,
        TrafficSplitBytes {
            proxy_up: 1_000,
            proxy_down: 2_000,
            direct_up: 300,
            direct_down: 400,
        },
    );
    atomic_write_private(
        &dirs.traffic_ledger_json,
        &serde_json::to_vec_pretty(&seed_ledger).expect("serialize seed ledger"),
    )
    .expect("write seed ledger");

    let sink_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind sink");
    let sink_port = sink_listener.local_addr().expect("sink addr").port();
    let net_cancel = CancellationToken::new();
    let sink_cancel = net_cancel.clone();
    let sink_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = sink_cancel.cancelled() => break,
                res = sink_listener.accept() => {
                    let Ok((mut conn, _)) = res else { break };
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let Ok(Ok(n)) =
                            tokio::time::timeout(Duration::from_secs(3), conn.read(&mut buf))
                                .await
                        else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        let reply = vec![b'D'; 4096];
                        let _ = conn.write_all(&reply).await;
                        let _ = conn.flush().await;
                        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
                        while tokio::time::Instant::now() < deadline {
                            match tokio::time::timeout(
                                Duration::from_millis(500),
                                conn.read(&mut buf),
                            )
                            .await
                            {
                                Ok(Ok(0)) | Ok(Err(_)) => break,
                                Ok(Ok(_)) | Err(_) => continue,
                            }
                        }
                    });
                }
            }
        }
    });

    // Minimal loopback HTTP CONNECT upstream proxy so real `meow` routes `proxy-sink.test`
    // over a non-DIRECT proxy chain (`Local-Proxy-Node` -> `节点选择`).
    let upstream_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind upstream proxy");
    let upstream_port = upstream_listener
        .local_addr()
        .expect("upstream proxy addr")
        .port();
    let upstream_cancel = net_cancel.clone();
    let upstream_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = upstream_cancel.cancelled() => break,
                res = upstream_listener.accept() => {
                    let Ok((mut client, _)) = res else { break };
                    tokio::spawn(async move {
                        let mut head = Vec::new();
                        let mut chunk = [0u8; 512];
                        let head_end = tokio::time::timeout(Duration::from_secs(3), async {
                            loop {
                                if let Some(pos) = head.windows(4).position(|w| w == b"\r\n\r\n")
                                {
                                    return Some(pos + 4);
                                }
                                let n = client.read(&mut chunk).await.ok()?;
                                if n == 0 {
                                    return None;
                                }
                                head.extend_from_slice(&chunk[..n]);
                            }
                        })
                        .await
                        .ok()
                        .flatten();
                        let Some(head_end) = head_end else {
                            return;
                        };
                        if let Ok(mut target) =
                            tokio::net::TcpStream::connect(("127.0.0.1", sink_port)).await
                        {
                            let _ = client
                                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                                .await;
                            if head.len() > head_end {
                                let _ = target.write_all(&head[head_end..]).await;
                            }
                            let _ = tokio::io::copy_bidirectional(&mut client, &mut target).await;
                        }
                    });
                }
            }
        }
    });

    let local_yaml_path = tmp.path().join("split-profile.yaml");
    let split_yaml = format!(
        r#"proxies:
  - name: Local-Proxy-Node
    type: http
    server: 127.0.0.1
    port: {upstream_port}
proxy-groups:
  - name: 节点选择
    type: select
    proxies:
      - Local-Proxy-Node
      - DIRECT
rules:
  - IP-CIDR,127.0.0.1/32,DIRECT
  - DOMAIN,proxy-sink.test,节点选择
  - MATCH,节点选择
"#
    );
    std::fs::write(&local_yaml_path, &split_yaml).expect("write split profile");

    let port1 = pick_free_port();
    let port2 = pick_free_port();
    let fast_intervals = BackendIntervals {
        accounting_poll: Duration::from_millis(150),
        accounting_flush: Duration::from_millis(300),
        ..BackendIntervals::PRODUCTION
    };

    let (cmd_tx, cmd_rx) = async_mpsc::channel::<UiCommand>(64);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
    let wake_count = Arc::new(AtomicUsize::new(0));
    let wake_counter = Arc::clone(&wake_count);
    let waker: SharedWaker = Arc::new(Mutex::new(Some(Box::new(move || {
        wake_counter.fetch_add(1, Ordering::Relaxed);
    }))));
    let sysproxy = Arc::new(SystemProxyService::new(PolicySystemProxy::from_policy(
        &SystemProxyPolicy::DisabledForIsolation {
            reason: "traffic accounting integration test",
        },
    )));
    let helper_bridge = HelperBridge::new(
        HelperEndpointPolicy::DisabledForIsolation {
            reason: "traffic accounting integration test",
        },
        Arc::new(MacHelperInstaller),
        false,
    );

    let actor = tokio::spawn(run_backend_with_deps(
        BackendDeps {
            dirs: dirs.clone(),
            settings: AppSettings {
                mixed_port: port1,
                ..AppSettings::default()
            },
            allow_auto_app_update: false,
            sysproxy,
            helper: helper_bridge,
            keychain: Arc::new(InMemoryCredentialStore::default()),
            intervals: fast_intervals,
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        cmd_rx,
        ev_tx,
        waker,
    ));

    let mut saw_running = false;
    let mut initial_summary: Option<TrafficAccountingSummary> = None;
    let start_dl = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < start_dl {
        for ev in drain_events(&ev_rx) {
            match ev {
                BackendEvent::CoreStatus(CoreStatus::Running { .. }) => saw_running = true,
                BackendEvent::TrafficAccounting(s) => initial_summary = Some(*s),
                _ => {}
            }
        }
        if saw_running && initial_summary.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert!(saw_running, "core did not start");
    let init_sum = initial_summary.expect("expected initial TrafficAccounting summary");
    assert_eq!(
        init_sum.hourly_bucket_count, 1,
        "expired >90d bucket must be pruned on startup leaving only retained 10d bucket"
    );
    assert_eq!(init_sum.last_90d.proxy_up, 1_000);
    assert_eq!(init_sum.last_90d.proxy_down, 2_000);
    assert_eq!(init_sum.last_90d.direct_up, 300);
    assert_eq!(init_sum.last_90d.direct_down, 400);

    let disk_after_load: TrafficLedger = serde_json::from_str(
        &std::fs::read_to_string(&dirs.traffic_ledger_json).expect("read ledger after load"),
    )
    .expect("parse ledger after load");
    assert!(
        !disk_after_load.hourly_buckets.contains_key(&expired_hour),
        "expired >90d bucket must be removed from disk on load"
    );
    assert!(
        disk_after_load.hourly_buckets.contains_key(&retained_hour),
        "retained 10d bucket must remain on disk"
    );

    cmd_tx
        .try_send(UiCommand::AddLocalProfile {
            name: "Split Test".into(),
            path: local_yaml_path.to_string_lossy().into_owned(),
        })
        .expect("send AddLocalProfile");
    let mut active_sub_id: Option<String> = None;
    let mut auto_delay_done = false;
    let sub_dl = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < sub_dl {
        for ev in drain_events(&ev_rx) {
            match ev {
                BackendEvent::Subscriptions(_, Some(id)) => active_sub_id = Some(id),
                BackendEvent::GroupDelayTesting { testing: false, .. } => {
                    auto_delay_done = true;
                }
                _ => {}
            }
        }
        if active_sub_id.is_some() && auto_delay_done {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    let sub_id = active_sub_id.expect("split profile did not become active");
    assert!(
        auto_delay_done,
        "auto delay test did not settle before calibration"
    );
    // Allow one accounting poll to drain any auto-delay-test probe bytes before anchoring calibration.
    tokio::time::sleep(Duration::from_millis(250)).await;
    let _ = drain_events(&ev_rx);

    cmd_tx
        .try_send(usage_save(
            &sub_id,
            &meowoo_model::StatsUsageConfig {
                quota_bytes: Some(100_000_000),
                reset_day: 15,
                ..Default::default()
            },
        ))
        .expect("send SaveUsagePreferences");
    cmd_tx
        .try_send(UiCommand::CalibrateSubscriptionUsage {
            subscription_id: sub_id.clone(),
            used_bytes: 5_000_000,
        })
        .expect("send CalibrateSubscriptionUsage");

    let mut calibrated_summary: Option<TrafficAccountingSummary> = None;
    let cal_dl = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < cal_dl {
        for ev in drain_events(&ev_rx) {
            if let BackendEvent::TrafficAccounting(s) = ev
                && s.active_subscription_usage
                    .as_ref()
                    .is_some_and(|u| u.calibration.baseline_used_bytes == 5_000_000)
            {
                calibrated_summary = Some(*s);
            }
        }
        if calibrated_summary.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    let cal_summary = calibrated_summary.expect("expected calibrated TrafficAccounting event");
    let proxy_at_calibration = cal_summary.today.proxy_total();
    let cal_active = cal_summary
        .active_subscription_usage
        .expect("active subscription usage");
    assert_eq!(cal_active.effective_quota_bytes, Some(100_000_000));
    assert_eq!(cal_active.config.reset_day, Some(15));
    assert_eq!(cal_active.calibration.baseline_used_bytes, 5_000_000);
    assert_eq!(cal_active.calibration.delta_since_calibration_bytes, 0);
    assert_eq!(cal_active.estimated_used_bytes, 5_000_000);

    cmd_tx
        .try_send(UiCommand::SetUiVisibility {
            main_visible: false,
            popover_visible: false,
        })
        .expect("enter Hibernate");
    tokio::time::sleep(Duration::from_millis(250)).await;
    let _ = drain_events(&ev_rx);
    let wakes_before_hibernate = wake_count.load(Ordering::Relaxed);

    // Real proxy connection (held briefly so active /connections poll observes it)
    drive_http_connect_traffic(
        port1.get(),
        "proxy-sink.test",
        sink_port,
        2_048,
        4_096,
        Duration::from_millis(220),
    )
    .await;
    // Real short-lived direct connection (closes immediately, testing unattributed /statistics fallback too)
    drive_http_connect_traffic(
        port1.get(),
        "127.0.0.1",
        sink_port,
        1_024,
        4_096,
        Duration::ZERO,
    )
    .await;

    // Allow multiple low-freq /connections polls and at least one periodic atomic flush during Hibernate.
    tokio::time::sleep(Duration::from_millis(750)).await;

    let hib_events = drain_events(&ev_rx);
    assert!(
        hib_events.is_empty(),
        "hibernating backend must emit zero UI stream/telemetry events during background accounting: {hib_events:?}"
    );
    assert_eq!(
        wake_count.load(Ordering::Relaxed),
        wakes_before_hibernate,
        "hibernating traffic accounting polls and flushes must not wake UI/GPU"
    );

    let disk_during_hib: TrafficLedger = serde_json::from_str(
        &std::fs::read_to_string(&dirs.traffic_ledger_json)
            .expect("read ledger flushed during hibernation"),
    )
    .expect("parse ledger flushed during hibernation");
    let hib_summary_from_disk = disk_during_hib.summarize(unix_now(), &[], Some(&sub_id));
    assert!(
        hib_summary_from_disk.today.proxy_up >= 2_048
            && hib_summary_from_disk.today.proxy_down >= 4_096,
        "hibernation must record proxy split traffic on disk: {:?}",
        hib_summary_from_disk.today
    );
    assert!(
        hib_summary_from_disk.today.direct_up >= 1_024
            && hib_summary_from_disk.today.direct_down >= 4_096,
        "hibernation must record direct split traffic on disk: {:?}",
        hib_summary_from_disk.today
    );
    let disk_sub_rec = disk_during_hib
        .subscription_usage
        .get(&sub_id)
        .expect("calibrated subscription persisted on disk");
    assert_eq!(disk_sub_rec.calibration.baseline_used_bytes, 5_000_000);
    assert_eq!(
        disk_sub_rec.calibration.delta_since_calibration_bytes,
        hib_summary_from_disk
            .today
            .proxy_total()
            .saturating_sub(proxy_at_calibration),
        "calibration delta must count only post-calibration proxy traffic, never direct traffic"
    );

    cmd_tx
        .try_send(UiCommand::SetUiVisibility {
            main_visible: true,
            popover_visible: false,
        })
        .expect("reopen main window");
    let mut reopen_summary: Option<TrafficAccountingSummary> = None;
    let reopen_dl = tokio::time::Instant::now() + Duration::from_secs(4);
    while tokio::time::Instant::now() < reopen_dl {
        for ev in drain_events(&ev_rx) {
            if let BackendEvent::TrafficAccounting(s) = ev {
                reopen_summary = Some(*s);
            }
        }
        if reopen_summary.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    let reopen_sum = reopen_summary.expect("reopen must push TrafficAccounting summary");
    assert!(reopen_sum.today.proxy_up >= 2_048);
    assert!(reopen_sum.today.proxy_down >= 4_096);
    assert!(reopen_sum.today.direct_up >= 1_024);
    assert!(reopen_sum.today.direct_down >= 4_096);
    let reopen_sub = reopen_sum
        .active_subscription_usage
        .as_ref()
        .expect("reopen active subscription usage");
    assert_eq!(
        reopen_sub.estimated_used_bytes,
        5_000_000
            + reopen_sum
                .today
                .proxy_total()
                .saturating_sub(proxy_at_calibration)
    );

    cmd_tx
        .try_send(UiCommand::SetMixedPort(port2))
        .expect("rebind mixed port to restart core");
    let port_dl = tokio::time::Instant::now() + Duration::from_secs(8);
    let mut saw_port2 = false;
    while tokio::time::Instant::now() < port_dl {
        for ev in drain_events(&ev_rx) {
            if matches!(ev, BackendEvent::ActivePort(p) if p == port2) {
                saw_port2 = true;
            }
        }
        if saw_port2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert!(saw_port2, "SetMixedPort did not rebind to port2");

    let proxy_before_core_restart = reopen_sum.today.proxy_total();
    let direct_before_core_restart = reopen_sum.today.direct_total();
    drive_http_connect_traffic(
        port2.get(),
        "proxy-sink.test",
        sink_port,
        1_536,
        4_096,
        Duration::from_millis(200),
    )
    .await;

    let mut after_core_restart: Option<TrafficAccountingSummary> = None;
    let post_core_dl = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < post_core_dl {
        for ev in drain_events(&ev_rx) {
            if let BackendEvent::TrafficAccounting(s) = ev
                && s.today.proxy_total() >= proxy_before_core_restart + 1_536 + 4_096
            {
                after_core_restart = Some(*s);
            }
        }
        if after_core_restart.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    let post_core_sum = after_core_restart.expect("traffic after core restart did not accumulate");
    assert!(post_core_sum.today.direct_total() >= direct_before_core_restart);
    let post_core_sub = post_core_sum
        .active_subscription_usage
        .as_ref()
        .expect("active subscription after core restart");
    assert_eq!(post_core_sub.calibration.baseline_used_bytes, 5_000_000);
    assert_eq!(
        post_core_sub.calibration.delta_since_calibration_bytes,
        post_core_sum
            .today
            .proxy_total()
            .saturating_sub(proxy_at_calibration)
    );

    cmd_tx.try_send(UiCommand::Quit).expect("quit first actor");
    tokio::time::timeout(Duration::from_secs(6), actor)
        .await
        .expect("first actor shutdown timeout")
        .expect("first actor panic");
    assert!(!dirs.pid_file.exists(), "meow.pid must be removed on quit");
    assert!(
        !dirs.control_sock.exists(),
        "controller.sock must be removed on quit"
    );

    let reloaded_settings: AppSettings = serde_json::from_str(
        &std::fs::read_to_string(&dirs.settings_json).expect("read settings.json"),
    )
    .expect("parse settings.json");
    assert_eq!(
        reloaded_settings.active_subscription_id.as_deref(),
        Some(sub_id.as_str())
    );

    let (cmd_tx2, cmd_rx2) = async_mpsc::channel::<UiCommand>(64);
    let (ev_tx2, ev_rx2) = mpsc::sync_channel::<BackendEvent>(256);
    let sysproxy2 = Arc::new(SystemProxyService::new(PolicySystemProxy::from_policy(
        &SystemProxyPolicy::DisabledForIsolation {
            reason: "traffic accounting restart test",
        },
    )));
    let helper_bridge2 = HelperBridge::new(
        HelperEndpointPolicy::DisabledForIsolation {
            reason: "traffic accounting restart test",
        },
        Arc::new(MacHelperInstaller),
        false,
    );
    let actor2 = tokio::spawn(run_backend_with_deps(
        BackendDeps {
            dirs: dirs.clone(),
            settings: reloaded_settings,
            allow_auto_app_update: false,
            sysproxy: sysproxy2,
            helper: helper_bridge2,
            keychain: Arc::new(InMemoryCredentialStore::default()),
            intervals: fast_intervals,
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        cmd_rx2,
        ev_tx2,
        Arc::new(Mutex::new(None)),
    ));

    let mut saw_running2 = false;
    let mut restarted_summary: Option<TrafficAccountingSummary> = None;
    let restart_dl = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < restart_dl {
        for ev in drain_events(&ev_rx2) {
            match ev {
                BackendEvent::CoreStatus(CoreStatus::Running { .. }) => saw_running2 = true,
                BackendEvent::TrafficAccounting(s) => restarted_summary = Some(*s),
                _ => {}
            }
        }
        if saw_running2 && restarted_summary.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert!(saw_running2, "second actor core did not start");
    let restart_sum =
        restarted_summary.expect("second actor must emit persisted TrafficAccounting summary");
    assert_eq!(
        restart_sum.hourly_bucket_count, 2,
        "retained 10d bucket + today bucket must survive app restart while >90d stays pruned"
    );
    assert!(
        restart_sum.today.proxy_total() >= post_core_sum.today.proxy_total(),
        "today proxy traffic lost across app restart"
    );
    assert!(
        restart_sum.today.direct_total() >= post_core_sum.today.direct_total(),
        "today direct traffic lost across app restart"
    );
    let restart_sub = restart_sum
        .active_subscription_usage
        .as_ref()
        .expect("active subscription usage lost across app restart");
    assert_eq!(restart_sub.effective_quota_bytes, Some(100_000_000));
    assert_eq!(restart_sub.config.reset_day, Some(15));
    assert_eq!(restart_sub.calibration.baseline_used_bytes, 5_000_000);
    assert_eq!(
        restart_sub.calibration.delta_since_calibration_bytes,
        restart_sum
            .today
            .proxy_total()
            .saturating_sub(proxy_at_calibration)
    );
    assert_eq!(
        restart_sub.estimated_used_bytes,
        5_000_000
            + restart_sum
                .today
                .proxy_total()
                .saturating_sub(proxy_at_calibration)
    );

    cmd_tx2
        .try_send(UiCommand::Quit)
        .expect("quit second actor");
    tokio::time::timeout(Duration::from_secs(6), actor2)
        .await
        .expect("second actor shutdown timeout")
        .expect("second actor panic");
    net_cancel.cancel();
    let _ = sink_task.await;
    let _ = upstream_task.await;
    assert!(!dirs.pid_file.exists(), "meow.pid left after second quit");
    assert!(
        !dirs.control_sock.exists(),
        "controller.sock left after second quit"
    );
}

#[tokio::test]
async fn live_backend_sync_subscription_usage_dead_url_errors_degrades_accumulates_and_persists_across_restart()
 {
    use std::sync::atomic::AtomicUsize;

    use meowoo_model::UsageSourceState;
    use meowoo_platform::InMemoryCredentialStore;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    const GIB: u64 = 1_073_741_824;

    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().to_path_buf());
    if CoreStore::new(dirs.clone(), None).resolve_binary().is_err() {
        return;
    }
    dirs.ensure_layout().expect("layout");

    // 1. Local sink + loopback HTTP CONNECT upstream proxy (`HK-Node 2x` -> 2.0x multiplier).
    let sink_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind sink");
    let sink_port = sink_listener.local_addr().expect("sink addr").port();
    let net_cancel = CancellationToken::new();
    let sink_cancel = net_cancel.clone();
    let sink_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = sink_cancel.cancelled() => break,
                res = sink_listener.accept() => {
                    let Ok((mut conn, _)) = res else { break };
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let Ok(Ok(n)) = tokio::time::timeout(Duration::from_secs(3), conn.read(&mut buf)).await else { return };
                        if n == 0 { return; }
                        let reply = vec![b'P'; 8192];
                        let _ = conn.write_all(&reply).await;
                        let _ = conn.flush().await;
                    });
                }
            }
        }
    });

    let upstream_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind upstream");
    let upstream_port = upstream_listener
        .local_addr()
        .expect("upstream addr")
        .port();
    let up_cancel = net_cancel.clone();
    let upstream_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = up_cancel.cancelled() => break,
                res = upstream_listener.accept() => {
                    let Ok((mut client, _)) = res else { break };
                    tokio::spawn(async move {
                        let mut head = Vec::new();
                        let mut chunk = [0u8; 512];
                        let head_end = tokio::time::timeout(Duration::from_secs(3), async {
                            loop {
                                if let Some(pos) = head.windows(4).position(|w| w == b"\r\n\r\n") {
                                    return Some(pos + 4);
                                }
                                let n = client.read(&mut chunk).await.ok()?;
                                if n == 0 { return None; }
                                head.extend_from_slice(&chunk[..n]);
                            }
                        }).await.ok().flatten();
                        let Some(head_end) = head_end else { return; };
                        let expected_tunnel = format!("CONNECT proxy-sink.test:{sink_port} ");
                        if !head.starts_with(expected_tunnel.as_bytes()) {
                            return;
                        }
                        if let Ok(mut target) = tokio::net::TcpStream::connect(("127.0.0.1", sink_port)).await {
                            let _ = client.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").await;
                            if head.len() > head_end {
                                let _ = target.write_all(&head[head_end..]).await;
                            }
                            let _ = tokio::io::copy_bidirectional(&mut client, &mut target).await;
                        }
                    });
                }
            }
        }
    });

    // 2. Local mock subscription HTTP server whose mode can flip between 200 OK and 404 Not Found.
    // Mode: 0 = 200 OK (40 GiB / 200 GiB), 1 = 404 Not Found, 2 = 200 OK (50 GiB / 200 GiB).
    let sub_mode = Arc::new(AtomicUsize::new(0));
    let sub_hits = Arc::new(AtomicUsize::new(0));
    let sub_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock sub server");
    let sub_port = sub_listener.local_addr().expect("sub addr").port();
    let sub_url = format!("http://127.0.0.1:{sub_port}/sub.yaml");
    let sub_yaml = format!(
        "proxies:\n  - name: HK-Node 2x\n    type: http\n    server: 127.0.0.1\n    port: {upstream_port}\nproxy-groups:\n  - name: 节点选择\n    type: select\n    proxies:\n      - HK-Node 2x\nrules:\n  - DOMAIN,proxy-sink.test,节点选择\n  - DOMAIN,direct-sink.test,DIRECT\n  - MATCH,DIRECT\n"
    );
    let sub_cancel = net_cancel.clone();
    let srv_mode = Arc::clone(&sub_mode);
    let srv_hits = Arc::clone(&sub_hits);
    let sub_server = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = sub_cancel.cancelled() => break,
                res = sub_listener.accept() => {
                    let Ok((mut sock, _)) = res else { break };
                    let mode = srv_mode.load(Ordering::SeqCst);
                    srv_hits.fetch_add(1, Ordering::SeqCst);
                    let yaml = sub_yaml.clone();
                    tokio::spawn(async move {
                        let mut req = [0u8; 1024];
                        let _ = tokio::time::timeout(Duration::from_secs(2), sock.read(&mut req)).await;
                        let resp = match mode {
                            0 => format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/yaml\r\nSubscription-Userinfo: upload={}; download={}; total={}; expire=1893456000\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                10 * GIB,
                                30 * GIB,
                                200 * GIB,
                                yaml.len(),
                                yaml
                            ),
                            1 => "HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\nConnection: close\r\n\r\nnot found".to_string(),
                            _ => format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/yaml\r\nSubscription-Userinfo: upload={}; download={}; total={}; expire=1893456000\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                20 * GIB,
                                30 * GIB,
                                200 * GIB,
                                yaml.len(),
                                yaml
                            ),
                        };
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.shutdown().await;
                    });
                }
            }
        }
    });

    let test_intervals = BackendIntervals {
        accounting_poll: Duration::from_millis(120),
        accounting_flush: Duration::from_millis(200),
        ..BackendIntervals::PRODUCTION
    };
    let port_probe = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let mixed_port =
        Port::try_new(port_probe.local_addr().expect("port").port()).expect("valid port");
    drop(port_probe);

    let (sub_id, expected_after_traffic) = {
        let settings = AppSettings {
            mixed_port,
            ..AppSettings::default()
        };
        let (cmd_tx, cmd_rx) = async_mpsc::channel::<UiCommand>(64);
        let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
        let actor = tokio::spawn(run_backend_with_deps(
            BackendDeps {
                dirs: dirs.clone(),
                settings,
                allow_auto_app_update: false,
                sysproxy: Arc::new(SystemProxyService::new(
                    meowoo_platform::InMemorySystemProxy::default(),
                )),
                helper: HelperBridge::new(
                    HelperEndpointPolicy::DisabledForIsolation {
                        reason: "unit test",
                    },
                    Arc::new(MacHelperInstaller),
                    false,
                ),
                keychain: Arc::new(InMemoryCredentialStore::default()),
                intervals: test_intervals,
                on_before_app_update_handoff: None,
                shutdown: CancellationToken::new(),
            },
            cmd_rx,
            ev_tx,
            Arc::new(Mutex::new(None)),
        ));

        let mut app = meowoo_model::AppState::default();
        let dl = tokio::time::Instant::now() + Duration::from_secs(10);
        while tokio::time::Instant::now() < dl {
            for ev in drain_events(&ev_rx) {
                app.apply_event(ev);
            }
            if app.core_status.is_running() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(app.core_status.is_running());

        cmd_tx
            .try_send(UiCommand::AddRemoteSubscription {
                name: "MockAirport".into(),
                url: sub_url.clone(),
            })
            .expect("add remote subscription");

        let import_dl = tokio::time::Instant::now() + Duration::from_secs(10);
        while tokio::time::Instant::now() < import_dl {
            for ev in drain_events(&ev_rx) {
                app.apply_event(ev);
            }
            if app.settings.subscriptions.len() == 1
                && app.traffic_accounting.active_subscription_usage.is_some()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(app.settings.subscriptions.len(), 1);
        let sub_id = app.settings.subscriptions[0].id.clone();
        let initial_view = app.resolved_active_subscription_usage();
        assert_eq!(initial_view.source_state, UsageSourceState::ProviderData);
        assert_eq!(initial_view.anchor_baseline_bytes, Some(40 * GIB));
        assert_eq!(initial_view.used_bytes, 40 * GIB);
        assert_eq!(initial_view.quota_bytes, Some(200 * GIB));

        sub_mode.store(1, Ordering::SeqCst);
        let hits_before = sub_hits.load(Ordering::SeqCst);
        app.toast = None;
        cmd_tx
            .try_send(UiCommand::SyncSubscriptionUsage {
                request_id: 1,
                subscription_id: sub_id.clone(),
            })
            .expect("send SyncSubscriptionUsage");

        let mut saw_error_toast = false;
        let sync_dl = tokio::time::Instant::now() + Duration::from_secs(6);
        while tokio::time::Instant::now() < sync_dl {
            for ev in drain_events(&ev_rx) {
                if let BackendEvent::Toast(t) = &ev
                    && t.level == ToastLevel::Error
                    && t.title.contains("同步失败")
                {
                    saw_error_toast = true;
                }
                app.apply_event(ev);
            }
            if saw_error_toast && app.resolved_active_subscription_usage().is_sync_degraded() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            sub_hits.load(Ordering::SeqCst) > hits_before,
            "SyncSubscriptionUsage must issue a real HTTP request to the subscription URL"
        );
        assert!(
            saw_error_toast,
            "dead subscription URL must emit real Error toast (never fake success)"
        );
        let degraded = app.resolved_active_subscription_usage();
        assert_eq!(degraded.source_state, UsageSourceState::LocalEstimate);
        assert!(degraded.is_sync_degraded());
        assert_eq!(degraded.anchor_baseline_bytes, Some(40 * GIB));
        assert_eq!(degraded.used_bytes, 40 * GIB);
        assert_eq!(degraded.quota_bytes, Some(200 * GIB));

        // Drive real proxy traffic through `HK-Node 2x` (4096 up + 8192 down = 12288 raw -> ~24576 weighted)
        // plus direct traffic to `127.0.0.1` (must be excluded from subscription usage!).
        let live_port = app.active_mixed_port().get();
        drive_http_connect_traffic(
            live_port,
            "proxy-sink.test",
            sink_port,
            4096,
            8192,
            Duration::from_millis(250),
        )
        .await;

        let acc_dl = tokio::time::Instant::now() + Duration::from_secs(6);
        while tokio::time::Instant::now() < acc_dl {
            for ev in drain_events(&ev_rx) {
                app.apply_event(ev);
            }
            if app
                .resolved_active_subscription_usage()
                .post_anchor_delta_bytes
                >= 20_000
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        let after_traffic = app.resolved_active_subscription_usage();
        assert_eq!(after_traffic.source_state, UsageSourceState::LocalEstimate);
        assert!(after_traffic.is_sync_degraded());
        assert!(
            after_traffic.used_bytes >= 40 * GIB + 20_000,
            "post-failure 2x weighted proxy traffic must accumulate on top of 40 GiB baseline, got {}",
            after_traffic.used_bytes
        );

        cmd_tx.try_send(UiCommand::Quit).expect("quit session 1");
        tokio::time::timeout(Duration::from_secs(6), actor)
            .await
            .expect("session 1 shutdown timeout")
            .expect("session 1 panic");
        (sub_id, after_traffic.used_bytes)
    };

    let persisted_settings: AppSettings = serde_json::from_str(
        &std::fs::read_to_string(&dirs.settings_json).expect("read persisted settings.json"),
    )
    .expect("parse persisted settings.json");
    let keychain2 = InMemoryCredentialStore::default();
    keychain2
        .store(&format!("subscription:{sub_id}"), &sub_url)
        .expect("seed keychain for session 2");
    let (cmd_tx2, cmd_rx2) = async_mpsc::channel::<UiCommand>(64);
    let (ev_tx2, ev_rx2) = mpsc::sync_channel::<BackendEvent>(256);
    let actor2 = tokio::spawn(run_backend_with_deps(
        BackendDeps {
            dirs: dirs.clone(),
            settings: persisted_settings.clone(),
            allow_auto_app_update: false,
            sysproxy: Arc::new(SystemProxyService::new(
                meowoo_platform::InMemorySystemProxy::default(),
            )),
            helper: HelperBridge::new(
                HelperEndpointPolicy::DisabledForIsolation {
                    reason: "unit test",
                },
                Arc::new(MacHelperInstaller),
                false,
            ),
            keychain: Arc::new(keychain2),
            intervals: test_intervals,
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        cmd_rx2,
        ev_tx2,
        Arc::new(Mutex::new(None)),
    ));

    let mut app2 = meowoo_model::AppState::default();
    app2.settings = persisted_settings;
    let dl2 = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < dl2 {
        for ev in drain_events(&ev_rx2) {
            app2.apply_event(ev);
        }
        if app2.core_status.is_running()
            && app2.traffic_accounting.active_subscription_usage.is_some()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let restarted = app2.resolved_active_subscription_usage();
    assert_eq!(
        restarted.source_state,
        UsageSourceState::LocalEstimate,
        "restart must stay in degraded LocalEstimate and never revert to stale ProviderData"
    );
    assert!(restarted.is_sync_degraded());
    assert_eq!(
        restarted.used_bytes, expected_after_traffic,
        "restart must preserve baseline + accumulated proxy delta without reverting to old 40 GiB cache"
    );
    assert_eq!(restarted.quota_bytes, Some(200 * GIB));

    sub_mode.store(2, Ordering::SeqCst);
    cmd_tx2
        .try_send(UiCommand::SyncSubscriptionUsage {
            request_id: 1,
            subscription_id: sub_id.clone(),
        })
        .expect("retry SyncSubscriptionUsage after recovery");
    let mut saw_success_toast = false;
    let rec_dl = tokio::time::Instant::now() + Duration::from_secs(6);
    while tokio::time::Instant::now() < rec_dl {
        for ev in drain_events(&ev_rx2) {
            if let BackendEvent::Toast(t) = &ev
                && t.level == ToastLevel::Success
                && t.title.contains("已同步")
            {
                saw_success_toast = true;
            }
            app2.apply_event(ev);
        }
        if saw_success_toast
            && app2.resolved_active_subscription_usage().source_state
                == UsageSourceState::ProviderData
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(saw_success_toast);
    let recovered = app2.resolved_active_subscription_usage();
    assert_eq!(recovered.source_state, UsageSourceState::ProviderData);
    assert!(!recovered.is_sync_degraded());
    assert_eq!(recovered.used_bytes, 50 * GIB);
    assert_eq!(recovered.post_anchor_delta_bytes, 0);

    cmd_tx2.try_send(UiCommand::Quit).expect("quit session 2");
    tokio::time::timeout(Duration::from_secs(6), actor2)
        .await
        .expect("session 2 shutdown timeout")
        .expect("session 2 panic");
    net_cancel.cancel();
    let _ = sub_server.await;
    let _ = upstream_task.await;
    let _ = sink_task.await;
}
