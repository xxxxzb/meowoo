use super::*;

#[tokio::test]
async fn missing_profile_never_becomes_direct_and_failed_delete_preserves_sources() {
    let temp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(temp.path().into());
    dirs.ensure_layout().unwrap();
    let (emit, events) = test_emitter();
    let credentials = Arc::new(meowoo_platform::InMemoryCredentialStore::default());
    credentials.store("subscription:old", "secret").unwrap();
    let mut settings = AppSettings::default();
    assert_eq!(load_active_profile_yaml(&dirs, &settings).unwrap(), None);
    settings.active_subscription_id = Some("old".into());
    settings.subscriptions = ["old", "next"]
        .into_iter()
        .map(|id| SubscriptionMeta {
            id: id.into(),
            ..Default::default()
        })
        .collect();
    assert!(load_active_profile_yaml(&dirs, &settings).is_err());
    std::fs::write(dirs.profile_path("old"), "  ").unwrap();
    assert!(load_active_profile_yaml(&dirs, &settings).is_err());
    std::fs::write(dirs.profile_path("old"), "proxies: []").unwrap();
    std::fs::write(dirs.profile_source_path("old"), "source").unwrap();
    std::fs::write(&dirs.config_yaml, "original").unwrap();
    save_settings(&dirs, &settings).unwrap();
    let original = settings.clone();
    for command in [
        UiCommand::SwitchSubscription("next".into()),
        UiCommand::DeleteSubscription("old".into()),
    ] {
        dispatch_isolated(
            command,
            &dirs,
            &mut settings,
            &credentials,
            &mut CoreUpdateJobs::default(),
            &emit,
        )
        .await;
        assert_eq!(settings, original);
        assert_eq!(crate::load_settings_with_env(&dirs, false, None), original);
        assert_eq!(
            std::fs::read_to_string(&dirs.config_yaml).unwrap(),
            "original"
        );
        assert!(dirs.profile_path("old").exists());
        assert!(dirs.profile_source_path("old").exists());
        assert_eq!(
            credentials.load("subscription:old").unwrap().as_deref(),
            Some("secret")
        );
        let emitted = drain_events(&events);
        assert!(emitted.iter().any(|ev| matches!(ev, BackendEvent::Subscriptions(subs, Some(id)) if subs.len() == 2 && id == "old")));
        assert!(!emitted.iter().any(
            |ev| matches!(ev, BackendEvent::Toast(notice) if notice.level == ToastLevel::Success)
        ));
    }
}

#[test]
fn local_profile_helpers_sanitize_validation_errors_and_avoid_id_collisions() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().to_path_buf());
    let candidate = dirs.root.join("config.candidate.yaml");
    let raw_err = format!(
        "failed to parse {}: proxy group references unknown proxy Ghost",
        candidate.display()
    );
    let sanitized = sanitize_validation_error(&raw_err, &dirs);
    assert!(
        !sanitized.contains(dirs.root.to_string_lossy().as_ref()),
        "sanitized error must not leak dirs.root: {sanitized}"
    );
    assert!(sanitized.contains("config.yaml"));
    assert!(sanitized.contains("Ghost"));

    let first = next_subscription_id("local", &[]);
    let existing = vec![SubscriptionMeta {
        id: first.clone(),
        ..SubscriptionMeta::default()
    }];
    let second = next_subscription_id("local", &existing);
    assert_ne!(first, second, "duplicate timestamp must get unique suffix");

    let resolved = resolve_local_source_path("  'relative-profile.yaml'  ");
    assert!(
        resolved.is_absolute(),
        "relative source path must be anchored"
    );
    assert_eq!(local_file_label(&resolved), "relative-profile.yaml");
}

