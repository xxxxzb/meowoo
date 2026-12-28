use super::*;

#[tokio::test]
async fn live_backend_edit_subscription_rename_url_update_and_rollback() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().to_path_buf());
    if CoreStore::new(dirs.clone(), None).resolve_binary().is_err() {
        eprintln!(
            "skipping live_backend_edit_subscription_rename_url_update_and_rollback: meow binary missing"
        );
        return;
    }
    dirs.ensure_layout().expect("layout");

    let sub_v1_yaml = "\
proxies:
  - { name: 'V1-HK', type: ss, server: 127.0.0.1, port: 8388, cipher: aes-128-gcm, password: secret }
proxy-groups:
  - { name: 'Proxy', type: select, proxies: ['V1-HK', 'DIRECT'] }
rules:
  - 'MATCH,Proxy'
";
    let sub_v2_yaml = "\
proxies:
  - { name: 'V2-HK', type: ss, server: 127.0.0.1, port: 8388, cipher: aes-128-gcm, password: secret }
  - { name: 'V2-JP', type: ss, server: 127.0.0.1, port: 8389, cipher: aes-128-gcm, password: secret }
proxy-groups:
  - { name: 'Proxy', type: select, proxies: ['V2-HK', 'V2-JP', 'DIRECT'] }
rules:
  - 'MATCH,Proxy'
";
    let local_yaml = "\
proxies:
  - { name: 'Local-SG', type: ss, server: 127.0.0.1, port: 8390, cipher: aes-128-gcm, password: secret }
proxy-groups:
  - { name: 'Proxy', type: select, proxies: ['Local-SG', 'DIRECT'] }
rules:
  - 'MATCH,Proxy'
