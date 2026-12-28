use super::*;

#[tokio::test]
async fn live_backend_chain_refresh_validates_the_inactive_subscriptions_own_front() {
    let temp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(temp.path().into());
    dirs.ensure_layout().unwrap();
    if CoreStore::new(dirs.clone(), None).resolve_binary().is_err() {
        eprintln!("skipping chain refresh test: no meow binary installed");
        return;
    }
    let mut settings = AppSettings {
        active_subscription_id: Some("other".into()),
        subscriptions: vec![
            SubscriptionMeta {
                id: "other".into(),
                ..Default::default()
            },
            SubscriptionMeta {
                id: "local".into(),
                kind: SubscriptionKind::LocalFile,
                has_local_source: true,
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    settings.set_dialer_override("local".into(), "Exit".into(), "Front".into());
    let original = r#"proxies:
  - {name: Exit, type: http, server: 127.0.0.1, port: 8080}
  - {name: Front, type: http, server: 127.0.0.1, port: 8081}
rules: ['MATCH,Exit']
"#;
    let path = dirs.profile_path("local");
    std::fs::write(&path, original).unwrap();
    let source = dirs.root.join("updated.yaml");
    for update in [
        original.replace("Front", "Replacement"),
        original.replace("port: 8080", "port: 8080, dialer-proxy: Missing"),
    ] {
        std::fs::write(&source, update).unwrap();
        write_local_profile_source(&dirs, "local", &source).unwrap();
        let (emit, events) = test_emitter();
        dispatch_isolated(
            UiCommand::RefreshSubscription("local".into()),
            &dirs,
            &mut settings,
            &Arc::new(meowoo_platform::InMemoryCredentialStore::default()),
            &mut CoreUpdateJobs::default(),
            &emit,
        )
        .await;
        assert!(
            drain_events(&events).iter().any(
                |event| matches!(event, BackendEvent::Toast(t) if t.title.contains("校验失败"))
            )
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        assert_eq!(settings.active_subscription_id.as_deref(), Some("other"));
    }
}

#[tokio::test]
async fn live_backend_chain_override_probes_both_hops_and_restores_profile() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().to_path_buf());
    if CoreStore::new(dirs.clone(), None).resolve_binary().is_err() {
        eprintln!("skipping chain test: no meow binary");
        return;
    }
    dirs.ensure_layout().expect("layout");
    let front = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let front_port = front.local_addr().unwrap().port();
    let profile = format!(
        r#"proxies:
  - {{name: Original, type: http, server: 127.0.0.1, port: 1}}
  - {{name: Front, type: http, server: 127.0.0.1, port: {front_port}}}
  - {{name: Exit, type: http, server: 192.0.2.40, port: 8123, dialer-proxy: Original}}
proxy-groups:
  - {{name: Transit, type: select, proxies: [Front]}}
  - {{name: Policy, type: select, proxies: [Exit]}}
rules:
  - MATCH,Policy
"#
    );
    atomic_write_private(&dirs.profile_path("demo"), profile.as_bytes()).unwrap();
    let settings = AppSettings {
        mixed_port: pick_free_port(),
        active_subscription_id: Some("demo".into()),
        subscriptions: vec![SubscriptionMeta {
            id: "demo".into(),
            kind: SubscriptionKind::LocalFile,
            ..Default::default()
        }],
        ..Default::default()
    };
    let (tx, cmds) = async_mpsc::channel::<UiCommand>(16);
    let (events, rx) = mpsc::sync_channel(256);
    let actor = tokio::spawn(run_backend_with_launch(
        BackendLaunch {
            tray_usage: None,
            after_app_update: false,
            dirs: dirs.clone(),
            settings,
            allow_auto_app_update: false,
            helper_policy: HelperEndpointPolicy::DisabledForIsolation {
                reason: "chain test",
            },
            sysproxy_policy: SystemProxyPolicy::DisabledForIsolation {
                reason: "chain test",
            },
            system_hosts_path: dirs.root.join("empty-hosts"),
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        cmds,
        events,
        Arc::new(Mutex::new(None)),
    ));
    async fn wait_for_front(rx: &mpsc::Receiver<BackendEvent>, name: &str) {
        tokio::time::timeout(Duration::from_secs(12), async {
            loop {
                for ev in drain_events(rx) {
                    if let BackendEvent::ProxyDialers(map) = ev
                        && map.get("Exit").is_some_and(|n| n == name)
                    {
                        return;
                    }
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("missing committed front {name}"));
    }
    wait_for_front(&rx, "Original").await;
    let update = |front: Option<&str>| UiCommand::SetDialerProxy {
        subscription_id: "demo".into(),
        exit: "Exit".into(),
        front: front.map(str::to_owned),
    };
    for (exit, front) in [("Removed", "Front"), ("Exit", "Removed")] {
        tx.try_send(UiCommand::SetDialerProxy {
            subscription_id: "demo".into(),
            exit: exit.into(),
            front: Some(front.into()),
        })
        .unwrap();
        tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                if drain_events(&rx).iter().any(|event| {
                    matches!(event, BackendEvent::Toast(t) if t.title == "节点不可用，请刷新后重新选择")
                }) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }).await.expect("a stale selection must not be saved");
    }
    tx.try_send(update(Some("Transit"))).unwrap();
    wait_for_front(&rx, "Transit").await;
    let saved = || {
        serde_json::from_slice::<AppSettings>(&std::fs::read(&dirs.settings_json).unwrap()).unwrap()
    };
    assert_eq!(saved().dialer_overrides("demo").unwrap()["Exit"], "Transit");
    assert_eq!(
        std::fs::read_to_string(dirs.profile_path("demo")).unwrap(),
        profile
    );
    tx.try_send(UiCommand::TestChainDelay {
        subscription_id: Some("demo".into()),
        exit: "Exit".into(),
    })
    .unwrap();
    // Terminate both HTTP proxy handshakes locally. No external destination is contacted.
    let pending = tokio::time::timeout(Duration::from_secs(6), async {
        let (socket, _) = front.accept().await.unwrap();
        let mut stream = BufReader::new(socket);
        for expected in ["CONNECT 192.0.2.40:8123 ", "CONNECT www.gstatic.com:443 "] {
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            assert!(line.starts_with(expected), "{line}");
            loop {
                line.clear();
                assert!(stream.read_line(&mut line).await.unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
            }
            stream
                .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                .await
                .unwrap();
        }
        stream
    })
    .await
    .expect("chain probe must pass through both proxies");
    tx.try_send(update(None)).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut cleared = false;
        loop {
            for ev in drain_events(&rx) {
                match ev {
                    BackendEvent::GroupDelayTesting {
                        group,
                        testing: false,
                    } if group == "Exit" => cleared = true,
                    BackendEvent::ProxyDialers(map)
                        if map.get("Exit").is_some_and(|n| n == "Original") =>
                    {
                        assert!(
                            cleared,
                            "restoring the profile must cancel the pending probe"
                        );
                        return;
                    }
                    _ => {}
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    drop(pending);
    assert!(
        saved()
            .subscription_states
            .values()
            .all(|state| state.dialer_overrides.is_none())
    );
    tx.try_send(UiCommand::Quit).unwrap();
    tokio::time::timeout(Duration::from_secs(6), actor)
        .await
        .unwrap()
        .unwrap();
}