#[tokio::test]
async fn backend_subscription_download_failure_and_retry_emit_chinese_summary_and_redacted_detail()
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().to_path_buf());
    dirs.ensure_layout().expect("layout");
    let mixed_port = pick_free_port();

    let closed_sock =
        std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind closed probe port");
    let closed_port = closed_sock.local_addr().expect("local addr").port();
    drop(closed_sock);

    let http_listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
    let http_port = http_listener.local_addr().expect("addr").port();
    let http_srv = tokio::spawn(async move {
        if let Ok((mut stream, _)) = http_listener.accept().await {
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf).await;
            let resp =
                "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 3\r\nConnection: close\r\n\r\nbad";
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    });

    let (cmd_tx, cmd_rx) = async_mpsc::channel::<UiCommand>(32);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(128);
    let waker: SharedWaker = Arc::new(Mutex::new(None));
    let sysproxy = Arc::new(SystemProxyService::new(MockSystemProxy::new(
        OsProxySnapshot::default(),
        vec![],
    )));
    let helper = HelperBridge::new(
        HelperEndpointPolicy::DisabledForIsolation {
            reason: "unit test",
        },
        Arc::new(MacHelperInstaller),
        false,
    );
    let actor = tokio::spawn(run_backend_with_deps(
        BackendDeps {
            dirs,
            settings: AppSettings {
                mixed_port,
                ..AppSettings::default()
            },
            allow_auto_app_update: false,
            sysproxy,
            helper,
            keychain: Arc::new(PlatformKeychain),
            intervals: BackendIntervals::PRODUCTION,
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        cmd_rx,
        ev_tx,
        waker,
    ));

    async fn recv_import_failure(
        ev_rx: &mpsc::Receiver<BackendEvent>,
    ) -> (ToastNotice, Option<String>) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
        let mut toast: Option<ToastNotice> = None;
        let mut inline: Option<Option<String>> = None;
        while tokio::time::Instant::now() < deadline {
            while let Ok(ev) = ev_rx.try_recv() {
                match ev {
                    BackendEvent::Toast(t) if t.title == "下载订阅失败" => toast = Some(t),
                    BackendEvent::SubscriptionImportFinished { ok: false, error } => {
                        inline = Some(error);
                    }
                    _ => {}
                }
            }
            if let (Some(t), Some(err)) = (toast.as_ref(), inline.as_ref()) {
                return (t.clone(), err.clone());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("timed out waiting for subscription import failure toast & event");
    }

    let refused_url =
        format!("http://127.0.0.1:{closed_port}/api/v1/subscribe?token=super-secret-xyz");
    cmd_tx
        .try_send(UiCommand::AddRemoteSubscription {
            name: "sub-refused".into(),
            url: refused_url.clone(),
        })
        .expect("send initial add");
    let (t1, inline1) = recv_import_failure(&ev_rx).await;
    assert_eq!(t1.level, ToastLevel::Error);
    let s1 = t1.summary.as_deref().expect("Chinese summary required");
    assert!(s1.contains("拒绝连接"), "summary: {s1}");
    assert!(!s1.contains("subscription download from"));
    assert!(!s1.contains("error sending request"));
    assert!(!s1.contains("super-secret-xyz"));
    assert!(!s1.contains("/api/v1/subscribe"));
    assert_eq!(inline1.as_deref(), Some(s1));
    let d1 = t1.detail.as_deref().expect("technical detail required");
    assert!(d1.contains("ConnectionRefused"), "detail: {d1}");
    assert!(!d1.contains("super-secret-xyz"));
    assert!(!d1.contains("/api/v1/subscribe"));

    cmd_tx
        .try_send(UiCommand::AddRemoteSubscription {
            name: "sub-refused".into(),
            url: refused_url,
        })
        .expect("send retry add");
    let (t2, inline2) = recv_import_failure(&ev_rx).await;
    assert_eq!(t2.summary.as_deref(), Some(s1));
    assert_eq!(inline2.as_deref(), Some(s1));
    let d2 = t2.detail.as_deref().expect("retry detail required");
    assert!(!d2.contains("super-secret-xyz"));

    cmd_tx
        .try_send(UiCommand::AddRemoteSubscription {
            name: "sub-502".into(),
            url: format!("http://127.0.0.1:{http_port}/profile?token=secret-502"),
        })
        .expect("send 502 add");
    let (t3, inline3) = recv_import_failure(&ev_rx).await;
    let _ = http_srv.await;
    let s3 = t3.summary.as_deref().expect("HTTP 502 summary required");
    assert!(s3.contains("HTTP 502"), "summary: {s3}");
    assert!(!s3.contains("secret-502"));
    assert_eq!(inline3.as_deref(), Some(s3));
    let d3 = t3.detail.as_deref().expect("HTTP 502 detail required");
    assert!(d3.contains("HTTP 502"), "detail: {d3}");
    assert!(!d3.contains("secret-502"));
    assert!(!d3.contains("/profile"));

    cmd_tx.try_send(UiCommand::Quit).expect("quit actor");
    tokio::time::timeout(Duration::from_secs(6), actor)
        .await
        .expect("shutdown timeout")
        .expect("actor panic");
}

#[test]
fn profile_or_notify_keeps_raw_io_error_out_of_collapsed_summary() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().to_path_buf());
    dirs.ensure_layout().expect("layout");
    let settings = AppSettings {
        active_subscription_id: Some("missing-sub".into()),
        ..AppSettings::default()
    };
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(8);
    let emit = Emitter {
        tx: ev_tx.into(),
        waker: Some(Default::default()),
    };

    assert!(profile_or_notify(&dirs, &settings, &emit).is_err());
    let ev = ev_rx.try_recv().expect("error toast emitted");
    let BackendEvent::Toast(toast) = ev else {
        panic!("expected Toast event, got {ev:?}");
    };
    assert_eq!(toast.level, ToastLevel::Error);
    assert_eq!(toast.title, "读取当前订阅失败");
    assert_eq!(
        toast.summary.as_deref(),
        Some("无法读取订阅配置，请重新同步或导入订阅。")
    );
    assert!(
        !toast.summary.as_deref().unwrap_or("").contains("os error"),
        "collapsed summary must never expose raw OS error text: {:?}",
        toast.summary
    );
    assert!(
        toast.detail.as_deref().is_some_and(|d| !d.is_empty()),
        "raw diagnostic detail must be preserved behind expandable detail"
    );
}