";

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock subscription server");
    let sub_port = listener.local_addr().unwrap().port();
    let server_cancel = CancellationToken::new();
    let server_cancel_c = server_cancel.clone();
    let v1_body = sub_v1_yaml.to_string();
    let v2_body = sub_v2_yaml.to_string();
    let srv = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = server_cancel_c.cancelled() => break,
                accepted = listener.accept() => {
                    let Ok((mut stream, _)) = accepted else { break };
                    let v1 = v1_body.clone();
                    let v2 = v2_body.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 2048];
                        let n = tokio::io::AsyncReadExt::read(&mut stream, &mut buf)
                            .await
                            .unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let first_line = req.lines().next().unwrap_or("");
                        let resp = if first_line.contains("/v1") {
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nSubscription-Userinfo: upload=1024; download=2048; total=104857600; expire=1800000000\r\nConnection: close\r\n\r\n{}",
                                v1.len(),
                                v1
                            )
                        } else if first_line.contains("/v2") {
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nSubscription-Userinfo: upload=4096; download=8192; total=209715200; expire=1831536000\r\nConnection: close\r\n\r\n{}",
                                v2.len(),
                                v2
                            )
                        } else {
                            "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 3\r\nConnection: close\r\n\r\nbad".to_string()
                        };
                        let _ = tokio::io::AsyncWriteExt::write_all(&mut stream, resp.as_bytes()).await;
                        let _ = tokio::io::AsyncWriteExt::shutdown(&mut stream).await;
                    });
                }
            }
        }
    });

    let local_file_path = tmp.path().join("custom-local.yaml");
    std::fs::write(&local_file_path, local_yaml).expect("write local yaml");

    let mixed_port = pick_free_port();
    let (cmd_tx, cmd_rx) = async_mpsc::channel::<UiCommand>(32);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
    let sysproxy = Arc::new(SystemProxyService::new(PolicySystemProxy::from_policy(
        &SystemProxyPolicy::DisabledForIsolation {
            reason: "edit subscription integration test",
        },
    )));
    let helper = HelperBridge::new(
        HelperEndpointPolicy::DisabledForIsolation {
            reason: "edit subscription integration test",
        },
        Arc::new(MacHelperInstaller),
        false,
    );
    let keychain = Arc::new(meowoo_platform::InMemoryCredentialStore::default());
    let actor = tokio::spawn(run_backend_with_deps(
        BackendDeps {
            dirs: dirs.clone(),
            settings: AppSettings {
                mixed_port,
                ..AppSettings::default()
            },
            allow_auto_app_update: false,
            sysproxy,
            helper,
            keychain: Arc::clone(&keychain),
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

    let url_v1 = format!("http://127.0.0.1:{sub_port}/v1?token=secret-v1");
    cmd_tx
        .try_send(UiCommand::AddRemoteSubscription {
            name: "初始机场".into(),
            url: url_v1.clone(),
        })
        .expect("add v1");
    let mut sub_id: Option<String> = None;
    let dl1 = tokio::time::Instant::now() + Duration::from_secs(8);
    while tokio::time::Instant::now() < dl1 {
        for ev in drain_events(&ev_rx) {
            if let BackendEvent::Subscriptions(_, Some(active)) = ev {
                sub_id = Some(active);
            }
        }
        if sub_id.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    let sub_id = sub_id.expect("added subscription id");

    let _ = drain_events(&ev_rx);
    cmd_tx
        .try_send(UiCommand::LoadSubscriptionSource(sub_id.clone()))
        .expect("load source");
    let mut loaded = None;
    let dl_load = tokio::time::Instant::now() + Duration::from_secs(4);
    while tokio::time::Instant::now() < dl_load {
        for ev in drain_events(&ev_rx) {
            if let BackendEvent::SubscriptionSourceLoaded { id, source } = ev
                && id == sub_id
            {
                loaded = Some(source);
            }
        }
        if loaded.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(loaded, Some(Some(url_v1.clone())));

    let _ = drain_events(&ev_rx);
    cmd_tx
        .try_send(UiCommand::EditSubscription {
            id: sub_id.clone(),
            name: "改名机场".into(),
            source: None,
        })
        .expect("rename subscription");
    let mut rename_ok = false;
    let dl2 = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < dl2 {
        for ev in drain_events(&ev_rx) {
            if let BackendEvent::SubscriptionEditFinished { id, ok, .. } = ev
                && id == sub_id
            {
                rename_ok = ok;
            }
        }
        if rename_ok {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(rename_ok, "rename edit must finish ok");
    assert_eq!(
        keychain
            .load(&format!("subscription:{sub_id}"))
            .unwrap()
            .as_deref(),
        Some(url_v1.as_str())
    );

    let _ = drain_events(&ev_rx);
    let bad_url = format!("http://127.0.0.1:{sub_port}/bad?token=secret-bad");
    cmd_tx
        .try_send(UiCommand::EditSubscription {
            id: sub_id.clone(),
            name: "不应该生效".into(),
            source: Some(bad_url),
        })
        .expect("bad edit");
    let mut failed_edit = None;
    let dl3 = tokio::time::Instant::now() + Duration::from_secs(6);
    while tokio::time::Instant::now() < dl3 {
        for ev in drain_events(&ev_rx) {
            if let BackendEvent::SubscriptionEditFinished { id, ok, error } = ev
                && id == sub_id
            {
                failed_edit = Some((ok, error));
            }
        }
        if failed_edit.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let (ok_bad, err_bad) = failed_edit.expect("bad edit finished");
    assert!(!ok_bad);
    assert!(err_bad.is_some());
    assert_eq!(
        keychain
            .load(&format!("subscription:{sub_id}"))
            .unwrap()
            .as_deref(),
        Some(url_v1.as_str())
    );
    let settings_after_fail: AppSettings =
        serde_json::from_str(&std::fs::read_to_string(&dirs.settings_json).expect("read settings"))
            .expect("parse settings");
    assert_eq!(
        settings_after_fail
            .subscriptions
            .iter()
            .find(|s| s.id == sub_id)
            .map(|s| s.name.as_str()),
        Some("改名机场")
    );

    let _ = drain_events(&ev_rx);
    let url_v2 = format!("http://127.0.0.1:{sub_port}/v2?token=secret-v2");
    cmd_tx
        .try_send(UiCommand::EditSubscription {
            id: sub_id.clone(),
            name: "新机场V2".into(),
            source: Some(url_v2.clone()),
        })
        .expect("v2 edit");
    let mut updated_meta = None;
    let mut edit_v2_ok = false;
    let dl4 = tokio::time::Instant::now() + Duration::from_secs(8);
    while tokio::time::Instant::now() < dl4 {
        for ev in drain_events(&ev_rx) {
            match ev {
                BackendEvent::Subscriptions(subs, _) => {
                    if let Some(m) = subs.into_iter().find(|s| s.id == sub_id)
                        && m.name == "新机场V2"
                    {
                        updated_meta = Some(m);
                    }
                }
                BackendEvent::SubscriptionEditFinished { id, ok, .. } if id == sub_id => {
                    edit_v2_ok = ok;
                }
                _ => {}
            }
        }
        if edit_v2_ok && updated_meta.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert!(edit_v2_ok);
    let m2 = updated_meta.expect("updated meta");
    assert_eq!(m2.node_count, 2);
    assert_eq!(m2.used_bytes, Some(4096 + 8192));
    assert_eq!(m2.total_bytes, Some(209_715_200));
    assert_eq!(m2.expire_date.as_deref(), Some("2028-01-15"));
    assert_eq!(
        keychain
            .load(&format!("subscription:{sub_id}"))
            .unwrap()
            .as_deref(),
        Some(url_v2.as_str())
    );

    let _ = drain_events(&ev_rx);
    cmd_tx
        .try_send(UiCommand::EditSubscription {
            id: sub_id.clone(),
            name: "本地覆盖".into(),
            source: Some(local_file_path.to_string_lossy().into_owned()),
        })
        .expect("local edit");
    let mut local_meta = None;
    let mut edit_local_ok = false;
    let mut last_accounting: Option<meowoo_model::TrafficAccountingSummary> = None;
    let dl5 = tokio::time::Instant::now() + Duration::from_secs(8);
    while tokio::time::Instant::now() < dl5 {
        for ev in drain_events(&ev_rx) {
            match ev {
                BackendEvent::Subscriptions(subs, _) => {
                    if let Some(m) = subs.into_iter().find(|s| s.id == sub_id)
                        && m.kind == SubscriptionKind::LocalFile
                    {
                        local_meta = Some(m);
                    }
                }
                BackendEvent::SubscriptionEditFinished { id, ok, .. } if id == sub_id => {
                    edit_local_ok = ok;
                }
                BackendEvent::TrafficAccounting(summary) => {
                    last_accounting = Some(*summary);
                }
                _ => {}
            }
        }
        if edit_local_ok && local_meta.is_some() && last_accounting.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert!(edit_local_ok);
    let m3 = local_meta.expect("local meta");
    assert_eq!(m3.name, "本地覆盖");
    assert!(m3.has_local_source);
    assert_eq!(m3.source_label, "custom-local.yaml");
    assert_eq!(
        keychain.load(&format!("subscription:{sub_id}")).unwrap(),
        None,
        "old remote keychain credential must be removed when switching to local file"
    );
    assert_eq!(
        read_local_profile_source(&dirs, &sub_id),
        Some(local_file_path)
    );
    let usage_after_replace = last_accounting
        .expect("traffic accounting after source replace")
        .subscription_usages
        .get(&sub_id)
        .expect("sub usage record retained")
        .estimated_used_bytes;
    assert_eq!(
        usage_after_replace, 0,
        "replacing subscription source must clear prior provider calibration anchor"
    );

    server_cancel.cancel();
    let _ = srv.await;
    cmd_tx.try_send(UiCommand::Quit).expect("quit");
    tokio::time::timeout(Duration::from_secs(6), actor)
        .await
        .expect("shutdown timeout")
        .expect("actor panic");
}

#[tokio::test]
async fn live_backend_edit_remote_rollback_clears_new_keychain_when_prev_missing() {
    let keychain = Arc::new(meowoo_platform::InMemoryCredentialStore::default());
    if failed_remote_edit(Arc::clone(&keychain)).await.is_none() {
        return;
    }
    assert_eq!(
        keychain.load("subscription:sub-1").unwrap(),
        None,
        "failed edit rollback must remove newly stored URL when no prior credential existed"
    );
}

struct EditCredentials {
    inner: meowoo_platform::InMemoryCredentialStore,
    fail_read: bool,
    fail_restore: bool,
    writes: AtomicUsize,
}

impl CredentialStore for EditCredentials {
    fn load(&self, account: &str) -> Result<Option<String>, meowoo_platform::KeychainError> {
        if self.fail_read {
            return Err(meowoo_platform::KeychainError::Backend("locked".into()));
        }
        self.inner.load(account)
    }

    fn store(&self, account: &str, value: &str) -> Result<(), meowoo_platform::KeychainError> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        if self.fail_restore && value == "old" {
            return Err(meowoo_platform::KeychainError::Backend("denied".into()));
        }
        self.inner.store(account, value)
    }

    fn delete(&self, account: &str) -> Result<(), meowoo_platform::KeychainError> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        if self.fail_restore {
            return Err(meowoo_platform::KeychainError::Backend("denied".into()));
        }
        self.inner.delete(account)
    }
}

#[tokio::test]
async fn live_backend_edit_remote_preserves_credentials_and_reports_keychain_failures() {
    for (previous, fail_read, fail_restore, expected_error) in [
        (Some("old"), true, false, "读取系统钥匙串失败"),
        (Some("old"), false, true, "恢复原订阅链接失败"),
        (None, false, true, "恢复原订阅链接失败"),
        (Some("old"), false, false, "保存设置失败"),
    ] {
        let keychain = Arc::new(EditCredentials {
            inner: Default::default(),
            fail_read,
            fail_restore,
            writes: AtomicUsize::new(0),
        });
        if let Some(url) = previous {
            keychain.inner.store("subscription:sub-1", url).unwrap();
        }
        let Some(events) = failed_remote_edit(Arc::clone(&keychain)).await else {
            return;
        };
        assert_eq!(
            keychain.writes.load(Ordering::SeqCst),
            if fail_read { 0 } else { 2 }
        );
        if fail_restore {
            assert!(events.iter().any(|ev| matches!(
                ev,
                BackendEvent::SubscriptionEditFinished { id, ok: false, error: Some(message) }
                    if id == "sub-1" && message.contains("重新填写原订阅链接")
            )));
        } else {
            assert_eq!(
                keychain
                    .inner
                    .load("subscription:sub-1")
                    .unwrap()
                    .as_deref(),
                previous
            );
        }
        assert!(
            events
                .iter()
                .any(|ev| matches!(ev, BackendEvent::Toast(notice)
            if notice.level == ToastLevel::Error && notice.title.contains(expected_error))),
            "missing {expected_error}: {events:?}"
        );
    }
}

async fn failed_remote_edit<K: CredentialStore + 'static>(
    keychain: Arc<K>,
) -> Option<Vec<BackendEvent>> {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().to_path_buf());
    if CoreStore::new(dirs.clone(), None).resolve_binary().is_err() {
        eprintln!("skipping remote edit rollback: no meow binary installed");
        return None;
    }
    dirs.ensure_layout().expect("layout");
    let yaml_v1 = "\
proxies:
  - { name: 'V1-HK', type: ss, server: 127.0.0.1, port: 8388, cipher: aes-128-gcm, password: secret }
proxy-groups:
  - { name: 'Proxy', type: select, proxies: ['V1-HK', 'DIRECT'] }
rules:
  - 'MATCH,Proxy'
";
    let yaml_v2 = "\
proxies:
  - { name: 'V2-JP', type: ss, server: 127.0.0.1, port: 8389, cipher: aes-128-gcm, password: secret }
proxy-groups:
  - { name: 'Proxy', type: select, proxies: ['V2-JP', 'DIRECT'] }
rules:
  - 'MATCH,Proxy'
";
    std::fs::write(dirs.profile_path("sub-1"), yaml_v1).expect("seed profile");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let port = listener.local_addr().unwrap().port();
    let cancel = CancellationToken::new();
    let cancel_c = cancel.clone();
    let v2_c = yaml_v2.to_string();
    let srv = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = cancel_c.cancelled() => break,
                acc = listener.accept() => {
                    let Ok((mut s, _)) = acc else { break };
                    let b2 = v2_c.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 2048];
                        let _ = tokio::io::AsyncReadExt::read(&mut s, &mut buf).await;
                        let resp = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", b2.len(), b2);
                        let _ = tokio::io::AsyncWriteExt::write_all(&mut s, resp.as_bytes()).await;
                        let _ = tokio::io::AsyncWriteExt::shutdown(&mut s).await;
                    });
                }
            }
        }
    });
    let mixed_port = pick_free_port();
    let (cmd_tx, cmd_rx) = async_mpsc::channel::<UiCommand>(32);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
    let sysproxy = Arc::new(SystemProxyService::new(PolicySystemProxy::from_policy(
        &SystemProxyPolicy::DisabledForIsolation {
            reason: "rollback keychain cleanup test",
        },
    )));
    let helper = HelperBridge::new(
        HelperEndpointPolicy::DisabledForIsolation {
            reason: "rollback keychain cleanup test",
        },
        Arc::new(MacHelperInstaller),
        false,
    );
    let seed_settings = AppSettings {
        mixed_port,
        active_subscription_id: None,
        subscriptions: vec![SubscriptionMeta {
            id: "sub-1".into(),
            name: "Sub1".into(),
            kind: SubscriptionKind::Remote,
            source_label: "https://old.example".into(),
            ..SubscriptionMeta::default()
        }],
        ..AppSettings::default()
    };
    let actor = tokio::spawn(run_backend_with_deps(
        BackendDeps {
            dirs: dirs.clone(),
            settings: seed_settings,
            allow_auto_app_update: false,
            sysproxy,
            helper,
            keychain,
            intervals: BackendIntervals::PRODUCTION,
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        cmd_rx,
        ev_tx,
        Arc::new(Mutex::new(None)),
    ));
    let mut running = false;
    let dl = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < dl && !running {
        for ev in drain_events(&ev_rx) {
            if matches!(ev, BackendEvent::CoreStatus(CoreStatus::Running { .. })) {
                running = true;
            }
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(running);
    std::fs::create_dir_all(dirs.settings_json.join("keep")).expect("force settings save failure");
    cmd_tx
        .try_send(UiCommand::EditSubscription {
            id: "sub-1".into(),
            name: "Sub1New".into(),
            source: Some(format!("http://127.0.0.1:{port}/v2?token=leaked-new")),
        })
        .expect("send edit");
    let mut finished = None;
    let mut events = Vec::new();
    let dl2 = tokio::time::Instant::now() + Duration::from_secs(8);
    while tokio::time::Instant::now() < dl2 && finished.is_none() {
        for ev in drain_events(&ev_rx) {
            if let BackendEvent::SubscriptionEditFinished { id, ok, .. } = &ev
                && id == "sub-1"
            {
                finished = Some(*ok);
            }
            events.push(ev);
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert_eq!(finished, Some(false));
    cancel.cancel();
    let _ = srv.await;
    cmd_tx.try_send(UiCommand::Quit).expect("quit");
    let _ = actor.await;
    assert_eq!(
        std::fs::read_to_string(dirs.profile_path("sub-1")).unwrap(),
        yaml_v1
    );
    Some(events)
}
