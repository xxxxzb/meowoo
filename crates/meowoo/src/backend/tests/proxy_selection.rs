use super::*;

#[tokio::test]
async fn stale_proxy_selection_completes_once_without_contacting_the_core() {
    let temp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(temp.path().into());
    let (emit, events) = test_emitter();
    let mut rt = isolated_runtime(&dirs, &AppSettings::default(), &Default::default(), &emit);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    rt.client = Some(CoreClient::new(
        ControlEndpoint::Tcp(listener.local_addr().unwrap()),
        None,
    ));

    for (source, active) in [
        (Some("old"), Some("a")),
        (None, Some("a")),
        (Some("a"), None),
    ] {
        rt.settings.active_subscription_id = active.map(String::from);
        let command = UiCommand::SelectProxy {
            subscription_id: source.map(String::from),
            group: "GLOBAL".into(),
            node: "A".into(),
        };
        tokio::select! {
            _ = listener.accept() => panic!("stale selection reached the core"),
            () = rt.handle_command(command) => {}
        }
        assert!(rt.settings.recent_nodes().is_empty());
        assert!(matches!(
            drain_events(&events).as_slice(),
            [BackendEvent::Toast(t), BackendEvent::RouteChanged { selection_complete: true }]
                if t.level == ToastLevel::Warning && t.title.contains("订阅已切换")
        ));
        for delay in [
            UiCommand::TestGroupDelay {
                subscription_id: source.map(String::from),
                group: "GLOBAL".into(),
            },
            UiCommand::TestChainDelay {
                subscription_id: source.map(String::from),
                exit: "A".into(),
            },
        ] {
            rt.handle_command(delay).await;
            assert!(rt.delay_test.is_none());
            assert!(matches!(drain_events(&events).as_slice(),
                [BackendEvent::Toast(t)] if t.level == ToastLevel::Warning && t.title.contains("重新测速")));
        }
    }
}