#[tokio::test]
async fn read_local_profile_bounded_rejects_oversized_files_and_reads_valid_ones() {
    let tmp = tempfile::tempdir().unwrap();
    let err = read_local_profile_bounded(tmp.path().into(), 64)
        .await
        .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    let ok_path = tmp.path().join("ok.yaml");
    std::fs::write(&ok_path, "proxies: []\n").unwrap();
    assert_eq!(
        read_local_profile_bounded(ok_path, 64).await.unwrap(),
        "proxies: []\n"
    );

    let big_path = tmp.path().join("big.yaml");
    std::fs::write(&big_path, "a".repeat(256)).unwrap();
    let err = read_local_profile_bounded(big_path, 64)
        .await
        .expect_err("oversized profile must be rejected");
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
}

#[test]
fn suffix_selection_matches_linear_search_for_dense_and_malformed_ids() {
    let meta = |id: String| SubscriptionMeta {
        id,
        ..Default::default()
    };
    let mut existing = vec![meta("links".into())];
    for raw in [
        "-01",
        "-+1",
        "-0",
        "-1-",
        "--1",
        "-18446744073709551616",
        "1-1",
    ] {
        existing.push(meta(format!("links{raw}")));
    }
    for n in (1..=128).rev() {
        existing.push(meta(format!("links-{n}")));
        let expected = (1..)
            .map(|i| format!("links-{i}"))
            .find(|id| !existing.iter().any(|s| s.id == *id))
            .unwrap();
        assert_eq!(available_id("links".into(), &existing), expected);
    }
    let dense: Vec<_> = (1..=10000)
        .rev()
        .map(|i| meta(format!("links-{i}")))
        .chain([meta("links".into())])
        .collect();
    assert_eq!(available_id("links".into(), &dense), "links-10001");
    for missing in [1, 63, 127, 128, 129, 255, 256, 257, 488, 512] {
        let mut shuffled: Vec<_> = (0..512)
            .map(|n| (n * 173) % 512 + 1)
            .filter(|&n| n != missing)
            .map(|n| meta(format!("links-{n}")))
            .collect();
        shuffled.extend([meta("links".into()), meta("links-0512".into())]);
        let expected = (1..)
            .map(|n| format!("links-{n}"))
            .find(|id| !shuffled.iter().any(|s| s.id == *id))
            .unwrap();
        assert_eq!(available_id("links".into(), &shuffled), expected);
    }
}

#[test]
fn suffix_selection_finds_first_hole_even_if_subscriptions_are_out_of_order() {
    for (ids, expected) in [
        (vec!["local-123-1"], "local-123"),
        (
            vec!["local-123-2", "local-123-1", "local-123", "local-123-4"],
            "local-123-3",
        ),
        (
            vec!["local-123", "local-123-01", "local-123-2", "local-1234-1"],
            "local-123-1",
        ),
    ] {
        let existing: Vec<_> = ids
            .into_iter()
            .map(|id| SubscriptionMeta {
                id: id.into(),
                ..Default::default()
            })
            .collect();
        assert_eq!(available_id("local-123".into(), &existing), expected);
    }
}
