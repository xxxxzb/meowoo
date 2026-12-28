use super::*;

#[tokio::test]
async fn live_backend_failed_refresh_preserves_profile_metadata_and_usage() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let temp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(temp.path().into());
    dirs.ensure_layout().unwrap();
    if CoreStore::new(dirs.clone(), None).resolve_binary().is_err() {
        eprintln!("skipping refresh test: no meow binary installed");
        return;
    }
    let (emit, events) = test_emitter();
    let credentials = Arc::new(meowoo_platform::InMemoryCredentialStore::default());
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let url = format!("http://{}/profile", listener.local_addr().unwrap());
    credentials.store("subscription:remote", &url).unwrap();
    let body = "proxies:\n  - {name: Updated, type: http, server: 127.0.0.1, port: 18080}\nrules:\n  - MATCH,DIRECT\n";
    let source = dirs.root.join("source.yaml");
    std::fs::write(&source, body).unwrap();
    write_local_profile_source(&dirs, "local", &source).unwrap();
    let server = tokio::spawn(async move {
        for _ in 0..3 {
            let (mut connection, _) = listener.accept().await.unwrap();
            let mut request = [0; 2048];
            let size = connection.read(&mut request).await.unwrap();
            assert!(size > 0);
            let response = format!(
                "HTTP/1.1 200 OK\r\nSubscription-Userinfo: upload=10; download=20; total=100\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            connection.write_all(response.as_bytes()).await.unwrap();
            connection.shutdown().await.unwrap();
        }
    });
    let original = AppSettings {
        active_subscription_id: Some("remote".into()),
        subscriptions: vec![
            SubscriptionMeta {
                id: "local".into(),
                kind: SubscriptionKind::LocalFile,
                has_local_source: true,
                node_count: 2,
                ..Default::default()
            },
            SubscriptionMeta {
                id: "remote".into(),
                kind: SubscriptionKind::Remote,
                used_bytes: Some(5),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    save_settings(&dirs, &original).unwrap();
    let settings_bak = dirs.root.join("settings.json.bak");
    std::fs::rename(&dirs.settings_json, &settings_bak).unwrap();
    std::os::unix::fs::symlink(&settings_bak, &dirs.settings_json).unwrap();
    for sub in &original.subscriptions {
        std::fs::write(dirs.profile_path(&sub.id), "original").unwrap();
    }
    let mut settings = original.clone();
    let started = unix_now();
    for command in [
        UiCommand::RefreshSubscription("local".into()),
        UiCommand::RefreshSubscription("remote".into()),
        UiCommand::SyncSubscriptionUsage {
            request_id: 1,
            subscription_id: "remote".into(),
        },
        UiCommand::AddRemoteSubscription {
            name: "new".into(),
            url,
        },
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
        let emitted = drain_events(&events);
        assert!(
            emitted
                .iter()
                .any(|event| matches!(event, BackendEvent::Toast(notice)
                if notice.title.contains("保存设置失败"))),
            "{emitted:?}"
        );
        assert_eq!(settings, original);
        assert_eq!(crate::load_settings_with_env(&dirs, false, None), original);
        for sub in &original.subscriptions {
            assert_eq!(
                std::fs::read_to_string(dirs.profile_path(&sub.id)).unwrap(),
                "original"
            );
        }
        assert!(!dirs.traffic_ledger_json.exists());
        for event in emitted {
            match event {
                BackendEvent::Settings(saved) => assert_eq!(*saved, original),
                BackendEvent::Subscriptions(subs, _) => {
                    assert_eq!(subs, original.subscriptions)
                }
                _ => {}
            }
        }
    }
    server.await.unwrap();
    for timestamp in started..=unix_now() {
        let id = format!("sub-{timestamp}");
        assert_eq!(
            credentials.load(&format!("subscription:{id}")).unwrap(),
            None
        );
        assert!(!dirs.profile_path(&id).exists());
    }
}

#[tokio::test]
async fn live_backend_local_profile_reloads_from_source_and_preserves_old_on_failure() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().to_path_buf());
    if CoreStore::new(dirs.clone(), None).resolve_binary().is_err() {
        return;
    }
    dirs.ensure_layout().expect("layout");

    let ext_dir = tempfile::tempdir().expect("external dir");
    let ext_yaml = ext_dir.path().join("custom.yaml");
    let yaml_v1 = r#"proxies:
  - name: Local-V1
    type: trojan
    server: example.com
    port: 443
    password: test-password-v1
    sni: example.com
proxy-groups:
  - name: 节点选择
    type: select
    proxies:
      - Local-V1
      - DIRECT
rules:
  - MATCH,节点选择
"#;
    std::fs::write(&ext_yaml, yaml_v1).expect("write v1 yaml");

    let port = pick_free_port();
    let settings = AppSettings {
        mixed_port: port,
        ..AppSettings::default()
    };

    let (cmd_tx, cmd_rx) = async_mpsc::channel::<UiCommand>(32);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
    let waker: SharedWaker = Arc::new(Mutex::new(None));
    let actor = tokio::spawn(run_backend_with_launch(
        BackendLaunch {
            tray_usage: None,
            after_app_update: false,
            dirs: dirs.clone(),
            settings,
            allow_auto_app_update: false,
            helper_policy: HelperEndpointPolicy::DisabledForIsolation {
                reason: "live backend local profile reload test",
            },
            sysproxy_policy: SystemProxyPolicy::DisabledForIsolation {
                reason: "live backend local profile reload test",
            },
            system_hosts_path: dirs.root.join("isolated-etc-hosts"),
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        cmd_rx,
        ev_tx,
        waker,
    ));

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut running = false;
    while tokio::time::Instant::now() < deadline {
        while let Ok(ev) = ev_rx.try_recv() {
            if matches!(ev, BackendEvent::CoreStatus(CoreStatus::Running { .. })) {
                running = true;
            }
        }
        if running {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(running, "real meow core did not start");

    let secret = std::fs::read_to_string(&dirs.secret_file)
        .expect("secret file")
        .trim()
        .to_string();
    let live_client = CoreClient::new(
        ControlEndpoint::Unix(dirs.control_sock.clone()),
        Some(secret),
    );

    cmd_tx
        .try_send(UiCommand::AddLocalProfile {
            name: "本地测试".into(),
            path: ext_yaml.to_string_lossy().into_owned(),
        })
        .expect("send AddLocalProfile");

    let dl_import = tokio::time::Instant::now() + Duration::from_secs(8);
    let mut sub_id: Option<String> = None;
    let mut saw_v1 = false;
    while tokio::time::Instant::now() < dl_import {
        while let Ok(ev) = ev_rx.try_recv() {
            match ev {
                BackendEvent::Subscriptions(subs, active) => {
                    if let Some(sub) = subs.iter().find(|s| s.name == "本地测试") {
                        assert_eq!(sub.kind, SubscriptionKind::LocalFile);
                        assert!(sub.has_local_source);
                        assert!(sub.can_refresh());
                        assert_eq!(sub.source_label, "custom.yaml");
                        assert_eq!(sub.node_count, 1);
                        assert_eq!(active.as_deref(), Some(sub.id.as_str()));
                        sub_id = Some(sub.id.clone());
                    }
                }
                BackendEvent::Proxies(p) if p.proxies.contains_key("Local-V1") => {
                    saw_v1 = true;
                }
                _ => {}
            }
        }
        if sub_id.is_some() && saw_v1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let sub_id = sub_id.expect("local profile was not imported");
    assert!(saw_v1, "Local-V1 did not appear in /proxies after import");

    // Public settings.json (0644) must NOT leak the external absolute path; private sidecar must be 0600.
    let settings_raw = std::fs::read_to_string(&dirs.settings_json).expect("read settings.json");
    assert!(
        !settings_raw.contains(ext_dir.path().to_string_lossy().as_ref()),
        "public settings.json must not store full local filesystem paths: {settings_raw}"
    );
    let source_sidecar = dirs.profile_source_path(&sub_id);
    assert!(
        source_sidecar.is_file(),
        "private source path sidecar must exist"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&source_sidecar)
            .expect("sidecar metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "source sidecar must have 0600 permissions");
    }

    let yaml_v2 = r#"proxies:
  - name: Local-V2-HK
    type: trojan
    server: hk.example.com
    port: 443
    password: test-password-v2
    sni: hk.example.com
  - name: Local-V2-JP
    type: trojan
    server: jp.example.com
    port: 443
    password: test-password-v2
    sni: jp.example.com
proxy-groups:
  - name: 节点选择
    type: select
    proxies:
      - Local-V2-HK
      - Local-V2-JP
      - DIRECT
rules:
  - MATCH,节点选择
"#;
    std::fs::write(&ext_yaml, yaml_v2).expect("write v2 yaml");
    let _ = drain_events(&ev_rx);
    cmd_tx
        .try_send(UiCommand::ReloadConfig)
        .expect("send ReloadConfig");

    let dl_v2 = tokio::time::Instant::now() + Duration::from_secs(8);
    let mut saw_v2_proxies = false;
    let mut saw_v2_meta = false;
    let mut saw_v2_toast = false;
    while tokio::time::Instant::now() < dl_v2 {
        while let Ok(ev) = ev_rx.try_recv() {
            match ev {
                BackendEvent::Proxies(p)
                    if p.proxies.contains_key("Local-V2-HK")
                        && p.proxies.contains_key("Local-V2-JP")
                        && !p.proxies.contains_key("Local-V1") =>
                {
                    saw_v2_proxies = true;
                }
                BackendEvent::Subscriptions(subs, _)
                    if subs
                        .iter()
                        .any(|s| s.id == sub_id && s.node_count == 2 && s.has_local_source) =>
                {
                    saw_v2_meta = true;
                }
                BackendEvent::Toast(t)
                    if t.level == ToastLevel::Success && t.title.contains("重新载入") =>
                {
                    saw_v2_toast = true;
                }
                _ => {}
            }
        }
        if saw_v2_proxies && saw_v2_meta && saw_v2_toast {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        saw_v2_proxies,
        "ReloadConfig did not propagate edited external YAML into /proxies"
    );
    assert!(saw_v2_meta, "ReloadConfig did not update node_count to 2");
    assert!(saw_v2_toast, "ReloadConfig did not emit success toast");

    let core_proxies_v2 = live_client.proxies().await.expect("query live /proxies v2");
    assert!(core_proxies_v2.proxies.contains_key("Local-V2-HK"));
    assert!(core_proxies_v2.proxies.contains_key("Local-V2-JP"));
    assert!(!core_proxies_v2.proxies.contains_key("Local-V1"));
    let group_v2 = core_proxies_v2
        .proxies
        .get("节点选择")
        .expect("节点选择 group exists");
    let group_members = group_v2.all.as_deref().unwrap_or_default();
    assert!(
        group_members.iter().any(|n| n == "Local-V2-HK"),
        "expected Local-V2-HK in 节点选择, got group={group_v2:?}"
    );
    assert!(
        group_members.iter().any(|n| n == "Local-V2-JP"),
        "expected Local-V2-JP in 节点选择, got group={group_v2:?}"
    );

    let yaml_v3 = r#"proxies:
  - name: Local-V3-SG
    type: trojan
    server: sg.example.com
    port: 443
    password: test-password-v3
    sni: sg.example.com
proxy-groups:
  - name: 节点选择
    type: select
    proxies:
      - Local-V3-SG
      - DIRECT
rules:
  - MATCH,节点选择
"#;
    std::fs::write(&ext_yaml, yaml_v3).expect("write v3 yaml");
    let _ = drain_events(&ev_rx);
    cmd_tx
        .try_send(UiCommand::RefreshSubscription(sub_id.clone()))
        .expect("send RefreshSubscription");

    let dl_v3 = tokio::time::Instant::now() + Duration::from_secs(8);
    let mut saw_v3_proxies = false;
    let mut saw_v3_toast = false;
    while tokio::time::Instant::now() < dl_v3 {
        while let Ok(ev) = ev_rx.try_recv() {
            match ev {
                BackendEvent::Proxies(p)
                    if p.proxies.contains_key("Local-V3-SG")
                        && !p.proxies.contains_key("Local-V2-HK") =>
                {
                    saw_v3_proxies = true;
                }
                BackendEvent::Toast(t)
                    if t.level == ToastLevel::Success && t.title.contains("同步更新") =>
                {
                    saw_v3_toast = true;
                }
                _ => {}
            }
        }
        if saw_v3_proxies && saw_v3_toast {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        saw_v3_proxies,
        "RefreshSubscription did not sync Local-V3-SG into /proxies"
    );
    assert!(
        saw_v3_toast,
        "RefreshSubscription did not emit success toast"
    );

    // Corrupt source file with broken YAML syntax -> ReloadConfig must reject & preserve Local-V3-SG.
    std::fs::write(&ext_yaml, "proxies: [broken :::\n").expect("write broken syntax");
    let _ = drain_events(&ev_rx);
    cmd_tx
        .try_send(UiCommand::ReloadConfig)
        .expect("send ReloadConfig on broken syntax");

    let dl_bad_syntax = tokio::time::Instant::now() + Duration::from_secs(6);
    let mut bad_syntax_toast: Option<ToastNotice> = None;
    while tokio::time::Instant::now() < dl_bad_syntax {
        while let Ok(ev) = ev_rx.try_recv() {
            if let BackendEvent::Toast(t) = ev
                && t.level == ToastLevel::Error
            {
                bad_syntax_toast = Some(t);
            }
        }
        if bad_syntax_toast.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let bad_syntax_toast = bad_syntax_toast.expect("expected error toast for broken syntax");
    assert!(
        bad_syntax_toast.title.contains("已保留旧配置"),
        "unexpected toast title: {}",
        bad_syntax_toast.title
    );
    assert!(
        !bad_syntax_toast
            .detail
            .as_deref()
            .unwrap_or_default()
            .contains(ext_dir.path().to_string_lossy().as_ref()),
        "error toast must not leak full external directory path"
    );
    let internal_copy =
        std::fs::read_to_string(dirs.profile_path(&sub_id)).expect("read internal copy");
    assert!(
        internal_copy.contains("Local-V3-SG"),
        "internal copy must remain intact after syntax error"
    );
    let core_after_syntax = live_client
        .proxies()
        .await
        .expect("live /proxies after syntax err");
    assert!(core_after_syntax.proxies.contains_key("Local-V3-SG"));

    // Semantically invalid Clash YAML (valid YAML mapping, fails `meow -t` schema validation) -> RefreshSubscription must reject & preserve.
    let yaml_bad_core = r#"proxies:
  - name: Local-Bad
    type: trojan
    server: bad.example.com
    port: 443
    password: test-password-bad
    sni: bad.example.com
proxy-groups: "not-a-sequence"
rules:
  - MATCH,DIRECT
"#;
    std::fs::write(&ext_yaml, yaml_bad_core).expect("write semantically bad yaml");
    let _ = drain_events(&ev_rx);
    cmd_tx
        .try_send(UiCommand::RefreshSubscription(sub_id.clone()))
        .expect("send RefreshSubscription on invalid core config");

    let dl_bad_core = tokio::time::Instant::now() + Duration::from_secs(8);
    let mut bad_core_toast: Option<ToastNotice> = None;
    while tokio::time::Instant::now() < dl_bad_core {
        while let Ok(ev) = ev_rx.try_recv() {
            if let BackendEvent::Toast(t) = ev
                && t.level == ToastLevel::Error
            {
                bad_core_toast = Some(t);
            }
        }
        if bad_core_toast.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let bad_core_toast = bad_core_toast.expect("expected error toast for meow -t rejection");
    assert!(
        bad_core_toast.title.contains("校验失败") && bad_core_toast.title.contains("已保留旧配置"),
        "unexpected meow -t toast title: {}",
        bad_core_toast.title
    );
    assert!(
        !bad_core_toast
            .detail
            .as_deref()
            .unwrap_or_default()
            .contains(dirs.root.to_string_lossy().as_ref()),
        "meow -t toast detail must redact internal app-data root path"
    );
    let core_after_bad = live_client
        .proxies()
        .await
        .expect("live /proxies after meow -t err");
    assert!(core_after_bad.proxies.contains_key("Local-V3-SG"));
    assert!(!core_after_bad.proxies.contains_key("Local-Bad"));
    assert!(
        tokio::net::TcpStream::connect(("127.0.0.1", port.get()))
            .await
            .is_ok(),
        "mixed proxy port must keep accepting connections after bad reload"
    );

    // Unreadable external source file (permission denied when running non-root).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&ext_yaml, std::fs::Permissions::from_mode(0o000))
            .expect("chmod 000");
        let unreadable = std::fs::read_to_string(&ext_yaml).is_err();
        if unreadable {
            let _ = drain_events(&ev_rx);
            cmd_tx
                .try_send(UiCommand::ReloadConfig)
                .expect("send ReloadConfig on chmod 000");
            let dl_perm = tokio::time::Instant::now() + Duration::from_secs(6);
            let mut perm_toast: Option<ToastNotice> = None;
            while tokio::time::Instant::now() < dl_perm {
                while let Ok(ev) = ev_rx.try_recv() {
                    if let BackendEvent::Toast(t) = ev
                        && t.level == ToastLevel::Error
                    {
                        perm_toast = Some(t);
                    }
                }
                if perm_toast.is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let perm_toast = perm_toast.expect("expected permission denied toast");
            assert!(
                perm_toast.title.contains("无权限") && perm_toast.title.contains("已保留旧配置"),
                "unexpected permission toast: {}",
                perm_toast.title
            );
        }
        let _ = std::fs::set_permissions(&ext_yaml, std::fs::Permissions::from_mode(0o600));
    }

    // Remove external source file -> both ReloadConfig and RefreshSubscription report missing cleanly & keep proxy running.
    std::fs::remove_file(&ext_yaml).expect("remove external yaml");
    for cmd in [
        UiCommand::ReloadConfig,
        UiCommand::RefreshSubscription(sub_id.clone()),
    ] {
        let _ = drain_events(&ev_rx);
        cmd_tx.try_send(cmd).expect("send command on missing file");
        let dl_missing = tokio::time::Instant::now() + Duration::from_secs(6);
        let mut missing_toast: Option<ToastNotice> = None;
        while tokio::time::Instant::now() < dl_missing {
            while let Ok(ev) = ev_rx.try_recv() {
                if let BackendEvent::Toast(t) = ev
                    && t.level == ToastLevel::Error
                {
                    missing_toast = Some(t);
                }
            }
            if missing_toast.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let missing_toast = missing_toast.expect("expected missing source toast");
        assert!(
            missing_toast.title.contains("不存在") && missing_toast.title.contains("已保留旧配置"),
            "unexpected missing-source toast: {}",
            missing_toast.title
        );
        assert!(
            !missing_toast
                .detail
                .as_deref()
                .unwrap_or_default()
                .contains(ext_dir.path().to_string_lossy().as_ref()),
            "missing-source toast must not leak full directory path"
        );
    }

    let core_after_missing = live_client
        .proxies()
        .await
        .expect("live /proxies after missing source");
    assert!(core_after_missing.proxies.contains_key("Local-V3-SG"));
    assert!(
        tokio::net::TcpStream::connect(("127.0.0.1", port.get()))
            .await
            .is_ok(),
        "mixed proxy port must stay healthy after source removal"
    );

    cmd_tx
        .try_send(UiCommand::DeleteSubscription(sub_id.clone()))
        .expect("send DeleteSubscription");
    let dl_del = tokio::time::Instant::now() + Duration::from_secs(6);
    let mut deleted = false;
    while tokio::time::Instant::now() < dl_del {
        while let Ok(ev) = ev_rx.try_recv() {
            if let BackendEvent::Subscriptions(subs, _) = ev
                && subs.is_empty()
            {
                deleted = true;
            }
        }
        if deleted {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(deleted, "DeleteSubscription did not remove local profile");
    assert!(!dirs.profile_path(&sub_id).exists());
    assert!(!dirs.profile_source_path(&sub_id).exists());

    cmd_tx.try_send(UiCommand::Quit).expect("quit");
    tokio::time::timeout(Duration::from_secs(5), actor)
        .await
        .expect("shutdown timeout")
        .expect("actor panic");
}

#[tokio::test]
async fn live_backend_maps_subscription_expire_unix_on_add_refresh_and_restart() {
    use meowoo_platform::InMemoryCredentialStore;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().to_path_buf());
    if CoreStore::new(dirs.clone(), None).resolve_binary().is_err() {
        return;
    }
    dirs.ensure_layout().expect("layout");

    // Local loopback HTTP subscription server serving 3 sequential responses with distinct `expire` timestamps:
    // 1) expire=1800000000 -> "2027-01-15"
    // 2) expire=1831536000 -> "2028-01-15"
    // 3) expire=0          -> None (permanent / no expiry)
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind sub server");
    let sub_port = listener.local_addr().expect("sub server addr").port();
    let server_task = tokio::spawn(async move {
        let headers = [
            "upload=1048576; download=2097152; total=107374182400; expire=1800000000",
            "upload=2097152; download=4194304; total=214748364800; expire=1831536000",
            "upload=2097152; download=4194304; total=214748364800; expire=0",
        ];
        let body = "proxies:\n  - name: Expire-Test-HK\n    type: http\n    server: 127.0.0.1\n    port: 18080\nproxy-groups:\n  - name: 节点选择\n    type: select\n    proxies:\n      - Expire-Test-HK\n      - DIRECT\nrules:\n  - MATCH,节点选择\n";
        for userinfo in headers {
            let Ok((mut conn, _)) = listener.accept().await else {
                break;
            };
            let mut req_buf = [0u8; 1024];
            let _ = tokio::time::timeout(Duration::from_secs(2), conn.read(&mut req_buf)).await;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/yaml; charset=utf-8\r\nSubscription-Userinfo: {userinfo}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = conn.write_all(resp.as_bytes()).await;
            let _ = conn.shutdown().await;
        }
    });

    let (cmd_tx, cmd_rx) = async_mpsc::channel::<UiCommand>(32);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
    let sysproxy = Arc::new(SystemProxyService::new(PolicySystemProxy::from_policy(
        &SystemProxyPolicy::DisabledForIsolation {
            reason: "expire_unix integration test",
        },
    )));
    let helper_bridge = HelperBridge::new(
        HelperEndpointPolicy::DisabledForIsolation {
            reason: "expire_unix integration test",
        },
        Arc::new(MacHelperInstaller),
        false,
    );

    let actor = tokio::spawn(run_backend_with_deps(
        BackendDeps {
            dirs: dirs.clone(),
            settings: AppSettings {
                mixed_port: pick_free_port(),
                ..AppSettings::default()
            },
            allow_auto_app_update: false,
            sysproxy,
            helper: helper_bridge,
            keychain: Arc::new(InMemoryCredentialStore::default()),
            intervals: BackendIntervals::PRODUCTION,
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        cmd_rx,
        ev_tx,
        Arc::new(Mutex::new(None)),
    ));

    let start_dl = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut saw_running = false;
    while tokio::time::Instant::now() < start_dl {
        for ev in drain_events(&ev_rx) {
            if matches!(ev, BackendEvent::CoreStatus(CoreStatus::Running { .. })) {
                saw_running = true;
            }
        }
        if saw_running {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert!(saw_running, "core did not start");

    cmd_tx
        .try_send(UiCommand::AddRemoteSubscription {
            name: "Remote Expire Sub".into(),
            url: format!("http://127.0.0.1:{sub_port}/subscribe?token=test-local"),
        })
        .expect("send AddRemoteSubscription");

    let mut added_meta: Option<SubscriptionMeta> = None;
    let dl1 = tokio::time::Instant::now() + Duration::from_secs(8);
    while tokio::time::Instant::now() < dl1 {
        for ev in drain_events(&ev_rx) {
            if let BackendEvent::Subscriptions(subs, Some(active)) = ev
                && let Some(meta) = subs.into_iter().find(|s| s.id == active)
            {
                added_meta = Some(meta);
            }
        }
        if added_meta.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    let meta1 = added_meta.expect("expected Subscriptions event after AddRemoteSubscription");
    assert_eq!(meta1.used_bytes, Some(1_048_576 + 2_097_152));
    assert_eq!(meta1.total_bytes, Some(107_374_182_400));
    assert_eq!(
        meta1.expire_date.as_deref(),
        Some("2027-01-15"),
        "expire_unix=1800000000 must map to 2027-01-15 on AddRemoteSubscription"
    );

    let persisted_settings: AppSettings = serde_json::from_str(
        &std::fs::read_to_string(&dirs.settings_json).expect("read settings.json"),
    )
    .expect("parse settings.json");
    assert_eq!(
        persisted_settings
            .subscriptions
            .iter()
            .find(|s| s.id == meta1.id)
            .and_then(|s| s.expire_date.as_deref()),
        Some("2027-01-15"),
        "expire_date must persist in settings.json"
    );

    let _ = drain_events(&ev_rx);
    cmd_tx
        .try_send(UiCommand::RefreshSubscription(meta1.id.clone()))
        .expect("send first RefreshSubscription");
    let mut refreshed_meta: Option<SubscriptionMeta> = None;
    let dl2 = tokio::time::Instant::now() + Duration::from_secs(8);
    while tokio::time::Instant::now() < dl2 {
        for ev in drain_events(&ev_rx) {
            if let BackendEvent::Subscriptions(subs, _) = ev
                && let Some(meta) = subs.into_iter().find(|s| s.id == meta1.id)
                && meta.expire_date.as_deref() == Some("2028-01-15")
            {
                refreshed_meta = Some(meta);
            }
        }
        if refreshed_meta.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    let meta2 = refreshed_meta.expect("RefreshSubscription must update expire_date to 2028-01-15");
    assert_eq!(meta2.used_bytes, Some(2_097_152 + 4_194_304));
    assert_eq!(meta2.total_bytes, Some(214_748_364_800));

    let _ = drain_events(&ev_rx);
    cmd_tx
        .try_send(UiCommand::RefreshSubscription(meta1.id.clone()))
        .expect("send second RefreshSubscription");
    let mut cleared_expire = false;
    let dl3 = tokio::time::Instant::now() + Duration::from_secs(8);
    while tokio::time::Instant::now() < dl3 {
        for ev in drain_events(&ev_rx) {
            if let BackendEvent::Subscriptions(subs, _) = ev
                && let Some(meta) = subs.into_iter().find(|s| s.id == meta1.id)
                && meta.expire_date.is_none()
            {
                cleared_expire = true;
            }
        }
        if cleared_expire {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert!(
        cleared_expire,
        "RefreshSubscription with expire=0 must clear expire_date to None"
    );

    cmd_tx
        .try_send(UiCommand::CalibrateSubscriptionUsage {
            subscription_id: meta1.id.clone(),
            used_bytes: 123_456,
        })
        .expect("calibrate before delete");
    tokio::time::sleep(Duration::from_millis(120)).await;
    cmd_tx
        .try_send(UiCommand::DeleteSubscription(meta1.id.clone()))
        .expect("delete subscription");
    let dl4 = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut deleted = false;
    while tokio::time::Instant::now() < dl4 {
        for ev in drain_events(&ev_rx) {
            if let BackendEvent::Subscriptions(subs, _) = ev
                && subs.is_empty()
            {
                deleted = true;
            }
        }
        if deleted {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert!(deleted, "DeleteSubscription did not remove subscription");
    let disk_after_del: meowoo_model::TrafficLedger = serde_json::from_str(
        &std::fs::read_to_string(&dirs.traffic_ledger_json).expect("read ledger after delete"),
    )
    .expect("parse ledger after delete");
    assert!(
        !disk_after_del.subscription_usage.contains_key(&meta1.id),
        "DeleteSubscription must clean up persisted subscription_usage entry"
    );

    cmd_tx.try_send(UiCommand::Quit).expect("quit");
    tokio::time::timeout(Duration::from_secs(6), actor)
        .await
        .expect("shutdown timeout")
        .expect("actor panic");
    let _ = server_task.await;
}