#[tokio::test]
async fn proxy_preferences_persist_only_successful_leaf_selections_and_survive_stale_saves() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    let temp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(temp.path().into());
    dirs.ensure_layout().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = CoreClient::new(ControlEndpoint::Tcp(listener.local_addr().unwrap()), None);
    let server = tokio::spawn(async move {
        for status in [
            "204 No Content",
            "400 Bad Request",
            "204 No Content",
            "204 No Content",
        ] {
            for (path, code, body) in [
                ("PUT /proxies/GLOBAL ", status, ""),
                (
                    "GET /proxies ",
                    "200 OK",
                    r#"{"proxies":{"A":{"name":"A","type":"Trojan"},"B":{"name":"B","type":"Trojan"},"Auto":{"name":"Auto","type":"URLTest","all":["A","B"]},"DIRECT":{"name":"DIRECT","type":"Direct"}}}"#,
                ),
            ] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buffer = [0; 2048];
                let count = stream.read(&mut buffer).await.unwrap();
                assert!(String::from_utf8_lossy(&buffer[..count]).starts_with(path));
                let response = format!(
                    "HTTP/1.1 {code}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        }
    });
    let (emit, events) = test_emitter();
    let proxy_sink = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut settings = AppSettings {
        active_subscription_id: Some("a".into()),
        mixed_port: Port::try_new(proxy_sink.local_addr().unwrap().port()).unwrap(),
        ..Default::default()
    };
    for node in ["A", "B", "Auto", "DIRECT"] {
        dispatch_isolated_with_client(
            UiCommand::SelectProxy {
                subscription_id: Some("a".into()),
                group: "GLOBAL".into(),
                node: node.into(),
            },
            &dirs,
            &mut settings,
            &Default::default(),
            &mut CoreUpdateJobs::default(),
            &emit,
            Some(client.clone()),
        )
        .await;
        assert_eq!(settings.recent_nodes(), ["A"]);
    }
    server.await.unwrap();
    let events = drain_events(&events);
    assert!(
        events
            .iter()
            .any(|event| matches!(event, BackendEvent::Toast(t) if t.title == "切换节点失败"))
    );
    assert!(
        events.iter().any(
            |event| matches!(event, BackendEvent::Settings(cfg) if cfg.recent_nodes() == ["A"])
        )
    );
    dispatch_isolated(
        UiCommand::ToggleFavoriteNode {
            subscription_id: Some("deleted".into()),
            node: "A".into(),
        },
        &dirs,
        &mut settings,
        &Default::default(),
        &mut CoreUpdateJobs::default(),
        &emit,
    )
    .await;
    assert!(settings.favorite_nodes().is_empty());
    dispatch_isolated(
        UiCommand::ToggleFavoriteNode {
            subscription_id: Some("a".into()),
            node: "B".into(),
        },
        &dirs,
        &mut settings,
        &Default::default(),
        &mut CoreUpdateJobs::default(),
        &emit,
    )
    .await;
    let saved = crate::load_settings_with_env(&dirs, false, None);
    assert_eq!(saved.recent_nodes(), ["A"]);
    assert_eq!(saved.favorite_nodes(), ["B"]);
    assert!(!saved.subscription_states.contains_key("deleted"));
}

#[tokio::test]
async fn spawn_group_delay_test_resets_without_client_and_cancel_never_clears_newer_spinner() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;
    use tokio::sync::Notify;

    let (emit, ev_rx) = test_emitter();
    let shutdown = CancellationToken::new();
    let mut active: Option<ActiveDelayTest> = None;

    spawn_group_delay_test(
        None,
        &mut active,
        &shutdown,
        &emit,
        "Proxy".into(),
        DelayTestOrigin::Manual,
    );
    assert_eq!(
        drain_events(&ev_rx),
        vec![BackendEvent::GroupDelayTesting {
            group: "Proxy".into(),
            testing: false,
        }]
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let release_second = Arc::new(Notify::new());
    let release_second_srv = Arc::clone(&release_second);
    let delay_hits = Arc::new(AtomicUsize::new(0));
    let delay_hits_srv = Arc::clone(&delay_hits);

    let srv = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let rel = Arc::clone(&release_second_srv);
            let hits = Arc::clone(&delay_hits_srv);
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                if first_line.contains("/delay") {
                    let hit = hits.fetch_add(1, Ordering::SeqCst) + 1;
                    if hit == 1 || hit == 3 {
                        tokio::time::sleep(Duration::from_secs(10)).await;
                        return;
                    }
                    rel.notified().await;
                    let body = r#"{"NodeA":42}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                } else {
                    let body = r#"{"proxies":{}}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            });
        }
    });

    let client = CoreClient::new(ControlEndpoint::Tcp(addr), None);

    spawn_group_delay_test(
        Some(&client),
        &mut active,
        &shutdown,
        &emit,
        "Proxy".into(),
        DelayTestOrigin::Manual,
    );
    let dl = tokio::time::Instant::now() + Duration::from_secs(2);
    while delay_hits.load(Ordering::SeqCst) < 1 && tokio::time::Instant::now() < dl {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(delay_hits.load(Ordering::SeqCst), 1);

    spawn_group_delay_test(
        Some(&client),
        &mut active,
        &shutdown,
        &emit,
        "Proxy".into(),
        DelayTestOrigin::Manual,
    );
    let dl2 = tokio::time::Instant::now() + Duration::from_secs(2);
    while delay_hits.load(Ordering::SeqCst) < 2 && tokio::time::Instant::now() < dl2 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(40)).await;

    let mid_events = drain_events(&ev_rx);
    assert!(
        !mid_events.iter().any(|ev| matches!(
            ev,
            BackendEvent::GroupDelayTesting { group, testing: false } if group == "Proxy"
        )),
        "cancelled test 1 must never clear newer test 2's spinner: {mid_events:?}"
    );

    release_second.notify_waiters();
    let dl3 = tokio::time::Instant::now() + Duration::from_secs(2);
    let mut saw_done = false;
    while tokio::time::Instant::now() < dl3 {
        if drain_events(&ev_rx).iter().any(|ev| {
            matches!(
                ev,
                BackendEvent::GroupDelayTesting { group, testing: false } if group == "Proxy"
            )
        }) {
            saw_done = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(saw_done, "test 2 must emit testing=false on completion");

    spawn_group_delay_test(
        Some(&client),
        &mut active,
        &shutdown,
        &emit,
        "GroupA".into(),
        DelayTestOrigin::Manual,
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
    drain_events(&ev_rx);
    spawn_group_delay_test(
        Some(&client),
        &mut active,
        &shutdown,
        &emit,
        "GroupB".into(),
        DelayTestOrigin::Manual,
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
    let switch_events = drain_events(&ev_rx);
    assert!(
        switch_events.iter().any(|ev| matches!(
            ev,
            BackendEvent::GroupDelayTesting { group, testing: false } if group == "GroupA"
        )),
        "switching to GroupB must clear GroupA spinner: {switch_events:?}"
    );

    shutdown.cancel();
    srv.abort();
}

#[tokio::test]
async fn reload_with_same_subscription_and_node_cancels_both_probes() {
    let tmp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(tmp.path().into());
    dirs.ensure_layout().unwrap();
    let (emit, events) = test_emitter();
    let settings = AppSettings {
        active_subscription_id: Some("same".into()),
        subscriptions: vec![SubscriptionMeta {
            id: "same".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    let mut rt = isolated_runtime(&dirs, &settings, &Default::default(), &emit);
    let exit = CancellationToken::new();
    let site = CancellationToken::new();
    rt.streams.exit_probe = Some(exit.clone());
    rt.streams.site_probe = Some(site.clone());
    let profile = "proxies:
  - {name: Unchanged, type: http, server: 127.0.0.1, port: 18080}
rules:
  - MATCH,Unchanged
";
    std::fs::write(dirs.profile_path("same"), profile).unwrap();
    let updated = profile.replace("18080", "18081");
    assert!(rt.commit_profile_refresh("same", &updated, settings).await);
    assert!(exit.is_cancelled() && site.is_cancelled());
    assert!(drain_events(&events).iter().any(|ev| matches!(
        ev,
        BackendEvent::RouteChanged {
            selection_complete: false
        }
    )));
}
