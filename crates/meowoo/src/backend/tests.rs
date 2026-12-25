#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::HashSet;
use std::sync::atomic::AtomicUsize;

use super::*;
use meowoo_model::{CoreStatus, PAC_AUTO_CONFIG_ENDPOINT, SystemProxyConflictKind};
use meowoo_platform::{OsProxySnapshot, ProxyEndpoint};

mod live_backend_update_rules;
mod recovery;
mod subscription_import;

struct MockSystemProxy {
    snapshot: Mutex<OsProxySnapshot>,
    alive_loopback: HashSet<(String, u16)>,
    fail_with: Mutex<Option<String>>,
    fail_writes_only: Mutex<Option<String>>,
    write_delay: Duration,
    in_flight_writes: Arc<AtomicUsize>,
    max_concurrent_writes: Arc<AtomicUsize>,
    write_calls: Arc<AtomicUsize>,
}

impl MockSystemProxy {
    fn new(snapshot: OsProxySnapshot, alive_loopback: Vec<(&str, u16)>) -> Self {
        Self {
            snapshot: Mutex::new(snapshot),
            alive_loopback: alive_loopback
                .into_iter()
                .map(|(h, p)| (h.to_ascii_lowercase(), p))
                .collect(),
            fail_with: Mutex::new(None),
            fail_writes_only: Mutex::new(None),
            write_delay: Duration::ZERO,
            in_flight_writes: Arc::new(AtomicUsize::new(0)),
            max_concurrent_writes: Arc::new(AtomicUsize::new(0)),
            write_calls: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn with_write_delay(mut self, delay: Duration) -> Self {
        self.write_delay = delay;
        self
    }

    fn failing(err: &str) -> Self {
        let mock = Self::new(OsProxySnapshot::default(), vec![]);
        *mock.fail_with.lock().expect("lock fail") = Some(err.into());
        mock
    }

    fn failing_writes(snapshot: OsProxySnapshot, err: &str) -> Self {
        let mock = Self::new(snapshot, vec![]);
        *mock.fail_writes_only.lock().expect("lock fail writes") = Some(err.into());
        mock
    }

    fn snapshot(&self) -> OsProxySnapshot {
        self.snapshot.lock().expect("lock snapshot").clone()
    }

    fn set_snapshot(&self, next: OsProxySnapshot) {
        *self.snapshot.lock().expect("lock snapshot") = next;
    }

    fn check_err(&self) -> Result<(), SystemProxyError> {
        if let Some(msg) = self.fail_with.lock().expect("lock fail").clone() {
            return Err(SystemProxyError::Command(msg));
        }
        Ok(())
    }

    fn begin_write(&self) -> Result<(), SystemProxyError> {
        self.check_err()?;
        self.write_calls.fetch_add(1, Ordering::SeqCst);
        let cur = self.in_flight_writes.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_concurrent_writes.fetch_max(cur, Ordering::SeqCst);
        if !self.write_delay.is_zero() {
            std::thread::sleep(self.write_delay);
        }
        let write_err = self
            .fail_writes_only
            .lock()
            .expect("lock fail writes")
            .clone();
        self.in_flight_writes.fetch_sub(1, Ordering::SeqCst);
        if let Some(msg) = write_err {
            return Err(SystemProxyError::Command(msg));
        }
        Ok(())
    }
}

impl SystemProxyBackend for MockSystemProxy {
    fn current(&self) -> Result<OsProxySnapshot, SystemProxyError> {
        self.check_err()?;
        Ok(self.snapshot())
    }

    fn set(&self, host: &str, port: u16, _bypass: &[&str]) -> Result<(), SystemProxyError> {
        self.begin_write()?;
        let ep = ProxyEndpoint {
            enabled: true,
            host: host.into(),
            port,
        };
        self.set_snapshot(OsProxySnapshot {
            http: ep.clone(),
            https: ep.clone(),
            socks: ep,
            auto_config: false,
        });
        Ok(())
    }

    fn clear(&self, _our_port: u16) -> Result<(), SystemProxyError> {
        self.begin_write()?;
        self.set_snapshot(OsProxySnapshot::default());
        Ok(())
    }

    fn is_loopback_endpoint_alive(&self, host: &str, port: u16) -> bool {
        self.alive_loopback
            .contains(&(host.trim().to_ascii_lowercase(), port))
    }
}

fn drain_events(rx: &mpsc::Receiver<BackendEvent>) -> Vec<BackendEvent> {
    let mut out = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        out.push(ev);
    }
    out
}

fn test_emitter() -> (Arc<Emitter>, mpsc::Receiver<BackendEvent>) {
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(64);
    let waker: SharedWaker = Arc::new(Mutex::new(None));
    (Arc::new(Emitter { tx: ev_tx, waker }), ev_rx)
}

fn isolated_helper() -> HelperBridge<MacHelperInstaller> {
    HelperBridge::new(
        HelperEndpointPolicy::DisabledForIsolation {
            reason: "backend regression",
        },
        Arc::new(MacHelperInstaller),
        false,
    )
}

async fn dispatch_isolated(
    cmd: UiCommand,
    dirs: &AppDirs,
    settings: &mut AppSettings,
    credentials: &Arc<meowoo_platform::InMemoryCredentialStore>,
    jobs: &mut CoreUpdateJobs,
    emit: &Arc<Emitter>,
) {
    dispatch_isolated_with_client(cmd, dirs, settings, credentials, jobs, emit, None).await;
}

async fn dispatch_isolated_with_client(
    cmd: UiCommand,
    dirs: &AppDirs,
    settings: &mut AppSettings,
    credentials: &Arc<meowoo_platform::InMemoryCredentialStore>,
    jobs: &mut CoreUpdateJobs,
    emit: &Arc<Emitter>,
    client: Option<CoreClient>,
) {
    let mut rt = isolated_runtime(dirs, settings, credentials, emit);
    rt.client = client;
    rt.core_updates = std::mem::take(jobs);
    rt.handle_command(cmd).await;
    while let Some(result) = rt.subscriptions.tasks.join_next_with_id().await {
        if let Some(download) = rt.subscriptions.complete(result, &rt.emit) {
            rt.finish_subscription(download).await;
        }
    }
    *settings = rt.settings;
    *jobs = rt.core_updates;
}

fn isolated_runtime(
    dirs: &AppDirs,
    settings: &AppSettings,
    credentials: &Arc<meowoo_platform::InMemoryCredentialStore>,
    emit: &Arc<Emitter>,
) -> BackendRuntime<
    meowoo_platform::InMemorySystemProxy,
    MacHelperInstaller,
    meowoo_platform::InMemoryCredentialStore,
> {
    let mut machine = CoreMachine::new();
    let _ = step_supervision_running(&mut machine, "0.30.0".into(), Some(1), false);
    let (tx, _rx) = async_mpsc::channel(8);
    let service = Arc::new(SystemProxyService::new(
        meowoo_platform::InMemorySystemProxy::new(),
    ));
    BackendRuntime {
        dirs: dirs.clone(),
        store: CoreStore::new(dirs.clone(), None),
        sysproxy_coord: SysproxyCoordinator::new(service, SystemProxyState::Off),
        system_hosts_path: dirs.root.join("system-hosts.isolated"),
        system_hosts: SystemHostsSnapshot::default(),
        system_hosts_fingerprint: None,
        keychain: Arc::clone(credentials),
        settings: settings.clone(),
        active_port: settings.mixed_port,
        mode: OutboundMode::Rule,
        machine,
        managed_core: None,
        pending_under_helper: false,
        pending_core_version: None,
        helper: isolated_helper(),
        client: None,
        streams: StreamSupervisor::new(),
        accounting: TrafficAccountingRuntime::load(dirs.traffic_ledger_json.clone(), unix_now()),
        delay_test: None,
        backoff_deadline: None,
        internal_tx: tx,
        app_updater: AppUpdateRuntime::new(dirs, false, false, emit),
        core_updates: CoreUpdateJobs::default(),
        subscriptions: SubscriptionJobs::default(),
        rule_provider_refresh: None,
        shutdown: CancellationToken::new(),
        emit: Arc::clone(emit),
    }
}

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
    let mut stale = settings.clone();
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
    stale.toggle_favorite_node("B");
    stale
        .node_favorites
        .insert("deleted".into(), vec!["A".into()]);
    dispatch_isolated(
        UiCommand::SaveSettings(stale),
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
    assert!(!saved.node_favorites.contains_key("deleted"));
}

#[tokio::test]
async fn failed_settings_save_restores_authoritative_snapshot_and_reports_error() {
    let temp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(temp.path().into());
    std::fs::create_dir(&dirs.settings_json).unwrap();
    let (emit, events) = test_emitter();
    let mut settings = AppSettings::default();
    let original = settings.clone();
    dispatch_isolated(
        UiCommand::SetUpdateChannel(UpdateChannel::Alpha),
        &dirs,
        &mut settings,
        &Default::default(),
        &mut CoreUpdateJobs::default(),
        &emit,
    )
    .await;
    assert_eq!(settings, original);
    let events = drain_events(&events);
    assert!(
        events
            .iter()
            .any(|ev| matches!(ev, BackendEvent::Settings(saved) if **saved == original))
    );
    assert!(
        events
            .iter()
            .any(|ev| matches!(ev, BackendEvent::Toast(notice)
            if notice.level == ToastLevel::Error && notice.title.contains("保存设置失败")))
    );
}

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
        dialer_overrides: [("local".into(), [("Exit".into(), "Front".into())].into())].into(),
        ..Default::default()
    };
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
        UiCommand::SyncSubscriptionUsage("remote".into()),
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
async fn slow_core_download_allows_channel_change_and_rejects_stale_upgrade() {
    let temp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(temp.path().into());
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let mut settings = AppSettings {
        mixed_port: Port::try_new(listener.local_addr().unwrap().port()).unwrap(),
        ..Default::default()
    };
    let (emit, events) = test_emitter();
    let mut jobs = CoreUpdateJobs::default();
    let credentials = Arc::new(meowoo_platform::InMemoryCredentialStore::default());
    let start = UiCommand::StartCoreUpgrade {
        version: "0.31.0".into(),
        channel: UpdateChannel::Stable,
    };
    tokio::time::timeout(Duration::from_secs(3), async {
        dispatch_isolated(
            start.clone(),
            &dirs,
            &mut settings,
            &credentials,
            &mut jobs,
            &emit,
        )
        .await;
        let (_held, _) = listener.accept().await.unwrap();
        assert_eq!(jobs.downloads.len(), 1);
        assert!(
            !drain_events(&events)
                .iter()
                .any(|ev| matches!(ev, BackendEvent::Toast(_)))
        );
        dispatch_isolated(
            UiCommand::SetUpdateChannel(UpdateChannel::Alpha),
            &dirs,
            &mut settings,
            &credentials,
            &mut jobs,
            &emit,
        )
        .await;
        dispatch_isolated(start, &dirs, &mut settings, &credentials, &mut jobs, &emit).await;
    })
    .await
    .expect("download blocked the command handler");
    assert_eq!(settings.update_channel, UpdateChannel::Alpha);
    assert!(jobs.downloads.is_empty());
    assert!(
        drain_events(&events)
            .iter()
            .any(|ev| matches!(ev, BackendEvent::CoreStatus(CoreStatus::Running { .. })))
    );
}

#[tokio::test]
async fn core_upgrade_download_drives_core_machine_guards_and_recovers_if_old_core_exits() {
    let temp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(temp.path().into());
    dirs.ensure_layout().unwrap();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let settings = AppSettings {
        mixed_port: Port::try_new(listener.local_addr().unwrap().port()).unwrap(),
        ..Default::default()
    };
    let port = settings.mixed_port;
    let mode = OutboundMode::Rule;
    let mut machine = CoreMachine::new();
    let _ = step_supervision_running(&mut machine, "0.30.0".into(), Some(42), false);
    let (emit, events) = test_emitter();
    let (tx, _rx) = async_mpsc::channel(8);
    let service = Arc::new(SystemProxyService::new(
        meowoo_platform::InMemorySystemProxy::new(),
    ));
    let mut rt = BackendRuntime {
        dirs: dirs.clone(),
        store: CoreStore::new(dirs.clone(), None),
        sysproxy_coord: SysproxyCoordinator::new(service, SystemProxyState::Off),
        system_hosts_path: dirs.root.join("system-hosts.isolated"),
        system_hosts: SystemHostsSnapshot::default(),
        system_hosts_fingerprint: None,
        keychain: Arc::new(meowoo_platform::InMemoryCredentialStore::default()),
        settings,
        active_port: port,
        mode,
        machine,
        managed_core: None,
        pending_under_helper: false,
        pending_core_version: None,
        helper: isolated_helper(),
        client: None,
        streams: StreamSupervisor::new(),
        accounting: TrafficAccountingRuntime::load(dirs.traffic_ledger_json.clone(), unix_now()),
        delay_test: None,
        backoff_deadline: None,
        internal_tx: tx,
        app_updater: AppUpdateRuntime::new(&dirs, false, false, &emit),
        core_updates: CoreUpdateJobs::default(),
        subscriptions: SubscriptionJobs::default(),
        rule_provider_refresh: None,
        shutdown: CancellationToken::new(),
        emit: Arc::clone(&emit),
    };

    rt.handle_command(UiCommand::StartCoreUpgrade {
        version: "0.31.0".into(),
        channel: UpdateChannel::Stable,
    })
    .await;
    let (_held, _) = listener.accept().await.unwrap();
    assert!(
        matches!(
            rt.machine.status,
            CoreStatus::Upgrading {
                stage: UpgradeStage::Downloading,
                ..
            }
        ),
        "StartCoreUpgrade must transition CoreMachine into Upgrading(Downloading), got {:?}",
        rt.machine.status
    );
    drain_events(&events);

    rt.handle_command(UiCommand::ToggleTun).await;
    let tun_events = drain_events(&events);
    assert!(
        tun_events.iter().any(|ev| matches!(
            ev,
            BackendEvent::Toast(t) if t.title.contains("升级或回滚进行中")
        )),
        "ToggleTun must be blocked during download: {tun_events:?}"
    );

    let next_port = pick_free_port();
    rt.handle_command(UiCommand::SetMixedPort(next_port)).await;
    let port_events = drain_events(&events);
    assert!(
        port_events.iter().any(|ev| matches!(
            ev,
            BackendEvent::Toast(t) if t.title.contains("等待内核运行")
        )),
        "SetMixedPort must be blocked during download: {port_events:?}"
    );

    let exit_fx = rt.machine.step(CoreEvent::ProcessExited {
        code: Some(137),
        reason: "killed during download".into(),
    });
    assert_eq!(exit_fx, vec![CoreEffect::DisconnectStreams]);

    rt.handle_command(UiCommand::SetUpdateChannel(UpdateChannel::Alpha))
        .await;
    assert!(
        matches!(rt.machine.status, CoreStatus::Backoff { attempt: 1, .. }),
        "aborting download after pre-swap ProcessExited must enter Backoff, got {:?}",
        rt.machine.status
    );
    assert!(
        rt.backoff_deadline.is_some(),
        "Backoff transition must schedule retry timer"
    );
}

#[tokio::test]
async fn pre_swap_core_download_preserves_live_streams_across_visibility_log_level_takeover_and_abort()
 {
    use meowoo_model::LogLevel;
    use tokio::net::TcpListener;

    let control_server = MockControlWsServer::spawn().await;

    async fn wait_for_traffic_frame(events: &mpsc::Receiver<BackendEvent>) {
        let dl = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < dl {
            if drain_events(events).into_iter().any(|ev| {
                matches!(ev, BackendEvent::Traffic(sample) if sample.up == 123 && sample.down == 456)
            }) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("timed out waiting for live /traffic frame");
    }

    let full_routes = [
        ("/traffic", 1),
        ("/memory", 1),
        ("/connections", 1),
        ("/logs", 1),
    ];

    let temp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(temp.path().into());
    dirs.ensure_layout().unwrap();
    let proxy_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let settings = AppSettings {
        mixed_port: Port::try_new(proxy_listener.local_addr().unwrap().port()).unwrap(),
        ..Default::default()
    };
    let port = settings.mixed_port;
    let mode = OutboundMode::Rule;
    let mut machine = CoreMachine::new();
    let _ = step_supervision_running(&mut machine, "0.30.0".into(), Some(42), false);
    let (emit, events) = test_emitter();
    let (tx, _rx) = async_mpsc::channel(8);
    let service = Arc::new(SystemProxyService::new(
        meowoo_platform::InMemorySystemProxy::new(),
    ));
    let coord = SysproxyCoordinator::new(service, SystemProxyState::Ours { port: port.get() });
    let client = Some(CoreClient::new(
        ControlEndpoint::Tcp(control_server.addr),
        Some("test-secret".into()),
    ));
    let mut streams = StreamSupervisor::new();
    streams.taking_over = true;
    streams.reconcile(client.as_ref(), true, settings.log_level, &emit);
    control_server.wait_for_routes(&full_routes).await;
    let mut rt = BackendRuntime {
        dirs: dirs.clone(),
        store: CoreStore::new(dirs.clone(), None),
        sysproxy_coord: coord,
        system_hosts_path: dirs.root.join("system-hosts.isolated"),
        system_hosts: SystemHostsSnapshot::default(),
        system_hosts_fingerprint: None,
        keychain: Arc::new(meowoo_platform::InMemoryCredentialStore::default()),
        settings,
        active_port: port,
        mode,
        machine,
        managed_core: None,
        pending_under_helper: false,
        pending_core_version: None,
        helper: isolated_helper(),
        client,
        streams,
        accounting: TrafficAccountingRuntime::load(dirs.traffic_ledger_json.clone(), unix_now()),
        delay_test: None,
        backoff_deadline: None,
        internal_tx: tx,
        app_updater: AppUpdateRuntime::new(&dirs, false, false, &emit),
        core_updates: CoreUpdateJobs::default(),
        subscriptions: SubscriptionJobs::default(),
        rule_provider_refresh: None,
        shutdown: CancellationToken::new(),
        emit: Arc::clone(&emit),
    };

    macro_rules! send_cmd {
        ($cmd:expr) => {
            rt.handle_command($cmd).await
        };
    }

    macro_rules! finish_download {
        ($res:expr) => {
            rt.handle_core_upgrade_download_result($res).await
        };
    }

    send_cmd!(UiCommand::StartCoreUpgrade {
        version: "0.31.0".into(),
        channel: UpdateChannel::Stable,
    });
    let (_held, _) = proxy_listener.accept().await.unwrap();
    assert!(matches!(
        rt.machine.status,
        CoreStatus::Upgrading {
            stage: UpgradeStage::Downloading,
            ..
        }
    ));
    drain_events(&events);

    send_cmd!(UiCommand::SetUiVisibility {
        main_visible: false,
        popover_visible: false,
    });
    assert_eq!(
        rt.streams.active_profile(),
        StreamProfile::TrafficOnly,
        "closing window during pre-swap download while taking over must keep /traffic alive"
    );
    control_server.wait_for_routes(&[("/traffic", 1)]).await;
    wait_for_traffic_frame(&events).await;

    rt.sysproxy_coord.note_observed_state(SystemProxyState::Off);
    rt.sync_streams_taking_over();
    assert_eq!(rt.streams.active_profile(), StreamProfile::Hibernate);
    control_server.wait_for_routes(&[]).await;

    rt.sysproxy_coord
        .note_observed_state(SystemProxyState::Ours { port: port.get() });
    rt.sync_streams_taking_over();
    assert_eq!(rt.streams.active_profile(), StreamProfile::TrafficOnly);
    control_server.wait_for_routes(&[("/traffic", 1)]).await;

    send_cmd!(UiCommand::SetUiVisibility {
        main_visible: true,
        popover_visible: false,
    });
    assert_eq!(
        rt.streams.active_profile(),
        StreamProfile::Full,
        "reopening window during pre-swap download must restore full live streams"
    );
    control_server.wait_for_routes(&full_routes).await;

    send_cmd!(UiCommand::SetLogLevel(LogLevel::Debug));
    assert_eq!(
        rt.streams.active_profile(),
        StreamProfile::Full,
        "changing log level during pre-swap download must keep live streams connected"
    );
    control_server
        .wait_for_path("/logs?level=debug&format=structured")
        .await;

    send_cmd!(UiCommand::SetUpdateChannel(UpdateChannel::Alpha));
    assert!(
        rt.machine.status.is_running(),
        "canceling pre-swap download must restore Running, got {:?}",
        rt.machine.status
    );
    assert_eq!(rt.streams.active_profile(), StreamProfile::Full);
    control_server.wait_for_routes(&full_routes).await;

    send_cmd!(UiCommand::StartCoreUpgrade {
        version: "0.32.0".into(),
        channel: UpdateChannel::Alpha,
    });
    let (held_abort, _) = proxy_listener.accept().await.unwrap();
    send_cmd!(UiCommand::SetUiVisibility {
        main_visible: false,
        popover_visible: false,
    });
    assert_eq!(rt.streams.active_profile(), StreamProfile::TrafficOnly);
    control_server.wait_for_routes(&[("/traffic", 1)]).await;

    drop(held_abort);
    rt.core_updates.downloads.shutdown().await;
    finish_download!(Ok(Err("download timed out".into())));
    assert!(
        rt.machine.status.is_running(),
        "pre-swap UpgradeAborted with live core must restore Running, got {:?}",
        rt.machine.status
    );
    assert_eq!(
        rt.streams.active_profile(),
        StreamProfile::TrafficOnly,
        "UpgradeAborted while hidden with takeover active must keep /traffic connected"
    );
    control_server.wait_for_routes(&[("/traffic", 1)]).await;

    send_cmd!(UiCommand::StartCoreUpgrade {
        version: "0.33.0".into(),
        channel: UpdateChannel::Alpha,
    });
    let (held_exit, _) = proxy_listener.accept().await.unwrap();
    let exit_fx = rt.machine.step(CoreEvent::ProcessExited {
        code: Some(137),
        reason: "killed during download".into(),
    });
    assert!(!rt.machine.has_live_core());
    rt.execute_effects(exit_fx).await;
    assert_eq!(rt.streams.active_profile(), StreamProfile::Hibernate);
    control_server.wait_for_routes(&[]).await;

    send_cmd!(UiCommand::SetUiVisibility {
        main_visible: true,
        popover_visible: false,
    });
    assert_eq!(
        rt.streams.active_profile(),
        StreamProfile::Hibernate,
        "reopening window after pre-swap ProcessExited must not reconnect streams to dead core"
    );
    control_server.wait_for_routes(&[]).await;

    drop(held_exit);
    rt.core_updates.downloads.shutdown().await;
    finish_download!(Ok(Err("download timed out".into())));
    assert!(matches!(
        rt.machine.status,
        CoreStatus::Backoff { attempt: 1, .. }
    ));
    assert_eq!(rt.streams.active_profile(), StreamProfile::Hibernate);
    control_server.wait_for_routes(&[]).await;

    control_server.shutdown().await;
}

#[test]
fn settings_json_accepts_explicit_null_dns_strategy() {
    let raw = r#"{"dns_strategy": null, "dns_upstream": "https://1.1.1.1/dns-query"}"#;
    let parsed: AppSettings =
        serde_json::from_str(raw).expect("null dns_strategy must deserialize cleanly from JSON");
    assert_eq!(
        parsed.dns_strategy,
        meowoo_model::DnsConfigStrategy::Subscription
    );
    assert_eq!(parsed.dns_upstream, meowoo_model::DEFAULT_DNS_UPSTREAM);

    let explicit = r#"{"dns_strategy": "override", "dns_upstream": "https://1.1.1.1/dns-query"}"#;
    let parsed_ov: AppSettings =
        serde_json::from_str(explicit).expect("explicit override must deserialize cleanly");
    assert_eq!(
        parsed_ov.dns_strategy,
        meowoo_model::DnsConfigStrategy::Override
    );
    assert_eq!(parsed_ov.dns_upstream, "https://1.1.1.1/dns-query");
}

#[tokio::test]
async fn live_backend_failed_upgrade_restarts_current_without_rewinding_pointer() {
    let temp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(temp.path().into());
    dirs.ensure_layout().unwrap();
    let store = CoreStore::new(dirs.clone(), None);
    let Ok(binary) = store.resolve_binary() else {
        eprintln!("skipping rollback test: no meow binary installed");
        return;
    };
    let settings = AppSettings {
        mixed_port: pick_free_port(),
        ..Default::default()
    };
    let (emit, _events) = test_emitter();
    let (tx, mut rx) = async_mpsc::channel(8);
    for version in ["0.30.0", "0.31.0"] {
        let current = store.binary_path_for_version(version);
        std::fs::create_dir_all(current.parent().unwrap()).unwrap();
        std::fs::copy(&binary, &current).unwrap();
        let pointer = store.commit_version(version, "current").unwrap();
        let mut machine = CoreMachine::new();
        let _ = step_supervision_running(&mut machine, version.into(), Some(1), false);
        machine.step(CoreEvent::UpgradeRequested {
            target_version: "0.32.0".into(),
        });
        let effects = machine.step(CoreEvent::UpgradeFailed {
            reason: "candidate failed".into(),
        });
        let managed = if pointer.previous.is_some() {
            Some(ManagedCore::spawn(&binary, &dirs).unwrap())
        } else {
            None
        };
        let helper = isolated_helper();
        let client = if managed.is_some() {
            let candidate = make_core_client(&dirs, ensure_secret_file(&dirs).unwrap());
            health_check(
                &candidate,
                settings.mixed_port.get(),
                Duration::from_secs(5),
            )
            .await
            .unwrap();
            Some(candidate)
        } else {
            None
        };
        let service = Arc::new(SystemProxyService::new(
            meowoo_platform::InMemorySystemProxy::new(),
        ));
        let mut rt = BackendRuntime {
            dirs: dirs.clone(),
            store: store.clone(),
            sysproxy_coord: SysproxyCoordinator::new(service, SystemProxyState::Off),
            system_hosts_path: dirs.root.join("system-hosts.isolated"),
            system_hosts: SystemHostsSnapshot::default(),
            system_hosts_fingerprint: None,
            keychain: Arc::new(meowoo_platform::InMemoryCredentialStore::default()),
            settings: settings.clone(),
            active_port: settings.mixed_port,
            mode: OutboundMode::Rule,
            machine,
            managed_core: managed,
            pending_under_helper: false,
            pending_core_version: None,
            helper,
            client,
            streams: StreamSupervisor::new(),
            accounting: TrafficAccountingRuntime::load(
                dirs.traffic_ledger_json.clone(),
                unix_now(),
            ),
            delay_test: None,
            backoff_deadline: None,
            internal_tx: tx.clone(),
            app_updater: AppUpdateRuntime::new(&dirs, false, false, &emit),
            core_updates: CoreUpdateJobs::default(),
            subscriptions: SubscriptionJobs::default(),
            rule_provider_refresh: None,
            shutdown: CancellationToken::new(),
            emit: Arc::clone(&emit),
        };
        rt.execute_effects(effects).await;
        assert!(matches!(
            rx.try_recv().unwrap(),
            CoreEvent::RollbackSucceeded { .. }
        ));
        assert_eq!(store.read_pointer().unwrap().unwrap(), pointer);
        let mut recovered = rt.managed_core.unwrap();
        assert_eq!(recovered.binary(), store.resolve_binary().unwrap());
        recovered.stop_gracefully().await;
    }
}

async fn drive_coord_until_idle<B: SystemProxyBackend + 'static>(
    coord: &mut SysproxyCoordinator<B>,
    emit: &Emitter,
) {
    while coord.is_busy() {
        let done = tokio::time::timeout(Duration::from_secs(3), coord.done_rx.recv())
            .await
            .expect("sysproxy task timed out")
            .expect("sysproxy done channel closed");
        coord.on_task_done(done, emit);
    }
}

#[tokio::test]
async fn backend_sysproxy_matrix_covers_off_stale_active_pac_takeover_and_safe_teardown() {
    // 1. Off -> Ours -> Off
    let (emit, ev_rx) = test_emitter();
    let svc = Arc::new(SystemProxyService::new(MockSystemProxy::new(
        OsProxySnapshot::default(),
        vec![],
    )));
    let mut coord = SysproxyCoordinator::new(Arc::clone(&svc), SystemProxyState::Off);
    coord.request_toggle(17890);
    drive_coord_until_idle(&mut coord, &emit).await;
    let events = drain_events(&ev_rx);
    assert!(matches!(
        events.as_slice(),
        [BackendEvent::SystemProxy(SystemProxyState::Ours {
            port: 17890
        })]
    ));
    coord.request_toggle(17890);
    drive_coord_until_idle(&mut coord, &emit).await;
    let events = drain_events(&ev_rx);
    assert!(matches!(
        events.as_slice(),
        [BackendEvent::SystemProxy(SystemProxyState::Off)]
    ));

    // 2. Stale dead loopback leftover (127.0.0.1:7890) -> auto-replaced by 17890 with Chinese toast
    let stale_snap = OsProxySnapshot {
        http: ProxyEndpoint {
            enabled: true,
            host: "127.0.0.1".into(),
            port: 7890,
        },
        ..OsProxySnapshot::default()
    };
    let mock = MockSystemProxy::new(stale_snap, vec![]);
    let svc = Arc::new(SystemProxyService::new(mock));
    let mut coord = SysproxyCoordinator::new(
        Arc::clone(&svc),
        SystemProxyState::OtherApp {
            endpoint: "127.0.0.1:7890".into(),
        },
    );
    coord.request_toggle(17890);
    drive_coord_until_idle(&mut coord, &emit).await;
    let events = drain_events(&ev_rx);
    assert!(matches!(
        events.first(),
        Some(BackendEvent::SystemProxy(SystemProxyState::Ours {
            port: 17890
        }))
    ));
    let Some(BackendEvent::Toast(toast)) = events.get(1) else {
        panic!("expected Chinese takeover toast after replacing stale leftover");
    };
    assert_eq!(toast.level, ToastLevel::Success);
    let summary = toast.summary.as_deref().unwrap_or("");
    assert!(summary.contains("127.0.0.1:7890"));
    assert!(summary.contains("17890"));
    assert!(!summary.contains("system proxy is already controlled"));
    assert!(toast.detail.is_none());

    // 3. Active local listener (127.0.0.1:7890) -> prompt required, then force takeover -> clean Off
    let active_snap = OsProxySnapshot {
        http: ProxyEndpoint {
            enabled: true,
            host: "127.0.0.1".into(),
            port: 7890,
        },
        ..OsProxySnapshot::default()
    };
    let svc = Arc::new(SystemProxyService::new(MockSystemProxy::new(
        active_snap,
        vec![("127.0.0.1", 7890)],
    )));
    let mut coord = SysproxyCoordinator::new(
        Arc::clone(&svc),
        SystemProxyState::OtherApp {
            endpoint: "127.0.0.1:7890".into(),
        },
    );
    coord.request_toggle(17890);
    drive_coord_until_idle(&mut coord, &emit).await;
    let events = drain_events(&ev_rx);
    assert!(events.iter().any(|e| matches!(
        e,
        BackendEvent::SystemProxy(SystemProxyState::OtherApp { endpoint })
            if endpoint == "127.0.0.1:7890"
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        BackendEvent::SystemProxyTakeoverRequired(p)
            if p.endpoint == "127.0.0.1:7890"
                && p.our_port == 17890
                && p.kind == SystemProxyConflictKind::ActiveLocalProxy
    )));
    assert_eq!(
        inspect_sysproxy(&svc, 17890).await.unwrap(),
        SystemProxyState::OtherApp {
            endpoint: "127.0.0.1:7890".into()
        }
    );
    // follow_port and disable_if_ours must leave active other-app proxy untouched.
    assert_eq!(
        follow_sysproxy_port(&svc, 17890, 17891).await.unwrap(),
        SystemProxyState::OtherApp {
            endpoint: "127.0.0.1:7890".into()
        }
    );
    assert_eq!(
        disable_sysproxy_if_ours(&svc, 17890).await.unwrap(),
        SystemProxyState::OtherApp {
            endpoint: "127.0.0.1:7890".into()
        }
    );

    coord.request_force_takeover(17890);
    drive_coord_until_idle(&mut coord, &emit).await;
    let events = drain_events(&ev_rx);
    assert!(events.iter().any(|e| matches!(
        e,
        BackendEvent::SystemProxy(SystemProxyState::Ours { port: 17890 })
    )));
    assert_eq!(
        inspect_sysproxy(&svc, 17890).await.unwrap(),
        SystemProxyState::Ours { port: 17890 }
    );
    // Follow port updates ours cleanly, and disable_if_ours turns it Off (not back to 7890).
    assert_eq!(
        follow_sysproxy_port(&svc, 17890, 17891).await.unwrap(),
        SystemProxyState::Ours { port: 17891 }
    );
    assert_eq!(
        disable_sysproxy_if_ours(&svc, 17891).await.unwrap(),
        SystemProxyState::Off
    );

    // 4. PAC Auto-Config -> prompt required -> force takeover disables auto_config
    let pac_snap = OsProxySnapshot {
        http: ProxyEndpoint {
            enabled: true,
            host: "127.0.0.1".into(),
            port: 17890,
        },
        auto_config: true,
        ..OsProxySnapshot::default()
    };
    let svc = Arc::new(SystemProxyService::new(MockSystemProxy::new(
        pac_snap,
        vec![],
    )));
    let mut coord = SysproxyCoordinator::new(
        Arc::clone(&svc),
        SystemProxyState::OtherApp {
            endpoint: PAC_AUTO_CONFIG_ENDPOINT.into(),
        },
    );
    coord.request_toggle(17890);
    drive_coord_until_idle(&mut coord, &emit).await;
    let events = drain_events(&ev_rx);
    assert!(events.iter().any(|e| matches!(
        e,
        BackendEvent::SystemProxyTakeoverRequired(p)
            if p.endpoint == PAC_AUTO_CONFIG_ENDPOINT
                && p.our_port == 17890
                && p.kind == SystemProxyConflictKind::PacAutoConfig
    )));
    coord.request_force_takeover(17890);
    drive_coord_until_idle(&mut coord, &emit).await;
    let _ = drain_events(&ev_rx);
    assert_eq!(
        inspect_sysproxy(&svc, 17890).await.unwrap(),
        SystemProxyState::Ours { port: 17890 }
    );

    // 5. OS error rolls back real state and never exposes raw English SystemProxyError text
    let failing_svc = Arc::new(SystemProxyService::new(MockSystemProxy::failing(
        "networksetup: permission denied",
    )));
    let mut coord = SysproxyCoordinator::new(failing_svc, SystemProxyState::Off);
    coord.request_toggle(17890);
    drive_coord_until_idle(&mut coord, &emit).await;
    coord.request_force_takeover(17890);
    drive_coord_until_idle(&mut coord, &emit).await;
    let events = drain_events(&ev_rx);
    let rollback_count = events
        .iter()
        .filter(|e| matches!(e, BackendEvent::SystemProxy(SystemProxyState::Off)))
        .count();
    assert_eq!(rollback_count, 2, "each failure must roll back UI state");
    let toasts: Vec<_> = events
        .into_iter()
        .filter_map(|e| match e {
            BackendEvent::Toast(t) => Some(t),
            _ => None,
        })
        .collect();
    assert_eq!(toasts.len(), 2);
    for toast in toasts {
        assert_eq!(toast.level, ToastLevel::Error);
        let summary = toast.summary.as_deref().unwrap_or("");
        assert!(summary.contains("无法读写 macOS 系统代理设置"));
        assert!(!summary.contains("permission denied"));
        assert!(!summary.contains("OS command failed"));
        assert!(!summary.contains("networksetup"));
        assert!(toast.detail.is_some());
    }
}

#[tokio::test]
async fn sysproxy_coordinator_rapid_toggles_coalesce_without_reordering_or_concurrent_writes() {
    let (emit, ev_rx) = test_emitter();
    let mock = MockSystemProxy::new(OsProxySnapshot::default(), vec![])
        .with_write_delay(Duration::from_millis(60));
    let max_conc = Arc::clone(&mock.max_concurrent_writes);
    let write_calls = Arc::clone(&mock.write_calls);
    let svc = Arc::new(SystemProxyService::new(mock));
    let mut coord = SysproxyCoordinator::new(Arc::clone(&svc), SystemProxyState::Off);

    // 4 rapid clicks while in-flight (Off -> On -> Off -> On -> Off):
    // intermediate intents coalesce so only the initial Enable and final Disable execute,
    // never concurrently, and UI only observes the final authoritative Off state.
    coord.request_toggle(17890);
    coord.request_toggle(17890);
    coord.request_toggle(17890);
    coord.request_toggle(17890);
    drive_coord_until_idle(&mut coord, &emit).await;

    assert_eq!(
        max_conc.load(Ordering::SeqCst),
        1,
        "system proxy writes must never overlap concurrently"
    );
    assert!(
        write_calls.load(Ordering::SeqCst) <= 2,
        "4 rapid toggles should coalesce to at most 2 OS writes, got {}",
        write_calls.load(Ordering::SeqCst)
    );
    assert_eq!(
        inspect_sysproxy(&svc, 17890).await.unwrap(),
        SystemProxyState::Off
    );
    let events = drain_events(&ev_rx);
    assert!(
        matches!(
            events.as_slice(),
            [BackendEvent::SystemProxy(SystemProxyState::Off)]
        ),
        "stale intermediate Ours event must not leak to UI: {events:?}"
    );

    // 3 rapid clicks (Off -> On -> Off -> On): latest intent is On.
    coord.request_toggle(17890);
    coord.request_toggle(17890);
    coord.request_toggle(17890);
    drive_coord_until_idle(&mut coord, &emit).await;
    assert_eq!(
        max_conc.load(Ordering::SeqCst),
        1,
        "system proxy writes must remain single-flight"
    );
    assert_eq!(
        inspect_sysproxy(&svc, 17890).await.unwrap(),
        SystemProxyState::Ours { port: 17890 }
    );
    let events = drain_events(&ev_rx);
    assert!(
        matches!(
            events.as_slice(),
            [BackendEvent::SystemProxy(SystemProxyState::Ours {
                port: 17890
            })]
        ),
        "3 rapid toggles must converge cleanly to Ours: {events:?}"
    );
}

#[tokio::test]
async fn sysproxy_coordinator_rolls_back_real_state_on_write_failure() {
    let (emit, ev_rx) = test_emitter();

    // Failing `clear` while proxy is actually Ours must roll UI back to Ours + error toast.
    let ep = ProxyEndpoint {
        enabled: true,
        host: "127.0.0.1".into(),
        port: 17890,
    };
    let ours_snap = OsProxySnapshot {
        http: ep.clone(),
        https: ep.clone(),
        socks: ep,
        auto_config: false,
    };
    let svc = Arc::new(SystemProxyService::new(MockSystemProxy::failing_writes(
        ours_snap,
        "networksetup failed",
    )));
    let mut coord = SysproxyCoordinator::new(svc, SystemProxyState::Ours { port: 17890 });
    coord.request_toggle(17890);
    drive_coord_until_idle(&mut coord, &emit).await;
    let events = drain_events(&ev_rx);
    assert!(matches!(
        events.first(),
        Some(BackendEvent::SystemProxy(SystemProxyState::Ours {
            port: 17890
        }))
    ));
    assert!(matches!(
        events.get(1),
        Some(BackendEvent::Toast(t))
            if t.level == ToastLevel::Error && t.title == "切换系统代理失败"
    ));

    // Failing `force_takeover` while proxy belongs to OtherApp must roll UI back to OtherApp.
    let other_snap = OsProxySnapshot {
        http: ProxyEndpoint {
            enabled: true,
            host: "127.0.0.1".into(),
            port: 7897,
        },
        ..OsProxySnapshot::default()
    };
    let svc = Arc::new(SystemProxyService::new(MockSystemProxy::failing_writes(
        other_snap,
        "permission denied",
    )));
    let mut coord = SysproxyCoordinator::new(
        svc,
        SystemProxyState::OtherApp {
            endpoint: "127.0.0.1:7897".into(),
        },
    );
    coord.request_force_takeover(17890);
    drive_coord_until_idle(&mut coord, &emit).await;
    let events = drain_events(&ev_rx);
    assert!(matches!(
        events.first(),
        Some(BackendEvent::SystemProxy(SystemProxyState::OtherApp { endpoint }))
            if endpoint == "127.0.0.1:7897"
    ));
    assert!(matches!(
        events.get(1),
        Some(BackendEvent::Toast(t))
            if t.level == ToastLevel::Error && t.title == "接管系统代理失败"
    ));
}

#[tokio::test]
async fn backend_sysproxy_toggle_does_not_block_other_ui_commands() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().to_path_buf());
    dirs.ensure_layout().expect("layout");
    let settings = AppSettings {
        mixed_port: pick_free_port(),
        ..AppSettings::default()
    };
    let expected_port = settings.mixed_port.get();

    let mock = MockSystemProxy::new(OsProxySnapshot::default(), vec![])
        .with_write_delay(Duration::from_millis(280));
    let svc = Arc::new(SystemProxyService::new(mock));

    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
    let waker: SharedWaker = Arc::new(Mutex::new(None));

    let helper = HelperBridge::new(
        HelperEndpointPolicy::DisabledForIsolation {
            reason: "sysproxy unit test",
        },
        Arc::new(MacHelperInstaller),
        false,
    );
    let actor = tokio::spawn(run_backend_with_deps(
        BackendDeps {
            dirs,
            settings,
            allow_auto_app_update: false,
            sysproxy: Arc::clone(&svc),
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

    // Wait for startup ActivePort + initial SystemProxy(Off) so the main loop is live.
    let ready_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut saw_initial_sysproxy = false;
    while tokio::time::Instant::now() < ready_deadline {
        while let Ok(ev) = ev_rx.try_recv() {
            if matches!(ev, BackendEvent::SystemProxy(SystemProxyState::Off)) {
                saw_initial_sysproxy = true;
            }
        }
        if saw_initial_sysproxy {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        saw_initial_sysproxy,
        "backend did not emit initial SystemProxy"
    );

    // Trigger a slow (280ms) ToggleSystemProxy immediately followed by ToggleTun.
    let started = tokio::time::Instant::now();
    cmd_tx
        .send(UiCommand::ToggleSystemProxy)
        .expect("send toggle sysproxy");
    cmd_tx.send(UiCommand::ToggleTun).expect("send toggle tun");

    let mut tun_elapsed = None;
    let mut sysproxy_ours_elapsed = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        while let Ok(ev) = ev_rx.try_recv() {
            match ev {
                BackendEvent::Tun(TunStatus::Off) if tun_elapsed.is_none() => {
                    tun_elapsed = Some(started.elapsed());
                }
                BackendEvent::SystemProxy(SystemProxyState::Ours { port })
                    if port == expected_port && sysproxy_ours_elapsed.is_none() =>
                {
                    sysproxy_ours_elapsed = Some(started.elapsed());
                }
                _ => {}
            }
        }
        if tun_elapsed.is_some() && sysproxy_ours_elapsed.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    let tun_ms = tun_elapsed.expect("ToggleTun never replied");
    let sysproxy_ms = sysproxy_ours_elapsed.expect("ToggleSystemProxy never completed");
    assert!(
        tun_ms < sysproxy_ms && (tun_ms * 2 < sysproxy_ms || tun_ms < Duration::from_millis(250)),
        "ToggleTun ({tun_ms:?}) was blocked by slow ToggleSystemProxy ({sysproxy_ms:?})"
    );

    // Quit must drain barrier and restore system proxy cleanly to Off.
    cmd_tx.send(UiCommand::Quit).expect("send quit");
    tokio::time::timeout(Duration::from_secs(5), actor)
        .await
        .expect("backend shutdown timed out")
        .expect("backend task panicked");
    assert_eq!(
        inspect_sysproxy(&svc, expected_port).await.unwrap(),
        SystemProxyState::Off
    );
}

#[tokio::test]
async fn sysproxy_coordinator_periodic_inspect_drops_stale_result_on_generation_change_or_queued_cmd()
 {
    let (emit, ev_rx) = test_emitter();
    let svc = Arc::new(SystemProxyService::new(MockSystemProxy::new(
        OsProxySnapshot::default(),
        vec![],
    )));
    let mut coord = SysproxyCoordinator::new(Arc::clone(&svc), SystemProxyState::Off);

    // 1. Periodic inspect starts at gen=0, but a UI command is already queued when it finishes -> must drop.
    coord.request_periodic_inspect(17890);
    let (started_gen, observed) =
        tokio::time::timeout(Duration::from_secs(2), coord.inspect_rx.recv())
            .await
            .expect("inspect timed out")
            .expect("inspect channel closed");
    coord.on_periodic_inspect_done(
        started_gen,
        observed,
        true,
        InspectEmitPolicy::Always,
        &emit,
    );
    assert!(
        drain_events(&ev_rx).is_empty(),
        "periodic inspect must not emit stale SystemProxy while UI commands are queued"
    );

    // 2. Periodic inspect starts at gen=0, user clicks ToggleSystemProxy (gen=1) before inspect completes -> must drop.
    coord.request_periodic_inspect(17890);
    let (started_gen, observed) =
        tokio::time::timeout(Duration::from_secs(2), coord.inspect_rx.recv())
            .await
            .expect("inspect timed out")
            .expect("inspect channel closed");
    coord.request_toggle(17890);
    coord.on_periodic_inspect_done(
        started_gen,
        observed,
        false,
        InspectEmitPolicy::Always,
        &emit,
    );
    assert!(
        drain_events(&ev_rx).is_empty(),
        "stale periodic inspect must not overwrite an in-flight user toggle"
    );
    drive_coord_until_idle(&mut coord, &emit).await;
    assert!(matches!(
        drain_events(&ev_rx).as_slice(),
        [BackendEvent::SystemProxy(SystemProxyState::Ours {
            port: 17890
        })]
    ));

    // 3. When idle, generation matches, and no UI commands are queued -> periodic inspect emits cleanly.
    coord.request_periodic_inspect(17890);
    let (started_gen, observed) =
        tokio::time::timeout(Duration::from_secs(2), coord.inspect_rx.recv())
            .await
            .expect("inspect timed out")
            .expect("inspect channel closed");
    coord.on_periodic_inspect_done(
        started_gen,
        observed,
        false,
        InspectEmitPolicy::Always,
        &emit,
    );
    assert!(matches!(
        drain_events(&ev_rx).as_slice(),
        [BackendEvent::SystemProxy(SystemProxyState::Ours {
            port: 17890
        })]
    ));
}

#[tokio::test]
async fn sysproxy_coordinator_port_change_respects_pending_disable_and_keeps_known_state_synced() {
    let (emit, ev_rx) = test_emitter();
    let mock = MockSystemProxy::new(OsProxySnapshot::default(), vec![])
        .with_write_delay(Duration::from_millis(60));
    let svc = Arc::new(SystemProxyService::new(mock));
    let mut coord = SysproxyCoordinator::new(Arc::clone(&svc), SystemProxyState::Off);

    // User toggles On (in-flight Enable on 17890) then immediately toggles Off (pending Disable),
    // then changes mixed port to 17891 before the in-flight Enable finishes.
    coord.request_toggle(17890);
    coord.request_toggle(17890);
    coord.settle_for_port_change(17890, 17891, &emit).await;

    assert_eq!(
        inspect_sysproxy(&svc, 17891).await.unwrap(),
        SystemProxyState::Off,
        "pending Disable must not be dropped and turned into an enabled proxy on new port"
    );
    assert_eq!(*coord.known_state(), SystemProxyState::Off);
    assert!(matches!(
        drain_events(&ev_rx).as_slice(),
        [BackendEvent::SystemProxy(SystemProxyState::Off)]
    ));

    // If follow_port fails after an in-flight Enable succeeded on old_port, known_state must
    // refresh from reality instead of remaining stuck at stale pre-flight Off.
    let mock2 = MockSystemProxy::new(OsProxySnapshot::default(), vec![]);
    let svc2 = Arc::new(SystemProxyService::new(mock2));
    let mut coord2 = SysproxyCoordinator::new(Arc::clone(&svc2), SystemProxyState::Off);
    coord2.request_toggle(17890);
    coord2.settle_for_port_change(17890, 17891, &emit).await;
    assert_eq!(
        inspect_sysproxy(&svc2, 17891).await.unwrap(),
        SystemProxyState::Ours { port: 17891 }
    );
    assert_eq!(
        *coord2.known_state(),
        SystemProxyState::Ours { port: 17891 }
    );

    let ep = ProxyEndpoint {
        enabled: true,
        host: "127.0.0.1".into(),
        port: 17890,
    };
    let ours_old = OsProxySnapshot {
        http: ep.clone(),
        https: ep.clone(),
        socks: ep,
        auto_config: false,
    };
    let failing_follow = MockSystemProxy::failing_writes(ours_old, "networksetup failed");
    let svc3 = Arc::new(SystemProxyService::new(failing_follow));
    let mut coord3 = SysproxyCoordinator::new(Arc::clone(&svc3), SystemProxyState::Off);
    assert!(!coord3.settle_for_port_change(17890, 17891, &emit).await);
    assert!(ev_rx.try_iter().any(|event| matches!(
        event, BackendEvent::Toast(notice) if notice.level == ToastLevel::Error && notice.title.contains("端口")
    )));
    assert_eq!(
        *coord3.known_state(),
        SystemProxyState::OtherApp {
            endpoint: "127.0.0.1:17890".into(),
        },
        "known_state must refresh from real OS state when follow_port fails"
    );
}

#[tokio::test]
async fn sysproxy_coordinator_other_app_double_toggle_and_toggle_then_force_takeover_converge() {
    let (emit, ev_rx) = test_emitter();
    let active_snap = OsProxySnapshot {
        http: ProxyEndpoint {
            enabled: true,
            host: "127.0.0.1".into(),
            port: 7897,
        },
        ..OsProxySnapshot::default()
    };
    let mock = MockSystemProxy::new(active_snap, vec![("127.0.0.1", 7897)])
        .with_write_delay(Duration::from_millis(40));
    let svc = Arc::new(SystemProxyService::new(mock));
    let mut coord = SysproxyCoordinator::new(
        Arc::clone(&svc),
        SystemProxyState::OtherApp {
            endpoint: "127.0.0.1:7897".into(),
        },
    );

    // 1. From OtherApp, rapid double-toggle (try on -> immediately cancel) must leave OtherApp
    // untouched and emit only SystemProxy(OtherApp) without popping a stale takeover prompt.
    coord.request_toggle(17890);
    coord.request_toggle(17890);
    drive_coord_until_idle(&mut coord, &emit).await;
    let events = drain_events(&ev_rx);
    assert!(matches!(
        events.as_slice(),
        [BackendEvent::SystemProxy(SystemProxyState::OtherApp { endpoint })]
            if endpoint == "127.0.0.1:7897"
    ));
    assert_eq!(
        inspect_sysproxy(&svc, 17890).await.unwrap(),
        SystemProxyState::OtherApp {
            endpoint: "127.0.0.1:7897".into()
        }
    );

    // 2. Toggle immediately followed by ForceTakeover must converge to Ours without leaking conflict.
    coord.request_toggle(17890);
    coord.request_force_takeover(17890);
    drive_coord_until_idle(&mut coord, &emit).await;
    let events = drain_events(&ev_rx);
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, BackendEvent::SystemProxyTakeoverRequired(_))),
        "stale conflict must not surface after ForceTakeover was requested: {events:?}"
    );
    assert!(events.iter().any(|e| matches!(
        e,
        BackendEvent::SystemProxy(SystemProxyState::Ours { port: 17890 })
    )));
    assert_eq!(
        inspect_sysproxy(&svc, 17890).await.unwrap(),
        SystemProxyState::Ours { port: 17890 }
    );
}

/// Reusable isolated helper fixture: real `meow` core supervised through the real helper
/// protocol over a temp Unix socket, plus a peer-authenticated API proxy. Used by the
/// session-fidelity restart regressions so each scenario does not re-declare 200 lines.
#[cfg(unix)]
struct SessionHelperFixture {
    socket: PathBuf,
    installed: Arc<std::sync::atomic::AtomicBool>,
    cancel: CancellationToken,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

#[cfg(unix)]
impl SessionHelperFixture {
    async fn start(tmp: &std::path::Path, meow_bin: PathBuf) -> Self {
        use meowoo_helper_proto::{
            HelperRequest, HelperResponse, HelperStatus, PROTOCOL_VERSION, decode_request,
            encode_response,
        };
        use std::sync::atomic::AtomicBool;
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

        let helper_dirs = AppDirs::from_root(tmp.join("helper-root"));
        helper_dirs.ensure_layout().expect("helper layout");
        let helper_secret = ensure_secret_file(&helper_dirs).expect("helper secret");
        let socket = tmp.join("helper.sock");
        let api_sock = tmp.join("helper-api.sock");
        let installed = Arc::new(AtomicBool::new(true));
        let tun_enabled = Arc::new(AtomicBool::new(false));
        let core: Arc<tokio::sync::Mutex<Option<ManagedCore>>> =
            Arc::new(tokio::sync::Mutex::new(None));
        let cancel = CancellationToken::new();

        let mut tasks = vec![spawn_mock_helper_api_proxy(
            api_sock.clone(),
            helper_dirs.control_sock.clone(),
            helper_secret,
            cancel.clone(),
        )];

        let listener = tokio::net::UnixListener::bind(&socket).expect("bind session helper sock");
        let srv_installed = Arc::clone(&installed);
        let srv_tun = Arc::clone(&tun_enabled);
        let srv_core = Arc::clone(&core);
        let srv_dirs = helper_dirs;
        let srv_api = api_sock;
        let srv_cancel = cancel.clone();
        tasks.push(tokio::spawn(async move {
            let status =
                |running: bool, pid: Option<u32>, tun: bool, api: &std::path::Path| HelperStatus {
                    protocol_version: PROTOCOL_VERSION,
                    core_running: running,
                    core_version: Some("0.30.0".into()),
                    core_pid: pid,
                    tun_enabled: tun,
                    restart_count: 0,
                    gave_up: false,
                    control_socket_path: Some(api.display().to_string()),
                };
            loop {
                tokio::select! {
                    _ = srv_cancel.cancelled() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { continue };
                        if !srv_installed.load(Ordering::Acquire) {
                            continue;
                        }
                        let installed = Arc::clone(&srv_installed);
                        let tun_flag = Arc::clone(&srv_tun);
                        let core = Arc::clone(&srv_core);
                        let dirs = srv_dirs.clone();
                        let api = srv_api.clone();
                        let meow_bin = meow_bin.clone();
                        tokio::spawn(async move {
                            let _ = installed;
                            let (r, mut w) = stream.into_split();
                            let mut reader = BufReader::new(r);
                            let mut line = String::new();
                            if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                                return;
                            }
                            let resp = match decode_request(line.as_bytes()) {
                                Ok(HelperRequest::Ping | HelperRequest::Status) => {
                                    let mut guard = core.lock().await;
                                    let running = match guard.as_mut() {
                                        Some(c) => matches!(c.try_wait(), Ok(None)),
                                        None => false,
                                    };
                                    if !running {
                                        *guard = None;
                                        tun_flag.store(false, Ordering::Release);
                                    }
                                    HelperResponse::Ok {
                                        status: status(
                                            running,
                                            guard.as_ref().and_then(ManagedCore::pid),
                                            tun_flag.load(Ordering::Acquire) && running,
                                            &api,
                                        ),
                                    }
                                }
                                Ok(HelperRequest::ApplyCore {
                                    config_yaml,
                                    tun_enabled,
                                }) => {
                                    // Strip `tun:` so the unprivileged real `meow` starts cleanly.
                                    let mut parsed: serde_json::Value =
                                        serde_saphyr::from_str(&config_yaml).unwrap();
                                    if let Some(obj) = parsed.as_object_mut() {
                                        obj.remove("tun");
                                    }
                                    let safe_yaml = serde_saphyr::to_string(&parsed).unwrap();
                                    let mut guard = core.lock().await;
                                    let running = match guard.as_mut() {
                                        Some(c) => matches!(c.try_wait(), Ok(None)),
                                        None => false,
                                    };
                                    if running {
                                        let secret = std::fs::read_to_string(&dirs.secret_file)
                                            .unwrap_or_default()
                                            .trim()
                                            .to_string();
                                        let c = CoreClient::new(
                                            ControlEndpoint::Unix(dirs.control_sock.clone()),
                                            Some(secret),
                                        );
                                        let _ = c.reload_config_yaml(&safe_yaml).await;
                                    } else {
                                        atomic_write_private(
                                            &dirs.config_yaml,
                                            safe_yaml.as_bytes(),
                                        )
                                        .unwrap();
                                        let child =
                                            ManagedCore::spawn(&meow_bin, &dirs).unwrap();
                                        let deadline = std::time::Instant::now()
                                            + Duration::from_secs(5);
                                        while !dirs.control_sock.exists()
                                            && std::time::Instant::now() < deadline
                                        {
                                            tokio::time::sleep(Duration::from_millis(25)).await;
                                        }
                                        *guard = Some(child);
                                    }
                                    tun_flag.store(tun_enabled, Ordering::Release);
                                    HelperResponse::Ok {
                                        status: status(
                                            true,
                                            guard.as_ref().and_then(ManagedCore::pid),
                                            tun_enabled,
                                            &api,
                                        ),
                                    }
                                }
                                Ok(HelperRequest::StopCore) => {
                                    if let Some(mut c) = core.lock().await.take() {
                                        c.stop_gracefully().await;
                                    }
                                    tun_flag.store(false, Ordering::Release);
                                    HelperResponse::Ok {
                                        status: status(false, None, false, &api),
                                    }
                                }
                                _ => HelperResponse::Error {
                                    code: "bad_request".into(),
                                    message: "unsupported".into(),
                                },
                            };
                            let encoded = encode_response(&resp).unwrap();
                            let _ = w.write_all(&encoded).await;
                            let _ = w.flush().await;
                        });
                    }
                }
            }
            if let Some(mut c) = srv_core.lock().await.take() {
                c.stop_gracefully().await;
            }
        }));

        Self {
            socket,
            installed,
            cancel,
            tasks,
        }
    }

    fn bridge(&self) -> HelperBridge<SessionMockInstaller> {
        HelperBridge::new(
            HelperEndpointPolicy::IsolatedOverride(self.socket.clone()),
            Arc::new(SessionMockInstaller {
                installed: Arc::clone(&self.installed),
            }),
            true,
        )
    }

    async fn shutdown(self) {
        self.cancel.cancel();
        for t in self.tasks {
            let _ = tokio::time::timeout(Duration::from_secs(8), t).await;
        }
    }
}

#[cfg(unix)]
struct SessionMockInstaller {
    installed: Arc<std::sync::atomic::AtomicBool>,
}

#[cfg(unix)]
impl HelperServiceInstaller for SessionMockInstaller {
    fn install(
        &self,
        _req: &meowoo_platform::helper::HelperInstallRequest,
    ) -> Result<(), meowoo_platform::helper::HelperInstallError> {
        self.installed.store(true, Ordering::Release);
        Ok(())
    }
    fn uninstall(
        &self,
        _log: Option<&std::path::Path>,
    ) -> Result<(), meowoo_platform::helper::HelperInstallError> {
        self.installed.store(false, Ordering::Release);
        Ok(())
    }
}

fn pick_free_port() -> Port {
    // Allocate from a dedicated non-ephemeral range (below macOS's 49152..=65535 ephemeral pool)
    // using a process-wide atomic cursor seeded by PID so concurrent tests never collide with each
    // other or with OS ephemeral client sockets.
    use std::sync::atomic::AtomicU16;
    const BASE: u16 = 24000;
    const SPAN: u16 = 20000;
    static NEXT: AtomicU16 = AtomicU16::new(0);

    let seed = std::process::id().wrapping_mul(131) % u32::from(SPAN);
    for _ in 0..SPAN {
        let step = u32::from(NEXT.fetch_add(1, Ordering::Relaxed));
        if let Ok(offset) = u16::try_from((seed + step) % u32::from(SPAN)) {
            let candidate = BASE + offset;
            if let Ok(sock) = std::net::TcpListener::bind(("127.0.0.1", candidate)) {
                drop(sock);
                return Port::try_new(candidate).expect("test port >= 1024");
            }
        }
    }

    let sock = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind ephemeral port");
    let port = sock.local_addr().expect("local addr").port();
    drop(sock);
    Port::try_new(port).expect("ephemeral port >= 1024")
}

/// OS proxy backend whose writes take far longer than the assertion window, so only the
/// *immediate* intent persistence can satisfy the check below.
struct SlowSystemProxy {
    snapshot: Mutex<OsProxySnapshot>,
    delay: Duration,
}

impl SystemProxyBackend for SlowSystemProxy {
    fn current(&self) -> Result<OsProxySnapshot, SystemProxyError> {
        Ok(self.snapshot.lock().expect("lock slow snapshot").clone())
    }

    fn set(&self, host: &str, port: u16, _bypass: &[&str]) -> Result<(), SystemProxyError> {
        std::thread::sleep(self.delay);
        let ep = ProxyEndpoint {
            enabled: true,
            host: host.into(),
            port,
        };
        *self.snapshot.lock().expect("lock slow snapshot") = OsProxySnapshot {
            http: ep.clone(),
            https: ep.clone(),
            socks: ep,
            auto_config: false,
        };
        Ok(())
    }

    fn clear(&self, _our_port: u16) -> Result<(), SystemProxyError> {
        std::thread::sleep(self.delay);
        *self.snapshot.lock().expect("lock slow snapshot") = OsProxySnapshot::default();
        Ok(())
    }

    fn is_loopback_endpoint_alive(&self, _host: &str, _port: u16) -> bool {
        false
    }
}

/// Quitting right after toggling must not leave a stale expectation on disk: the intent is
/// persisted while handling the command, before the (slow) OS write settles.
#[cfg(unix)]
#[tokio::test]
async fn toggle_system_proxy_persists_the_intent_before_the_os_write_settles() {
    use std::sync::atomic::AtomicBool;

    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().to_path_buf());
    dirs.ensure_layout().expect("layout");
    let settings = AppSettings {
        mixed_port: pick_free_port(),
        ..AppSettings::default()
    };
    assert_eq!(settings.last_session_sysproxy_enabled, None);
    save_settings(&dirs, &settings).unwrap();

    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
    let sysproxy = Arc::new(SystemProxyService::new(SlowSystemProxy {
        snapshot: Mutex::new(OsProxySnapshot::default()),
        delay: Duration::from_secs(2),
    }));
    let helper = HelperBridge::new(
        HelperEndpointPolicy::DisabledForIsolation {
            reason: "intent persistence test",
        },
        Arc::new(SessionMockInstaller {
            installed: Arc::new(AtomicBool::new(false)),
        }),
        false,
    );
    let actor = tokio::spawn(run_backend_with_deps(
        BackendDeps {
            dirs: dirs.clone(),
            settings,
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
        Arc::new(Mutex::new(None)),
    ));

    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    let mut started = false;
    while tokio::time::Instant::now() < deadline && !started {
        while let Ok(ev) = ev_rx.try_recv() {
            if matches!(ev, BackendEvent::ActivePort(_)) {
                started = true;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(started, "backend must report its active port");

    cmd_tx
        .send(UiCommand::ToggleSystemProxy)
        .expect("toggle system proxy");

    // The OS write takes 2s; require the intent on disk well before that.
    let mut persisted = None;
    let deadline = tokio::time::Instant::now() + Duration::from_millis(800);
    while tokio::time::Instant::now() < deadline {
        if let Ok(raw) = std::fs::read_to_string(&dirs.settings_json)
            && let Ok(parsed) = serde_json::from_str::<AppSettings>(&raw)
            && parsed.last_session_sysproxy_enabled == Some(true)
        {
            persisted = Some(true);
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(
        persisted,
        Some(true),
        "toggling must persist the intent immediately, not only after the OS write settles"
    );

    cmd_tx.send(UiCommand::Quit).expect("quit");
    tokio::time::timeout(Duration::from_secs(20), actor)
        .await
        .expect("shutdown timeout")
        .expect("backend panic");
}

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
        tx,
        waker: Arc::new(Mutex::new(None)),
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
    // Once space opens up, the exact same snapshot retries and succeeds.
    assert!(emit_memory_if_changed(&mut last, fallback, &emit));
    assert_eq!(last, Some(fallback));
}

#[tokio::test]
async fn live_backend_starts_real_meow_streams_traffic_handles_commands_and_quits_cleanly() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().to_path_buf());
    if CoreStore::new(dirs.clone(), None).resolve_binary().is_err() {
        return;
    }
    dirs.ensure_layout().expect("layout");

    let settings = AppSettings {
        mixed_port: pick_free_port(),
        ..AppSettings::default()
    };

    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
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
                reason: "live backend test",
            },
            sysproxy_policy: SystemProxyPolicy::DisabledForIsolation {
                reason: "live backend test",
            },
            system_hosts_path: dirs.root.join("isolated-etc-hosts"),
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        cmd_rx,
        ev_tx,
        waker,
    ));

    let mut saw_running = false;
    let mut saw_caps = false;
    let mut saw_proxies = false;
    let mut saw_traffic = false;
    let mut saw_dual_memory = false;
    let mut saw_dns_answer = false;
    let mut saw_global_mode = false;
    let mut sent_cmds = false;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(12);
    while tokio::time::Instant::now() < deadline {
        while let Ok(ev) = ev_rx.try_recv() {
            match ev {
                BackendEvent::CoreStatus(CoreStatus::Running { version, .. }) => {
                    let parsed = meowoo_model::CoreVersion::parse_api_version(&version)
                        .expect("valid CoreVersion");
                    assert_eq!(parsed.major, 0);
                    assert!(parsed.minor >= 30);
                    saw_running = true;
                    if !sent_cmds {
                        sent_cmds = true;
                        cmd_tx
                            .send(UiCommand::SetMode(OutboundMode::Global))
                            .expect("send mode");
                        cmd_tx
                            .send(UiCommand::QueryDns("localhost".into()))
                            .expect("send dns query");
                    }
                }
                BackendEvent::Capabilities { capabilities, .. } => {
                    assert!(capabilities.statistics);
                    assert!(capabilities.rules_disable);
                    assert!(capabilities.dns_results);
                    assert!(!capabilities.dns_cache_stats);
                    saw_caps = true;
                }
                BackendEvent::Proxies(proxies) => {
                    assert_eq!(
                        proxies.leaf_node_count(),
                        0,
                        "bootstrap config without subscriptions must report 0 leaf nodes"
                    );
                    saw_proxies = true;
                }
                BackendEvent::Traffic(_) => {
                    saw_traffic = true;
                }
                BackendEvent::ProcessMemory(mem) => {
                    if let (Some(client), Some(core)) = (mem.client_bytes, mem.core_bytes) {
                        assert!(
                            (256 * 1024..8 * 1024 * 1024 * 1024).contains(&client),
                            "client memory out of plausible byte range: {client}"
                        );
                        assert!(
                            (256 * 1024..8 * 1024 * 1024 * 1024).contains(&core),
                            "core memory out of plausible byte range: {core}"
                        );
                        saw_dual_memory = true;
                    }
                }
                BackendEvent::Config(cfg) => {
                    if OutboundMode::parse_lenient(&cfg.mode) == OutboundMode::Global {
                        saw_global_mode = true;
                    }
                }
                BackendEvent::DnsQueryAnswer(ans) => {
                    assert_eq!(ans.name, "localhost");
                    saw_dns_answer = true;
                }
                _ => {}
            }
        }
        if saw_running
            && saw_caps
            && saw_proxies
            && saw_traffic
            && saw_dual_memory
            && saw_dns_answer
            && saw_global_mode
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    assert!(saw_running, "backend never reported CoreStatus::Running");
    assert!(saw_caps, "backend never probed CoreCapabilities");
    assert!(saw_proxies, "backend never loaded /proxies snapshot");
    assert!(
        saw_traffic,
        "backend never received live /traffic WebSocket sample"
    );
    assert!(
        saw_dual_memory,
        "backend never emitted live dual ProcessMemory (client + core)"
    );
    assert!(
        saw_global_mode,
        "UiCommand::SetMode(Global) must emit BackendEvent::Config with global mode so resident IPC/tray stay synced"
    );
    assert!(saw_dns_answer, "backend never answered UiCommand::QueryDns");

    cmd_tx.send(UiCommand::Quit).expect("send quit");
    tokio::time::timeout(Duration::from_secs(5), actor)
        .await
        .expect("backend shutdown timed out")
        .expect("backend task panicked");

    assert!(
        !dirs.pid_file.exists(),
        "meow.pid was not cleaned up on quit"
    );
    assert!(
        !dirs.control_sock.exists(),
        "controller.sock was not cleaned up on quit"
    );
}

#[tokio::test]
async fn live_backend_rebinds_mixed_port_imports_uri_rejects_broken_and_deletes() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().to_path_buf());
    if CoreStore::new(dirs.clone(), None).resolve_binary().is_err() {
        return;
    }
    dirs.ensure_layout().expect("layout");

    let port_a = pick_free_port();
    let port_b = pick_free_port();
    let settings = AppSettings {
        mixed_port: port_a,
        ..AppSettings::default()
    };

    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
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
                reason: "live backend test",
            },
            sysproxy_policy: SystemProxyPolicy::DisabledForIsolation {
                reason: "live backend test",
            },
            system_hosts_path: dirs.root.join("isolated-etc-hosts"),
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        cmd_rx,
        ev_tx,
        waker,
    ));

    // Wait for Running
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
    assert!(running, "core did not start");

    // 1. Test real mixed-port rebinding via restart + dial check + refreshed new-PID dual memory
    cmd_tx
        .send(UiCommand::SetMixedPort(port_b))
        .expect("send port");
    let port_deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    let mut port_synced = false;
    let mut saw_post_rebind_memory = false;
    while tokio::time::Instant::now() < port_deadline {
        while let Ok(ev) = ev_rx.try_recv() {
            match ev {
                BackendEvent::Config(cfg) if cfg.mixed_port == port_b.get() => {
                    port_synced = true;
                }
                BackendEvent::ProcessMemory(mem)
                    if port_synced
                        && mem.client_bytes.is_some_and(|b| b >= 256 * 1024)
                        && mem.core_bytes.is_some_and(|b| b >= 256 * 1024) =>
                {
                    saw_post_rebind_memory = true;
                }
                _ => {}
            }
        }
        if port_synced && saw_post_rebind_memory {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(port_synced, "SetMixedPort did not emit synced Config");
    assert!(
        saw_post_rebind_memory,
        "SetMixedPort restart did not sample dual memory for the newly spawned core PID"
    );
    assert!(
        tokio::net::TcpStream::connect(("127.0.0.1", port_b.get()))
            .await
            .is_ok(),
        "meow did not actually bind new mixed port"
    );

    // 2. Reject invalid subscription without writing settings.json
    cmd_tx
        .send(UiCommand::AddProxyLinks {
            name: "Bad".into(),
            content: "not valid yaml or uri :::".into(),
        })
        .expect("send bad");

    // 3. Import valid trojan:// node link, verify proxy loads, then delete it
    cmd_tx
        .send(UiCommand::AddProxyLinks {
            name: "My Node".into(),
            content: "trojan://pw@example.com:443#当前流量：31.77G%20/%20150.00G\ntrojan://pw@example.com:443?sni=example.com#JP%20Test".into(),
        })
        .expect("send valid uri");

    let sub_deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    let mut imported_id: Option<String> = None;
    let mut saw_node = false;
    while tokio::time::Instant::now() < sub_deadline {
        while let Ok(ev) = ev_rx.try_recv() {
            match ev {
                BackendEvent::Subscriptions(subs, active) => {
                    assert!(
                        !subs.iter().any(|s| s.name == "Bad"),
                        "invalid profile leaked"
                    );
                    if let Some(sub) = subs.iter().find(|s| s.name == "My Node") {
                        assert_eq!(sub.node_count, 1);
                        assert_eq!(active.as_deref(), Some(sub.id.as_str()));
                        imported_id = Some(sub.id.clone());
                    }
                }
                BackendEvent::Proxies(p) if p.proxies.contains_key("JP Test") => {
                    assert!(!p.proxies.keys().any(|name| name.contains("当前流量")));
                    saw_node = true;
                }
                _ => {}
            }
        }
        if imported_id.is_some() && saw_node {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let sub_id = imported_id.expect("valid trojan URI was not imported");
    assert!(saw_node, "imported node JP Test did not appear in /proxies");

    cmd_tx
        .send(UiCommand::AppendRule {
            request_id: 78,
            subscription_id: Some(sub_id.clone()),
            rule: "DOMAIN,rollback.test,DIRECT".into(),
        })
        .unwrap();
    let revision = wait_edited_revision(&ev_rx, Some(&sub_id), |rules| {
        rules.first().is_some_and(|r| r.payload == "rollback.test")
    })
    .await;
    cmd_tx
        .send(UiCommand::ToggleRule {
            revision,
            index: 0,
            disabled: true,
        })
        .unwrap();
    let old_rules = tokio::time::timeout(Duration::from_secs(6), async {
        loop {
            for event in drain_events(&ev_rx) {
                if let BackendEvent::Rules(snapshot) = event
                    && snapshot
                        .rules
                        .first()
                        .is_some_and(|rule| rule.payload == "rollback.test" && rule.extra.disabled)
                {
                    return rule_summary(&snapshot);
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("rule was not disabled before delete");
    let old_config = std::fs::read(&dirs.config_yaml).unwrap();
    let old_settings = std::fs::read(&dirs.settings_json).unwrap();
    let settings_bak = dirs.root.join("settings.json.bak");
    std::fs::rename(&dirs.settings_json, &settings_bak).unwrap();
    std::os::unix::fs::symlink(&settings_bak, &dirs.settings_json).unwrap();
    cmd_tx
        .send(UiCommand::DeleteSubscription(sub_id.clone()))
        .unwrap();
    tokio::time::timeout(Duration::from_secs(6), async {
        loop {
            if drain_events(&ev_rx).iter().any(|event| {
                matches!(event, BackendEvent::Toast(notice)
                    if notice.level == ToastLevel::Error && notice.title.contains("已撤销变更"))
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("missing persistence failure");
    assert!(dirs.profile_path(&sub_id).exists());
    assert_eq!(std::fs::read(&dirs.settings_json).unwrap(), old_settings);
    assert_eq!(std::fs::read(&dirs.config_yaml).unwrap(), old_config);
    let client = make_core_client(&dirs, ensure_secret_file(&dirs).unwrap());
    assert_eq!(rule_summary(&client.rules().await.unwrap()), old_rules);
    assert!(
        client
            .proxies()
            .await
            .unwrap()
            .proxies
            .contains_key("JP Test")
    );
    std::fs::remove_file(&dirs.settings_json).unwrap();
    std::fs::rename(&settings_bak, &dirs.settings_json).unwrap();

    // 4. Delete subscription
    cmd_tx
        .send(UiCommand::DeleteSubscription(sub_id.clone()))
        .expect("send delete");
    let del_deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    let mut deleted = false;
    while tokio::time::Instant::now() < del_deadline {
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
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(deleted, "DeleteSubscription did not remove subscription");
    assert!(!dirs.profile_path(&sub_id).exists());

    cmd_tx.send(UiCommand::Quit).expect("quit");
    tokio::time::timeout(Duration::from_secs(5), actor)
        .await
        .expect("shutdown timeout")
        .expect("actor panic");
}

#[test]
fn settings_json_defaults_auto_check_app_update_to_true_and_rollback_notice_is_consumed() {
    let parsed: AppSettings = serde_json::from_str("{}").expect("empty json defaults");
    assert!(parsed.auto_check_app_update);
    let disabled: AppSettings =
        serde_json::from_str(r#"{"auto_check_app_update":false}"#).expect("explicit false");
    assert!(!disabled.auto_check_app_update);

    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().to_path_buf());
    dirs.ensure_layout().expect("layout");
    let notice_path = dirs.root.join(ROLLBACK_NOTICE_FILENAME);
    let notice = meowoo_platform::app_update::RollbackNotice {
        failed_version: "0.3.0".into(),
        reason: "新版本提前退出".into(),
        recorded_at_unix: 1_764_640_000,
    };
    std::fs::write(&notice_path, serde_json::to_vec(&notice).unwrap()).expect("write notice");

    let (emit, ev_rx) = test_emitter();
    let runtime = AppUpdateRuntime::new(&dirs, false, true, &emit);
    assert!(!notice_path.exists(), "rollback notice must be consumed");
    assert!(matches!(
        runtime.machine.status,
        meowoo_model::AppUpdateStatus::Failed {
            stage: AppUpdateFailureStage::Install,
            ..
        }
    ));
    let events = drain_events(&ev_rx);
    assert!(events.iter().any(|e| matches!(
        e,
        BackendEvent::AppUpdateStatus(meowoo_model::AppUpdateStatus::Failed {
            stage: AppUpdateFailureStage::Install,
            ..
        })
    )));
    assert!(events.iter().any(|e| matches!(
            e,
            BackendEvent::Toast(t) if t.level == ToastLevel::Error && t.title.contains("0.3.0") && t.title.contains("回滚")
        )));

    // When `update-rollback.json` is absent, `MEOWOO_UPDATE_ROLLED_BACK` env fallback still
    // surfaces the rollback error and suppresses silent re-checks/re-downloads for 0.3.0.
    let (emit_env, ev_rx_env) = test_emitter();
    let mut runtime_env =
        AppUpdateRuntime::new_with_rollback_env(&dirs, false, true, Some("0.3.0"), &emit_env);
    assert_eq!(runtime_env.machine.suppressed_auto_version(), Some("0.3.0"));
    assert!(matches!(
        runtime_env.machine.status,
        meowoo_model::AppUpdateStatus::Failed {
            stage: AppUpdateFailureStage::Install,
            ..
        }
    ));
    assert!(
        runtime_env
            .machine
            .step(AppUpdateEvent::CheckRequested { manual: false })
            .is_empty(),
        "silent auto-check must not wipe visible rollback error"
    );
    assert!(matches!(
        runtime_env.machine.status,
        meowoo_model::AppUpdateStatus::Failed {
            stage: AppUpdateFailureStage::Install,
            ..
        }
    ));
    let env_events = drain_events(&ev_rx_env);
    assert!(env_events.iter().any(|e| matches!(
            e,
            BackendEvent::Toast(t) if t.level == ToastLevel::Error && t.title.contains("0.3.0") && t.title.contains("回滚")
        )));
}

#[test]
fn settings_json_legacy_fallback_and_theme_roundtrip() {
    use meowoo_model::ThemePreference;

    // Legacy JSON containing removed `color_theme` must deserialize cleanly.
    let legacy_json = r#"{
            "theme": "light",
            "color_theme": "aurora-mist",
            "mixed_port": 7890,
            "allow_lan": false,
            "dns_mode": "fake-ip",
            "dns_upstream": "https://1.1.1.1/dns-query",
            "log_level": "info"
        }"#;
    let parsed: AppSettings =
        serde_json::from_str(legacy_json).expect("legacy settings JSON must deserialize");
    assert_eq!(parsed.theme, ThemePreference::Light);
    assert_eq!(
        parsed.dns_strategy,
        meowoo_model::DnsConfigStrategy::Subscription
    );
    assert!(!parsed.ipv6);
    assert_eq!(parsed.dns_upstream, meowoo_model::DEFAULT_DNS_UPSTREAM);

    // Explicit `dns_strategy` preserves a user-chosen `1.1.1.1` upstream verbatim.
    let explicit_json = r#"{
            "dns_strategy": "override",
            "dns_upstream": "https://1.1.1.1/dns-query"
        }"#;
    let explicit: AppSettings =
        serde_json::from_str(explicit_json).expect("explicit settings JSON must deserialize");
    assert_eq!(
        explicit.dns_strategy,
        meowoo_model::DnsConfigStrategy::Override
    );
    assert_eq!(explicit.dns_upstream, "https://1.1.1.1/dns-query");

    // Round-trip across disk save/load for all 3 ThemePreferences.
    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().to_path_buf());
    dirs.ensure_layout().expect("layout");
    for theme in [
        ThemePreference::System,
        ThemePreference::Dark,
        ThemePreference::Light,
    ] {
        let expected = AppSettings {
            theme,
            ..AppSettings::default()
        };
        save_settings(&dirs, &expected).unwrap();
        let reloaded = crate::load_settings_with_env(&dirs, false, None);
        assert_eq!(reloaded.theme, theme);
        assert_eq!(reloaded, expected);
    }
}

/// Session fidelity across the three real restart paths: cold open, app restart, and
/// app-update restart. Each scenario must come back on the SAME saved mixed port with the
/// SAME desired TUN and system-proxy state as the previous session.
#[cfg(unix)]
#[tokio::test]
async fn live_backend_session_port_tun_and_sysproxy_survive_open_restart_and_update_restart() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().join("app"));
    dirs.ensure_layout().expect("layout");
    let Ok(real_meow) = CoreStore::new(dirs.clone(), None).resolve_binary() else {
        eprintln!("skipping session fidelity test: no meow binary installed");
        return;
    };
    let real_meow = std::fs::canonicalize(&real_meow).unwrap_or(real_meow);
    let fixture = SessionHelperFixture::start(tmp.path(), real_meow).await;
    let saved_port = pick_free_port();

    // Shared in-memory OS proxy so the state survives "restarts" like the real OS does.
    let os_proxy = Arc::new(SystemProxyService::new(
        meowoo_platform::InMemorySystemProxy::new(),
    ));

    /// Runs one backend session until `probe` is satisfied, then quits it cleanly.
    async fn run_session(
        dirs: &AppDirs,
        settings: AppSettings,
        os_proxy: Arc<SystemProxyService<meowoo_platform::InMemorySystemProxy>>,
        helper: HelperBridge<SessionMockInstaller>,
        enable_tun_and_proxy: bool,
    ) -> (Port, SystemProxyState, bool, OutboundMode, Vec<ToastNotice>) {
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
        let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
        let actor = tokio::spawn(run_backend_with_deps(
            BackendDeps {
                dirs: dirs.clone(),
                settings,
                allow_auto_app_update: false,
                sysproxy: os_proxy,
                helper,
                keychain: Arc::new(PlatformKeychain),
                intervals: BackendIntervals::PRODUCTION,
                on_before_app_update_handoff: None,
                shutdown: CancellationToken::new(),
            },
            cmd_rx,
            ev_tx,
            Arc::new(Mutex::new(None)),
        ));

        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let mut port = None;
        let mut proxy = SystemProxyState::Off;
        let mut tun_active = false;
        let mut running = false;
        let mut observed_mode = OutboundMode::Rule;
        let mut toasts = Vec::new();
        let mut toggled = !enable_tun_and_proxy;
        while tokio::time::Instant::now() < deadline {
            while let Ok(ev) = ev_rx.try_recv() {
                match ev {
                    BackendEvent::ActivePort(p) => port = Some(p),
                    BackendEvent::SystemProxy(st) => proxy = st,
                    BackendEvent::Tun(TunStatus::Running) => tun_active = true,
                    BackendEvent::Tun(TunStatus::Off) => tun_active = false,
                    BackendEvent::CoreStatus(CoreStatus::Running { .. }) => running = true,
                    BackendEvent::Config(cfg) => {
                        observed_mode = OutboundMode::parse_lenient(&cfg.mode);
                    }
                    BackendEvent::Toast(t) => toasts.push(t),
                    _ => {}
                }
            }
            if !toggled && running {
                cmd_tx.send(UiCommand::ToggleTun).expect("tun on");
                cmd_tx.send(UiCommand::ToggleSystemProxy).expect("proxy on");
                cmd_tx
                    .send(UiCommand::SetMode(OutboundMode::Global))
                    .expect("mode global");
                toggled = true;
            }
            let settled = port.is_some()
                && if enable_tun_and_proxy {
                    toggled
                        && tun_active
                        && proxy.is_ours()
                        && observed_mode == OutboundMode::Global
                } else {
                    running
                        && tun_active
                        && proxy.is_ours()
                        && observed_mode == OutboundMode::Global
                };
            if settled {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let port = port.expect("ActivePort must be emitted");
        assert!(
            tun_active,
            "session must end with the desired TUN state active"
        );
        assert!(
            proxy.is_ours(),
            "session must end with the system proxy owned by us"
        );
        assert_eq!(
            observed_mode,
            OutboundMode::Global,
            "session must observe Global outbound mode"
        );

        cmd_tx.send(UiCommand::Quit).expect("quit");
        tokio::time::timeout(Duration::from_secs(20), actor)
            .await
            .expect("session shutdown timeout")
            .expect("session panic");
        (port, proxy, tun_active, observed_mode, toasts)
    }

    fn reload(dirs: &AppDirs) -> AppSettings {
        serde_json::from_str(
            &std::fs::read_to_string(&dirs.settings_json).expect("read settings.json"),
        )
        .expect("parse settings.json")
    }

    let initial = AppSettings {
        mixed_port: saved_port,
        ..AppSettings::default()
    };
    save_settings(&dirs, &initial).unwrap();
    let (port1, proxy1, tun1, mode1, toasts1) = run_session(
        &dirs,
        reload(&dirs),
        Arc::clone(&os_proxy),
        fixture.bridge(),
        true,
    )
    .await;
    assert_eq!(port1, saved_port, "cold open must use the saved port");
    assert!(tun1 && proxy1.is_ours() && mode1 == OutboundMode::Global);
    assert!(
        !toasts1.iter().any(|t| t.title.contains("已被占用")),
        "cold open must not emit port-occupied toast: {toasts1:?}"
    );
    let after1 = reload(&dirs);
    assert_eq!(after1.last_session_tun_enabled, Some(true));
    assert_eq!(after1.last_session_sysproxy_enabled, Some(true));
    assert_eq!(
        after1.last_session_outbound_mode,
        Some(OutboundMode::Global)
    );
    assert_eq!(
        after1.mixed_port, saved_port,
        "saved port must never be rewritten"
    );

    assert!(
        is_loopback_port_free(saved_port.get()),
        "teardown must release the saved port before the next session starts"
    );
    let (port2, proxy2, tun2, mode2, toasts2) = run_session(
        &dirs,
        reload(&dirs),
        Arc::clone(&os_proxy),
        fixture.bridge(),
        false,
    )
    .await;
    assert_eq!(port2, saved_port, "app restart must keep the saved port");
    assert!(tun2, "app restart must restore the desired TUN state");
    assert!(
        proxy2.is_ours(),
        "app restart must restore the desired system proxy state"
    );
    assert_eq!(
        mode2,
        OutboundMode::Global,
        "app restart must restore Global mode"
    );
    assert!(
        !toasts2.iter().any(|t| t.title.contains("已被占用")),
        "app restart must not emit port-occupied toast: {toasts2:?}"
    );

    let (port3, proxy3, tun3, mode3, toasts3) = run_session(
        &dirs,
        reload(&dirs),
        Arc::clone(&os_proxy),
        fixture.bridge(),
        false,
    )
    .await;
    assert_eq!(port3, saved_port, "update restart must keep the saved port");
    assert!(tun3, "update restart must restore TUN");
    assert!(proxy3.is_ours(), "update restart must restore system proxy");
    assert_eq!(
        mode3,
        OutboundMode::Global,
        "update restart must restore Global mode"
    );
    assert!(
        !toasts3.iter().any(|t| t.title.contains("已被占用")),
        "update restart must not emit port-occupied toast: {toasts3:?}"
    );

    fixture.shutdown().await;
}

#[test]
fn settings_json_session_expectations_roundtrip_migrate_and_stay_omitted_by_default() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().to_path_buf());
    dirs.ensure_layout().expect("layout");

    // Expectations written by this version reload unchanged across a real settings.json.
    let with_expectations = AppSettings {
        last_session_tun_enabled: Some(true),
        last_session_sysproxy_enabled: Some(false),
        last_session_outbound_mode: Some(OutboundMode::Global),
        ..AppSettings::default()
    };
    save_settings(&dirs, &with_expectations).unwrap();
    let reloaded = crate::load_settings_with_env(&dirs, false, None);
    assert_eq!(reloaded.last_session_tun_enabled, Some(true));
    assert_eq!(reloaded.last_session_sysproxy_enabled, Some(false));
    assert_eq!(
        reloaded.last_session_outbound_mode,
        Some(OutboundMode::Global)
    );
    assert_eq!(reloaded.effective_outbound_mode(), OutboundMode::Global);

    std::fs::write(&dirs.settings_json, r#"{"theme":"dark","mixed_port":7890}"#)
        .expect("write legacy settings");
    let legacy = crate::load_settings_with_env(&dirs, false, None);
    assert_eq!(legacy.mixed_port, Port::DEFAULT_MIXED);
    assert_eq!(legacy.last_session_tun_enabled, None);
    assert_eq!(legacy.last_session_sysproxy_enabled, None);
    assert_eq!(legacy.last_session_outbound_mode, None);
    assert_eq!(legacy.effective_outbound_mode(), OutboundMode::Rule);

    for raw_json in [
        r#"{"theme":"light","mixed_port":17890,"last_session_outbound_mode":null}"#,
        r#"{"theme":"light","mixed_port":17890,"last_session_outbound_mode":"future-mode"}"#,
    ] {
        std::fs::write(&dirs.settings_json, raw_json).expect("write tolerant outbound settings");
        let loaded = crate::load_settings_with_env(&dirs, false, None);
        assert_eq!(loaded.theme, meowoo_model::ThemePreference::Light);
        assert_eq!(loaded.mixed_port, Port::DEV_MIXED);
        assert_eq!(loaded.last_session_outbound_mode, None);
        assert_eq!(loaded.effective_outbound_mode(), OutboundMode::Rule);
    }

    // Defaults keep the fields off disk so untouched installs stay byte-compatible.
    save_settings(&dirs, &AppSettings::default()).unwrap();
    let raw = std::fs::read_to_string(&dirs.settings_json).expect("read settings.json");
    assert!(!raw.contains("last_session_tun_enabled"));
    assert!(!raw.contains("last_session_sysproxy_enabled"));
    assert!(!raw.contains("last_session_outbound_mode"));
}

#[cfg(unix)]
fn spawn_mock_helper_api_proxy(
    api_sock: PathBuf,
    upstream_sock: PathBuf,
    secret: String,
    cancel: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let listener = tokio::net::UnixListener::bind(&api_sock).expect("bind mock api proxy sock");
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                accepted = listener.accept() => {
                    let Ok((mut client, _)) = accepted else { continue };
                    let upstream_sock = upstream_sock.clone();
                    let secret = secret.clone();
                    tokio::spawn(async move {
                        let Ok(mut upstream) = tokio::net::UnixStream::connect(&upstream_sock).await else {
                            return;
                        };
                        let mut buf = Vec::with_capacity(1024);
                        let mut tmp = [0u8; 2048];
                        let head_end = loop {
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                break pos;
                            }
                            let Ok(n) = client.read(&mut tmp).await else { return };
                            if n == 0 {
                                return;
                            }
                            buf.extend_from_slice(&tmp[..n]);
                        };
                        let auth = format!("\r\nAuthorization: Bearer {secret}");
                        if upstream.write_all(&buf[..head_end]).await.is_err()
                            || upstream.write_all(auth.as_bytes()).await.is_err()
                            || upstream.write_all(&buf[head_end..]).await.is_err()
                            || upstream.flush().await.is_err()
                        {
                            return;
                        }
                        let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
                    });
                }
            }
        }
        let _ = std::fs::remove_file(&api_sock);
    })
}

#[cfg(unix)]
#[tokio::test]
async fn live_backend_helper_takeover_hot_tun_toggle_disconnect_recovery_and_uninstall() {
    use meowoo_helper_proto::{
        HelperRequest, HelperResponse, HelperStatus, PROTOCOL_VERSION, decode_request,
        encode_response,
    };
    use meowoo_platform::helper::{HelperInstallError, HelperInstallRequest};
    use std::sync::atomic::{AtomicBool, AtomicU32};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().join("app"));
    dirs.ensure_layout().expect("layout");
    let Ok(real_meow) = CoreStore::new(dirs.clone(), None).resolve_binary() else {
        return;
    };

    let helper_sock = tmp.path().join("mock-helper.sock");
    let helper_api_sock = tmp.path().join("mock-helper-api.sock");
    let helper_dirs = AppDirs::from_root(tmp.path().join("helper-root"));
    helper_dirs.ensure_layout().expect("helper layout");
    let helper_secret = ensure_secret_file(&helper_dirs).expect("helper secret");
    let fake_helper_bin = tmp.path().join("meowoo-helper");
    std::fs::write(&fake_helper_bin, b"stub").expect("write helper bin");

    struct FakeHelperState {
        installed: AtomicBool,
        simulate_disconnect: AtomicBool,
        protocol_override: AtomicU32,
        apply_count: AtomicU32,
        core: tokio::sync::Mutex<Option<ManagedCore>>,
        tun_enabled: AtomicBool,
        helper_dirs: AppDirs,
        api_sock: PathBuf,
        meow_bin: PathBuf,
        socket_path: PathBuf,
    }

    let state = Arc::new(FakeHelperState {
        installed: AtomicBool::new(false),
        simulate_disconnect: AtomicBool::new(false),
        protocol_override: AtomicU32::new(PROTOCOL_VERSION),
        apply_count: AtomicU32::new(0),
        core: tokio::sync::Mutex::new(None),
        tun_enabled: AtomicBool::new(false),
        helper_dirs: helper_dirs.clone(),
        api_sock: helper_api_sock.clone(),
        meow_bin: real_meow,
        socket_path: helper_sock.clone(),
    });

    let server_cancel = CancellationToken::new();
    let api_proxy_task = spawn_mock_helper_api_proxy(
        helper_api_sock,
        helper_dirs.control_sock.clone(),
        helper_secret,
        server_cancel.clone(),
    );
    let srv_state = Arc::clone(&state);
    let srv_cancel = server_cancel.clone();
    let listener = tokio::net::UnixListener::bind(&helper_sock).expect("bind mock helper sock");
    let server_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = srv_cancel.cancelled() => break,
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { continue };
                    let st = Arc::clone(&srv_state);
                    tokio::spawn(async move {
                        if !st.installed.load(Ordering::Acquire)
                            || st.simulate_disconnect.load(Ordering::Acquire)
                        {
                            return;
                        }
                        let (r, mut w) = stream.into_split();
                        let mut reader = BufReader::new(r);
                        let mut line = String::new();
                        if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                            return;
                        }
                        let proto_ver = st.protocol_override.load(Ordering::Acquire);
                        let resp = if proto_ver != PROTOCOL_VERSION {
                            HelperResponse::VersionMismatch {
                                installed: proto_ver,
                                expected: PROTOCOL_VERSION,
                            }
                        } else {
                            match decode_request(line.as_bytes()) {
                                Ok(HelperRequest::Ping | HelperRequest::Status) => {
                                    let mut guard = st.core.lock().await;
                                    let running = match guard.as_mut() {
                                        Some(c) => matches!(c.try_wait(), Ok(None)),
                                        None => false,
                                    };
                                    if !running {
                                        *guard = None;
                                        st.tun_enabled.store(false, Ordering::Release);
                                    }
                                    HelperResponse::Ok {
                                        status: HelperStatus {
                                            protocol_version: PROTOCOL_VERSION,
                                            core_running: running,
                                            core_version: Some("0.30.0".into()),
                                            core_pid: guard.as_ref().and_then(ManagedCore::pid),
                                            tun_enabled: st.tun_enabled.load(Ordering::Acquire) && running,
                                            restart_count: 0,
                                            gave_up: false,
                                            control_socket_path: Some(
                                                st.api_sock.display().to_string(),
                                            ),
                                        },
                                    }
                                }
                                Ok(HelperRequest::ApplyCore {
                                    config_yaml,
                                    tun_enabled,
                                }) => {
                                    st.apply_count.fetch_add(1, Ordering::AcqRel);
                                    // Strip `tun:` block before feeding unprivileged real `meow` so the
                                    // mock privileged helper simulates root utun hot-reload cleanly.
                                    let mut parsed: serde_json::Value =
                                        serde_saphyr::from_str(&config_yaml).unwrap();
                                    if let Some(obj) = parsed.as_object_mut() {
                                        obj.remove("tun");
                                    }
                                    let safe_yaml = serde_saphyr::to_string(&parsed).unwrap();
                                    let mut guard = st.core.lock().await;
                                    let running = match guard.as_mut() {
                                        Some(c) => matches!(c.try_wait(), Ok(None)),
                                        None => false,
                                    };
                                    if running {
                                        let secret =
                                            std::fs::read_to_string(&st.helper_dirs.secret_file)
                                                .unwrap_or_default()
                                                .trim()
                                                .to_string();
                                        let c = CoreClient::new(
                                            ControlEndpoint::Unix(
                                                st.helper_dirs.control_sock.clone(),
                                            ),
                                            Some(secret),
                                        );
                                        let _ = c.reload_config_yaml(&safe_yaml).await;
                                        st.tun_enabled.store(tun_enabled, Ordering::Release);
                                    } else {
                                        atomic_write_private(
                                            &st.helper_dirs.config_yaml,
                                            safe_yaml.as_bytes(),
                                        )
                                        .unwrap();
                                        let child =
                                            ManagedCore::spawn(&st.meow_bin, &st.helper_dirs)
                                                .unwrap();
                                        let deadline =
                                            std::time::Instant::now() + Duration::from_secs(5);
                                        while !st.helper_dirs.control_sock.exists()
                                            && std::time::Instant::now() < deadline
                                        {
                                            tokio::time::sleep(Duration::from_millis(25)).await;
                                        }
                                        *guard = Some(child);
                                        st.tun_enabled.store(tun_enabled, Ordering::Release);
                                    }
                                    HelperResponse::Ok {
                                        status: HelperStatus {
                                            protocol_version: PROTOCOL_VERSION,
                                            core_running: true,
                                            core_version: Some("0.30.0".into()),
                                            core_pid: guard.as_ref().and_then(ManagedCore::pid),
                                            tun_enabled,
                                            restart_count: 0,
                                            gave_up: false,
                                            control_socket_path: Some(
                                                st.api_sock.display().to_string(),
                                            ),
                                        },
                                    }
                                }
                                Ok(HelperRequest::StopCore) => {
                                    if let Some(mut c) = st.core.lock().await.take() {
                                        c.stop_gracefully().await;
                                    }
                                    st.tun_enabled.store(false, Ordering::Release);
                                    HelperResponse::Ok {
                                        status: HelperStatus {
                                            protocol_version: PROTOCOL_VERSION,
                                            core_running: false,
                                            core_version: Some("0.30.0".into()),
                                            core_pid: None,
                                            tun_enabled: false,
                                            restart_count: 0,
                                            gave_up: false,
                                            control_socket_path: Some(
                                                st.api_sock.display().to_string(),
                                            ),
                                        },
                                    }
                                }
                                Ok(HelperRequest::RollbackCore) => {
                                    let guard = st.core.lock().await;
                                    HelperResponse::Ok {
                                        status: HelperStatus {
                                            protocol_version: PROTOCOL_VERSION,
                                            core_running: guard.is_some(),
                                            core_version: Some("0.30.0".into()),
                                            core_pid: guard.as_ref().and_then(ManagedCore::pid),
                                            tun_enabled: st.tun_enabled.load(Ordering::Acquire),
                                            restart_count: 0,
                                            gave_up: false,
                                            control_socket_path: Some(
                                                st.api_sock.display().to_string(),
                                            ),
                                        },
                                    }
                                }
                                _ => HelperResponse::Error {
                                    code: "bad_request".into(),
                                    message: "unsupported".into(),
                                },
                            }
                        };
                        let encoded = encode_response(&resp).unwrap();
                        let _ = w.write_all(&encoded).await;
                        let _ = w.flush().await;
                    });
                }
            }
        }
        if let Some(mut c) = srv_state.core.lock().await.take() {
            c.stop_gracefully().await;
        }
    });

    struct MockInstaller {
        state: Arc<FakeHelperState>,
    }
    impl HelperServiceInstaller for MockInstaller {
        fn install(&self, _req: &HelperInstallRequest) -> Result<(), HelperInstallError> {
            self.state
                .protocol_override
                .store(PROTOCOL_VERSION, Ordering::Release);
            self.state.installed.store(true, Ordering::Release);
            Ok(())
        }
        fn uninstall(&self, _log: Option<&std::path::Path>) -> Result<(), HelperInstallError> {
            self.state.installed.store(false, Ordering::Release);
            // Simulate launchctl bootout stopping core gracefully before removing socket
            let st = Arc::clone(&self.state);
            let handle = tokio::runtime::Handle::current();
            handle.block_on(async move {
                if let Some(mut c) = st.core.lock().await.take() {
                    c.stop_gracefully().await;
                }
                st.tun_enabled.store(false, Ordering::Release);
            });
            let _ = std::fs::remove_file(&self.state.socket_path);
            Ok(())
        }
    }

    let port = pick_free_port();
    let settings = AppSettings {
        mixed_port: port,
        ..AppSettings::default()
    };
    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
    let waker: SharedWaker = Arc::new(Mutex::new(None));
    let sysproxy = Arc::new(SystemProxyService::new(MockSystemProxy::new(
        OsProxySnapshot::default(),
        vec![],
    )));
    let mut helper_bridge = HelperBridge::new(
        HelperEndpointPolicy::IsolatedOverride(helper_sock.clone()),
        Arc::new(MockInstaller {
            state: Arc::clone(&state),
        }),
        true,
    );
    helper_bridge.helper_binary_override = Some(fake_helper_bin);

    let actor = tokio::spawn(run_backend_with_deps(
        BackendDeps {
            dirs: dirs.clone(),
            settings,
            allow_auto_app_update: false,
            sysproxy,
            helper: helper_bridge,
            keychain: Arc::new(PlatformKeychain),
            intervals: BackendIntervals::PRODUCTION,
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        cmd_rx,
        ev_tx,
        waker,
    ));

    // 1. Starts in user-mode ManagedCore (under_helper == false)
    let wait_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut user_started = false;
    while tokio::time::Instant::now() < wait_deadline {
        while let Ok(ev) = ev_rx.try_recv() {
            if let BackendEvent::CoreStatus(CoreStatus::Running {
                under_helper: false,
                ..
            }) = ev
            {
                user_started = true;
            }
        }
        if user_started {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(user_started, "core should initially start in user mode");

    // 2. ToggleTun installs helper, stops user-mode ManagedCore, takes over under helper (under_helper == true) with TUN Running
    cmd_tx.send(UiCommand::ToggleTun).expect("ToggleTun ON");
    let mut saw_installing = false;
    let mut helper_pid: Option<u32> = None;
    let mut tun_running = false;
    let tun_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < tun_deadline {
        while let Ok(ev) = ev_rx.try_recv() {
            match ev {
                BackendEvent::Tun(TunStatus::InstallingHelper) => saw_installing = true,
                BackendEvent::CoreStatus(CoreStatus::Running {
                    under_helper: true,
                    pid,
                    ..
                }) => helper_pid = pid,
                BackendEvent::Tun(TunStatus::Running) => tun_running = true,
                _ => {}
            }
        }
        if saw_installing && helper_pid.is_some() && tun_running {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(saw_installing, "expected InstallingHelper transition");
    assert!(tun_running, "expected TunStatus::Running after install");
    let pid_under_helper = helper_pid.expect("expected Running with under_helper == true");

    // 3. ToggleTun OFF hot-reloads without restarting core PID or leaving helper supervision
    cmd_tx.send(UiCommand::ToggleTun).expect("ToggleTun OFF");
    let off_deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    let mut tun_off = false;
    while tokio::time::Instant::now() < off_deadline {
        while let Ok(ev) = ev_rx.try_recv() {
            if matches!(ev, BackendEvent::Tun(TunStatus::Off)) {
                tun_off = true;
            }
        }
        if tun_off {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(tun_off, "expected TunStatus::Off after hot reload");
    assert_eq!(
        state.core.lock().await.as_ref().and_then(ManagedCore::pid),
        Some(pid_under_helper),
        "turning TUN off must hot-reload without restarting helper core PID"
    );
    assert!(
        tokio::net::TcpStream::connect(("127.0.0.1", port.get()))
            .await
            .is_ok(),
        "mixed port must remain open across TUN toggle"
    );

    // 3b. Unexpected exit of helper-managed core triggers Backoff -> automatic recovery under helper
    if let Some(mut c) = state.core.lock().await.take() {
        c.stop_gracefully().await;
    }
    let recover_deadline = tokio::time::Instant::now() + Duration::from_secs(12);
    let mut saw_backoff = false;
    let mut recovered_pid: Option<u32> = None;
    while tokio::time::Instant::now() < recover_deadline {
        while let Ok(ev) = ev_rx.try_recv() {
            match ev {
                BackendEvent::CoreStatus(CoreStatus::Backoff { .. }) => saw_backoff = true,
                BackendEvent::CoreStatus(CoreStatus::Running {
                    under_helper: true,
                    pid,
                    ..
                }) if saw_backoff => {
                    recovered_pid = pid;
                }
                _ => {}
            }
        }
        if saw_backoff && recovered_pid.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        saw_backoff,
        "supervise_helper_core should detect unexpected helper core exit and enter Backoff"
    );
    let new_helper_pid = recovered_pid.expect("helper core should automatically recover");
    assert_ne!(
        new_helper_pid, pid_under_helper,
        "recovered helper core should have a fresh PID"
    );

    // 4. UninstallHelper removes helper and smoothly migrates back to user-mode ManagedCore (under_helper == false)
    cmd_tx
        .send(UiCommand::UninstallHelper)
        .expect("UninstallHelper");
    let uninst_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut back_to_user = false;
    let mut helper_not_installed = false;
    while tokio::time::Instant::now() < uninst_deadline {
        while let Ok(ev) = ev_rx.try_recv() {
            match ev {
                BackendEvent::HelperService(HelperServiceState::NotInstalled) => {
                    helper_not_installed = true;
                }
                BackendEvent::CoreStatus(CoreStatus::Running {
                    under_helper: false,
                    ..
                }) => {
                    back_to_user = true;
                }
                _ => {}
            }
        }
        if helper_not_installed && back_to_user {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        helper_not_installed,
        "expected HelperServiceState::NotInstalled"
    );
    assert!(
        back_to_user,
        "uninstalling helper must smoothly migrate core back to user-mode ManagedCore"
    );
    assert!(
        tokio::net::TcpStream::connect(("127.0.0.1", port.get()))
            .await
            .is_ok(),
        "mixed port must remain live after migrating back to user-mode core"
    );

    // 5. Clean quit teardown
    cmd_tx.send(UiCommand::Quit).expect("quit");
    tokio::time::timeout(Duration::from_secs(6), actor)
        .await
        .expect("shutdown timeout")
        .expect("actor panic");
    server_cancel.cancel();
    let _ = server_task.await;
    let _ = api_proxy_task.await;
    assert!(!dirs.pid_file.exists());
    assert!(!dirs.control_sock.exists());
}

#[tokio::test]
async fn live_backend_helper_version_mismatch_repair_and_isolation_guard() {
    use meowoo_helper_proto::{
        HelperRequest, HelperResponse, HelperStatus, PROTOCOL_VERSION, decode_request,
        encode_response,
    };
    use meowoo_model::HelperServiceState;
    use meowoo_platform::helper::{
        HelperEndpointPolicy, HelperInstallError, HelperInstallRequest, HelperServiceInstaller,
    };
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().join("iso-app"));
    let Ok(real_meow) = CoreStore::new(dirs.clone(), None).resolve_binary() else {
        eprintln!("skipping helper mismatch/isolation test: no meow binary installed");
        return;
    };

    // Part A: DisabledForIsolation refuses ToggleTun/InstallHelper/UninstallHelper without calling installer.
    struct CountingInstaller {
        install_calls: Arc<AtomicU32>,
        uninstall_calls: Arc<AtomicU32>,
    }
    impl HelperServiceInstaller for CountingInstaller {
        fn install(&self, _req: &HelperInstallRequest) -> Result<(), HelperInstallError> {
            self.install_calls.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }
        fn uninstall(&self, _log: Option<&std::path::Path>) -> Result<(), HelperInstallError> {
            self.uninstall_calls.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }
    }

    let install_calls = Arc::new(AtomicU32::new(0));
    let uninstall_calls = Arc::new(AtomicU32::new(0));
    let iso_port = pick_free_port();
    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(128);
    let waker: SharedWaker = Arc::new(Mutex::new(None));
    let sysproxy = Arc::new(SystemProxyService::new(MockSystemProxy::new(
        OsProxySnapshot::default(),
        vec![],
    )));
    let iso_bridge = HelperBridge::new(
        HelperEndpointPolicy::DisabledForIsolation {
            reason: "MEOWOO_DEV=1 isolation test",
        },
        Arc::new(CountingInstaller {
            install_calls: Arc::clone(&install_calls),
            uninstall_calls: Arc::clone(&uninstall_calls),
        }),
        false,
    );
    let iso_actor = tokio::spawn(run_backend_with_deps(
        BackendDeps {
            dirs: dirs.clone(),
            settings: AppSettings {
                mixed_port: iso_port,
                ..AppSettings::default()
            },
            allow_auto_app_update: false,
            sysproxy,
            helper: iso_bridge,
            keychain: Arc::new(PlatformKeychain),
            intervals: BackendIntervals::PRODUCTION,
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        cmd_rx,
        ev_tx,
        waker,
    ));

    let wait_dl = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut iso_running = false;
    while tokio::time::Instant::now() < wait_dl {
        while let Ok(ev) = ev_rx.try_recv() {
            if matches!(
                ev,
                BackendEvent::CoreStatus(CoreStatus::Running {
                    under_helper: false,
                    ..
                })
            ) {
                iso_running = true;
            }
        }
        if iso_running {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        iso_running,
        "isolated instance should still run user-mode core"
    );

    cmd_tx.send(UiCommand::ToggleTun).expect("toggle tun");
    cmd_tx
        .send(UiCommand::InstallHelper)
        .expect("install helper");
    cmd_tx
        .send(UiCommand::UninstallHelper)
        .expect("uninstall helper");
    let toast_dl = tokio::time::Instant::now() + Duration::from_secs(4);
    let mut isolation_toasts = 0usize;
    while tokio::time::Instant::now() < toast_dl && isolation_toasts < 3 {
        while let Ok(ev) = ev_rx.try_recv() {
            if let BackendEvent::Toast(t) = ev
                && t.title.contains("隔离")
            {
                isolation_toasts += 1;
            }
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert_eq!(
        isolation_toasts, 3,
        "all three helper commands must be blocked in isolation"
    );
    assert_eq!(install_calls.load(Ordering::Acquire), 0);
    assert_eq!(uninstall_calls.load(Ordering::Acquire), 0);

    cmd_tx.send(UiCommand::Quit).expect("quit isolated");
    tokio::time::timeout(Duration::from_secs(6), iso_actor)
        .await
        .expect("iso shutdown timeout")
        .expect("iso panic");

    // Part B: Protocol version mismatch on startup -> user-mode core runs, InstallHelper repairs & hands off.
    let dirs2 = AppDirs::from_root(tmp.path().join("mismatch-app"));
    let helper_dirs = AppDirs::from_root(tmp.path().join("mismatch-helper"));
    helper_dirs.ensure_layout().expect("helper layout");
    let helper_secret = ensure_secret_file(&helper_dirs).expect("mismatch helper secret");
    let helper_sock = tmp.path().join("mismatch-helper.sock");
    let helper_api_sock = tmp.path().join("mismatch-helper-api.sock");
    let fake_helper_bin = tmp.path().join("meowoo-helper-bin");
    std::fs::write(&fake_helper_bin, b"stub").expect("write helper stub");

    struct MismatchState {
        proto_ver: AtomicU32,
        core: tokio::sync::Mutex<Option<ManagedCore>>,
        helper_dirs: AppDirs,
        api_sock: PathBuf,
        meow_bin: PathBuf,
        repaired: AtomicBool,
    }
    let st = Arc::new(MismatchState {
        proto_ver: AtomicU32::new(PROTOCOL_VERSION.saturating_sub(1)),
        core: tokio::sync::Mutex::new(None),
        helper_dirs: helper_dirs.clone(),
        api_sock: helper_api_sock.clone(),
        meow_bin: real_meow,
        repaired: AtomicBool::new(false),
    });
    let listener = tokio::net::UnixListener::bind(&helper_sock).expect("bind mismatch sock");
    let cancel = CancellationToken::new();
    let api_proxy2 = spawn_mock_helper_api_proxy(
        helper_api_sock,
        helper_dirs.control_sock.clone(),
        helper_secret,
        cancel.clone(),
    );
    let srv_cancel = cancel.clone();
    let srv_st = Arc::clone(&st);
    let srv = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = srv_cancel.cancelled() => break,
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { continue };
                    let st = Arc::clone(&srv_st);
                    tokio::spawn(async move {
                        let (r, mut w) = stream.into_split();
                        let mut reader = BufReader::new(r);
                        let mut line = String::new();
                        if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                            return;
                        }
                        let ver = st.proto_ver.load(Ordering::Acquire);
                        let resp = if ver != PROTOCOL_VERSION {
                            HelperResponse::VersionMismatch {
                                installed: ver,
                                expected: PROTOCOL_VERSION,
                            }
                        } else {
                            match decode_request(line.as_bytes()) {
                                Ok(HelperRequest::Ping | HelperRequest::Status) => {
                                    let guard = st.core.lock().await;
                                    HelperResponse::Ok {
                                        status: HelperStatus {
                                            protocol_version: PROTOCOL_VERSION,
                                            core_running: guard.is_some(),
                                            core_version: Some("0.30.0".into()),
                                            core_pid: guard.as_ref().and_then(ManagedCore::pid),
                                            tun_enabled: false,
                                            restart_count: 0,
                                            gave_up: false,
                                            control_socket_path: Some(
                                                st.api_sock.display().to_string(),
                                            ),
                                        },
                                    }
                                }
                                Ok(HelperRequest::ApplyCore { config_yaml, .. }) => {
                                    let mut guard = st.core.lock().await;
                                    if guard.is_none() {
                                        atomic_write_private(
                                            &st.helper_dirs.config_yaml,
                                            config_yaml.as_bytes(),
                                        )
                                        .unwrap();
                                        let child =
                                            ManagedCore::spawn(&st.meow_bin, &st.helper_dirs)
                                                .unwrap();
                                        let dl =
                                            std::time::Instant::now() + Duration::from_secs(5);
                                        while !st.helper_dirs.control_sock.exists()
                                            && std::time::Instant::now() < dl
                                        {
                                            tokio::time::sleep(Duration::from_millis(25)).await;
                                        }
                                        *guard = Some(child);
                                    }
                                    HelperResponse::Ok {
                                        status: HelperStatus {
                                            protocol_version: PROTOCOL_VERSION,
                                            core_running: true,
                                            core_version: Some("0.30.0".into()),
                                            core_pid: guard.as_ref().and_then(ManagedCore::pid),
                                            tun_enabled: false,
                                            restart_count: 0,
                                            gave_up: false,
                                            control_socket_path: Some(
                                                st.api_sock.display().to_string(),
                                            ),
                                        },
                                    }
                                }
                                Ok(HelperRequest::StopCore) => {
                                    if let Some(mut c) = st.core.lock().await.take() {
                                        c.stop_gracefully().await;
                                    }
                                    HelperResponse::Ok {
                                        status: HelperStatus {
                                            protocol_version: PROTOCOL_VERSION,
                                            core_running: false,
                                            core_version: Some("0.30.0".into()),
                                            core_pid: None,
                                            tun_enabled: false,
                                            restart_count: 0,
                                            gave_up: false,
                                            control_socket_path: Some(
                                                st.api_sock.display().to_string(),
                                            ),
                                        },
                                    }
                                }
                                _ => HelperResponse::Error {
                                    code: "bad_request".into(),
                                    message: "unsupported".into(),
                                },
                            }
                        };
                        let _ = w.write_all(&encode_response(&resp).unwrap()).await;
                        let _ = w.flush().await;
                    });
                }
            }
        }
        if let Some(mut c) = srv_st.core.lock().await.take() {
            c.stop_gracefully().await;
        }
    });

    struct RepairInstaller {
        state: Arc<MismatchState>,
    }
    impl HelperServiceInstaller for RepairInstaller {
        fn install(&self, _req: &HelperInstallRequest) -> Result<(), HelperInstallError> {
            self.state
                .proto_ver
                .store(PROTOCOL_VERSION, Ordering::Release);
            self.state.repaired.store(true, Ordering::Release);
            Ok(())
        }
        fn uninstall(&self, _log: Option<&std::path::Path>) -> Result<(), HelperInstallError> {
            Ok(())
        }
    }

    let port2 = pick_free_port();
    let (cmd_tx2, cmd_rx2) = mpsc::sync_channel::<UiCommand>(32);
    let (ev_tx2, ev_rx2) = mpsc::sync_channel::<BackendEvent>(128);
    let waker2: SharedWaker = Arc::new(Mutex::new(None));
    let sysproxy2 = Arc::new(SystemProxyService::new(MockSystemProxy::new(
        OsProxySnapshot::default(),
        vec![],
    )));
    let mut repair_bridge = HelperBridge::new(
        HelperEndpointPolicy::IsolatedOverride(helper_sock),
        Arc::new(RepairInstaller {
            state: Arc::clone(&st),
        }),
        true,
    );
    repair_bridge.helper_binary_override = Some(fake_helper_bin);

    let actor2 = tokio::spawn(run_backend_with_deps(
        BackendDeps {
            dirs: dirs2.clone(),
            settings: AppSettings {
                mixed_port: port2,
                ..AppSettings::default()
            },
            allow_auto_app_update: false,
            sysproxy: sysproxy2,
            helper: repair_bridge,
            keychain: Arc::new(PlatformKeychain),
            intervals: BackendIntervals::PRODUCTION,
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        cmd_rx2,
        ev_tx2,
        waker2,
    ));

    let dl1 = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut saw_mismatch_service = false;
    let mut saw_mismatch_tun = false;
    let mut saw_user_core = false;
    while tokio::time::Instant::now() < dl1 {
        while let Ok(ev) = ev_rx2.try_recv() {
            match ev {
                BackendEvent::HelperService(HelperServiceState::VersionMismatch { .. }) => {
                    saw_mismatch_service = true;
                }
                BackendEvent::Tun(TunStatus::HelperVersionMismatch { .. }) => {
                    saw_mismatch_tun = true;
                }
                BackendEvent::CoreStatus(CoreStatus::Running {
                    under_helper: false,
                    ..
                }) => {
                    saw_user_core = true;
                }
                _ => {}
            }
        }
        if saw_mismatch_service && saw_mismatch_tun && saw_user_core {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        saw_mismatch_service,
        "expected HelperServiceState::VersionMismatch"
    );
    assert!(
        saw_mismatch_tun,
        "expected TunStatus::HelperVersionMismatch"
    );
    assert!(
        saw_user_core,
        "user-mode core should still start despite helper version mismatch"
    );

    // Trigger repair via InstallHelper -> transitions cleanly to Installed + under_helper: true
    cmd_tx2
        .send(UiCommand::InstallHelper)
        .expect("InstallHelper repair");
    let dl2 = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut saw_installed = false;
    let mut saw_under_helper = false;
    while tokio::time::Instant::now() < dl2 {
        while let Ok(ev) = ev_rx2.try_recv() {
            match ev {
                BackendEvent::HelperService(HelperServiceState::Installed) => {
                    saw_installed = true;
                }
                BackendEvent::CoreStatus(CoreStatus::Running {
                    under_helper: true, ..
                }) => {
                    saw_under_helper = true;
                }
                _ => {}
            }
        }
        if saw_installed && saw_under_helper {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(st.repaired.load(Ordering::Acquire));
    assert!(
        saw_installed,
        "expected HelperServiceState::Installed after repair"
    );
    assert!(
        saw_under_helper,
        "expected core supervision transferred under helper after repair"
    );

    cmd_tx2.send(UiCommand::Quit).expect("quit repaired");
    tokio::time::timeout(Duration::from_secs(6), actor2)
        .await
        .expect("repaired shutdown timeout")
        .expect("repaired panic");
    cancel.cancel();
    let _ = srv.await;
    let _ = api_proxy2.await;
}

fn pick_two_free_ports() -> (Port, Port) {
    let sock_a = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind port a");
    let sock_b = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind port b");
    let port_a = sock_a.local_addr().expect("addr a").port();
    let port_b = sock_b.local_addr().expect("addr b").port();
    drop(sock_a);
    drop(sock_b);
    assert_ne!(port_a, port_b, "two ephemeral ports must be distinct");
    (
        Port::try_new(port_a).expect("ephemeral port a >= 1024"),
        Port::try_new(port_b).expect("ephemeral port b >= 1024"),
    )
}

#[cfg(unix)]
fn write_executable_script(path: &std::path::Path, content: &str) {
    use std::os::unix::fs::PermissionsExt;

    std::fs::write(path, content).expect("write sentinel script");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .expect("chmod sentinel script");
}

#[cfg(unix)]
#[test]
fn live_backend_sysproxy_isolation_never_invokes_host_os_commands() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let sentinel_bin = tmp.path().join("sentinel-bin");
    std::fs::create_dir_all(&sentinel_bin).expect("create sentinel bin dir");

    write_executable_script(
        &sentinel_bin.join("scutil"),
        r#"#!/bin/sh
printf 'scutil %s\n' "$*" >> "$MEOWOO_SENTINEL_LOG"
if grep -q 'networksetup -setwebproxystate Wi-Fi off' "$MEOWOO_SENTINEL_LOG"; then
  printf 'HTTPEnable : 0\n'
  exit 0
fi
cat <<EOF
<dictionary> {
  HTTPEnable : 1
  HTTPPort : ${MEOWOO_SENTINEL_HOST_PORT}
  HTTPProxy : 127.0.0.1
  HTTPSEnable : 1
  HTTPSPort : ${MEOWOO_SENTINEL_HOST_PORT}
  HTTPSProxy : 127.0.0.1
  SOCKSEnable : 1
  SOCKSPort : ${MEOWOO_SENTINEL_HOST_PORT}
  SOCKSProxy : 127.0.0.1
}
EOF
"#,
    );
    write_executable_script(
        &sentinel_bin.join("networksetup"),
        r#"#!/bin/sh
printf 'networksetup %s\n' "$*" >> "$MEOWOO_SENTINEL_LOG"
if [ "$1" = "-listallnetworkservices" ]; then
  printf 'An asterisk (*) denotes that a network service is disabled.\nWi-Fi\nEthernet\n'
elif [ "$1" = "-getautoproxyurl" ]; then
  printf 'Enabled: No\n'
elif [ "$1" = "-getproxybypassdomains" ]; then
  printf 'localhost\n'
elif [ "$2" = "Ethernet" ] || [ "$1" = "-getsecurewebproxy" ]; then
  printf 'Enabled: Yes\nServer: corp.example\nPort: 8080\n'
else
  printf 'Enabled: Yes\nServer: 127.0.0.1\nPort: %s\n' "$MEOWOO_SENTINEL_HOST_PORT"
fi
exit 0
"#,
    );
    write_executable_script(
        &sentinel_bin.join("plutil"),
        r#"#!/bin/sh
printf 'plutil %s\n' "$*" >> "$MEOWOO_SENTINEL_LOG"
exit 1
"#,
    );

    let mut path_entries = vec![sentinel_bin];
    if let Some(existing) = std::env::var_os("PATH") {
        path_entries.extend(std::env::split_paths(&existing));
    }
    let poisoned_path = std::env::join_paths(path_entries).expect("join poisoned PATH");
    let current_exe = std::env::current_exe().expect("current test binary");

    let run_child = |mode: &str,
                     log_path: &std::path::Path,
                     host_port: u16,
                     extra_envs: &[(&str, String)]| {
        let mut cmd = std::process::Command::new(&current_exe);
        cmd.args([
            "--exact",
            "backend::tests::sysproxy_isolation_sentinel_child",
            "--ignored",
            "--nocapture",
        ])
        .env("PATH", &poisoned_path)
        .env("MEOWOO_SENTINEL_MODE", mode)
        .env("MEOWOO_SENTINEL_LOG", log_path)
        .env("MEOWOO_SENTINEL_HOST_PORT", host_port.to_string())
        .env_remove("MEOWOO_LIVE_HEADLESS")
        .env_remove("MEOWOO_NO_SYSPROXY")
        .env_remove("MEOWOO_DEV")
        .env_remove("MEOWOO_DATA_DIR");
        for (k, v) in extra_envs {
            cmd.env(k, v);
        }
        let out = cmd.output().expect("spawn sentinel child test");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "sentinel child '{mode}' failed ({}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
            out.status,
        );
        assert!(
            stdout.contains("test backend::tests::sysproxy_isolation_sentinel_child ... ok"),
            "sentinel child '{mode}' did not execute expected test (possible filter mismatch):\nstdout:\n{stdout}"
        );
        std::fs::read_to_string(log_path).unwrap_or_default()
    };

    // 1. Production PATH-hijack resistance (macOS): proves `SystemProxyPolicy::Production`
    // uses the real host backend via absolute `/usr/sbin/scutil` and never runs poisoned `$PATH` shims.
    #[cfg(target_os = "macos")]
    {
        let (ctrl_port, _) = pick_two_free_ports();
        let ctrl_log = tmp.path().join("control.log");
        let calls = run_child("production_control", &ctrl_log, ctrl_port.get(), &[]);
        assert!(
            calls.is_empty(),
            "production backend must invoke absolute macOS paths, never poisoned PATH shims: {calls:?}"
        );
    }

    // 2. Live-headless isolation: startup inspect, toggle, mixed-port rebind, 4s periodic
    // inspect, and shutdown cleanup (`disable_sysproxy_if_ours`) must make zero OS calls even
    // when the simulated host system proxy points at the exact same port (and even if
    // MEOWOO_NO_SYSPROXY=0 is explicitly set).
    let (port_a, port_b) = pick_two_free_ports();
    let data_dir_1 = tempfile::Builder::new()
        .prefix("mw1-")
        .tempdir()
        .expect("create live-headless data dir");
    let log_1 = tmp.path().join("live-headless.log");
    let calls_1 = run_child(
        "live_headless",
        &log_1,
        port_b.get(),
        &[
            ("MEOWOO_LIVE_HEADLESS", "1".into()),
            ("MEOWOO_NO_SYSPROXY", "0".into()),
            (
                "MEOWOO_DATA_DIR",
                data_dir_1.path().to_string_lossy().into_owned(),
            ),
            ("MEOWOO_SENTINEL_PORT_A", port_a.get().to_string()),
            ("MEOWOO_SENTINEL_PORT_B", port_b.get().to_string()),
        ],
    );
    assert!(
        calls_1.is_empty(),
        "MEOWOO_LIVE_HEADLESS=1 invoked host OS proxy commands:\n{calls_1}"
    );

    // 3. Explicit MEOWOO_NO_SYSPROXY=1 isolation (with MEOWOO_DEV=1 + custom MEOWOO_DATA_DIR):
    // host proxy points at the exact startup & final port; startup, port switch, and quit
    // teardown must never inspect or disable the host proxy.
    let (port_c, port_d) = pick_two_free_ports();
    let data_dir_2 = tempfile::Builder::new()
        .prefix("mw2-")
        .tempdir()
        .expect("create dev data dir");
    let log_2 = tmp.path().join("dev-no-sysproxy.log");
    let calls_2 = run_child(
        "no_sysproxy_dev",
        &log_2,
        port_c.get(),
        &[
            ("MEOWOO_DEV", "1".into()),
            (
                "MEOWOO_DATA_DIR",
                data_dir_2.path().to_string_lossy().into_owned(),
            ),
            ("MEOWOO_NO_SYSPROXY", "1".into()),
            ("MEOWOO_SENTINEL_PORT_A", port_c.get().to_string()),
            ("MEOWOO_SENTINEL_PORT_B", port_d.get().to_string()),
        ],
    );
    assert!(
        calls_2.is_empty(),
        "MEOWOO_NO_SYSPROXY=1 invoked host OS proxy commands:\n{calls_2}"
    );
}

#[tokio::test]
#[ignore = "internal cross-process sentinel child"]
async fn sysproxy_isolation_sentinel_child() {
    let mode = std::env::var("MEOWOO_SENTINEL_MODE")
        .expect("MEOWOO_SENTINEL_MODE must be set when running sentinel child");

    if mode == "production_control" {
        let port: u16 = std::env::var("MEOWOO_SENTINEL_HOST_PORT")
            .expect("host port")
            .parse()
            .expect("parse host port");
        let proxy = PolicySystemProxy::from_policy(&SystemProxyPolicy::Production);
        assert!(
            proxy.uses_host_os(),
            "SystemProxyPolicy::Production must select the host macOS proxy backend"
        );
        let svc = SystemProxyService::new(proxy);
        let _ = svc
            .inspect(port)
            .expect("read-only production inspect via /usr/sbin/scutil");
        return;
    }

    let data_dir = PathBuf::from(std::env::var_os("MEOWOO_DATA_DIR").expect("MEOWOO_DATA_DIR"));
    let port_a = Port::try_new(
        std::env::var("MEOWOO_SENTINEL_PORT_A")
            .expect("port a")
            .parse()
            .expect("parse port a"),
    )
    .expect("valid port a");
    let port_b = Port::try_new(
        std::env::var("MEOWOO_SENTINEL_PORT_B")
            .expect("port b")
            .parse()
            .expect("parse port b"),
    )
    .expect("valid port b");

    let is_headless = mode == "live_headless";
    if is_headless {
        // Also exercise `headless = false` so env lookup of `MEOWOO_LIVE_HEADLESS` (and its
        // precedence over `MEOWOO_NO_SYSPROXY=0`) is locked down without short-circuiting.
        let env_only_policy = meowoo_platform::resolve_system_proxy_policy_from_env(false);
        assert!(
            !env_only_policy.uses_host_os(),
            "MEOWOO_LIVE_HEADLESS=1 must isolate even when headless=false: {env_only_policy:?}"
        );
    }
    let sysproxy_policy = meowoo_platform::resolve_system_proxy_policy_from_env(is_headless);
    assert!(
        !sysproxy_policy.uses_host_os(),
        "expected isolated SystemProxyPolicy for mode '{mode}', got {sysproxy_policy:?}"
    );
    assert!(
        !PolicySystemProxy::from_policy(&sysproxy_policy).uses_host_os(),
        "expected isolated PolicySystemProxy for mode '{mode}'"
    );

    let dirs = AppDirs::from_root(data_dir);
    dirs.ensure_layout().expect("layout");
    let has_real_core = CoreStore::new(dirs.clone(), None).resolve_binary().is_ok();
    if !has_real_core {
        eprintln!(
            "skipping real meow port-rebind & periodic-poll check in '{mode}': no meow binary installed"
        );
    }
    let settings = AppSettings {
        mixed_port: port_a,
        ..AppSettings::default()
    };

    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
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
                reason: "sentinel isolation test",
            },
            sysproxy_policy,
            system_hosts_path: dirs.root.join("isolated-etc-hosts"),
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        cmd_rx,
        ev_tx,
        waker,
    ));

    // Startup must report Off from the isolated in-memory backend (never reading host scutil).
    let startup_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut saw_initial_off = false;
    let mut saw_running = false;
    let mut last_core_status: Option<CoreStatus> = None;
    while tokio::time::Instant::now() < startup_deadline {
        while let Ok(ev) = ev_rx.try_recv() {
            match ev {
                BackendEvent::SystemProxy(sp) if !saw_initial_off => {
                    assert_eq!(
                        sp,
                        SystemProxyState::Off,
                        "isolated startup must ignore host proxy state"
                    );
                    saw_initial_off = true;
                }
                BackendEvent::CoreStatus(st) => {
                    if matches!(st, CoreStatus::Running { .. }) {
                        saw_running = true;
                    }
                    last_core_status = Some(st);
                }
                _ => {}
            }
        }
        if saw_initial_off && (!has_real_core || saw_running) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        saw_initial_off,
        "backend never emitted initial SystemProxy(Off); last_core_status={last_core_status:?}"
    );

    if mode == "live_headless" {
        // Toggle in-memory system proxy ON so port rebind, periodic inspect, and shutdown
        // `disable_sysproxy_if_ours` all exercise active write/follow/clear paths.
        cmd_tx
            .send(UiCommand::ToggleSystemProxy)
            .expect("send toggle on");
        let toggle_dl = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut saw_ours_a = false;
        while tokio::time::Instant::now() < toggle_dl {
            while let Ok(ev) = ev_rx.try_recv() {
                if matches!(
                    ev,
                    BackendEvent::SystemProxy(SystemProxyState::Ours { port })
                        if port == port_a.get()
                ) {
                    saw_ours_a = true;
                }
            }
            if saw_ours_a {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            saw_ours_a,
            "in-memory ToggleSystemProxy did not transition to Ours on port_a"
        );

        if has_real_core {
            assert!(
                saw_running,
                "real meow core did not reach Running (last_core_status={last_core_status:?})"
            );
            cmd_tx
                .send(UiCommand::SetMixedPort(port_b))
                .expect("send port rebind");
            // Wait for port rebind (`settle_for_port_change` -> 1st Ours(port_b)) AND at least
            // one 4s periodic inspect (`request_periodic_inspect` -> 2nd Ours(port_b)).
            let poll_dl = tokio::time::Instant::now() + Duration::from_secs(15);
            let mut port_b_synced = false;
            let mut ours_b_events: usize = 0;
            while tokio::time::Instant::now() < poll_dl {
                while let Ok(ev) = ev_rx.try_recv() {
                    match ev {
                        BackendEvent::Config(cfg) if cfg.mixed_port == port_b.get() => {
                            port_b_synced = true;
                        }
                        BackendEvent::SystemProxy(SystemProxyState::Ours { port })
                            if port == port_b.get() =>
                        {
                            ours_b_events += 1;
                        }
                        _ => {}
                    }
                }
                if port_b_synced && ours_b_events >= 2 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            assert!(port_b_synced, "SetMixedPort did not rebind to port_b");
            assert!(
                ours_b_events >= 2,
                "expected follow_port + periodic inspect Ours(port_b) events, got {ours_b_events}"
            );
        }
    } else if mode == "no_sysproxy_dev" && has_real_core {
        assert!(
            saw_running,
            "real meow core did not reach Running (last_core_status={last_core_status:?})"
        );
        // Rebind away from port_c and back to port_c (the simulated host proxy port) without
        // enabling Meowoo's in-memory proxy, then quit to prove shutdown never disables host.
        for target_port in [port_b, port_a] {
            cmd_tx
                .send(UiCommand::SetMixedPort(target_port))
                .expect("send port switch");
            let dl = tokio::time::Instant::now() + Duration::from_secs(8);
            let mut synced = false;
            while tokio::time::Instant::now() < dl {
                while let Ok(ev) = ev_rx.try_recv() {
                    if let BackendEvent::Config(cfg) = ev
                        && cfg.mixed_port == target_port.get()
                    {
                        synced = true;
                    }
                }
                if synced {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            assert!(synced, "SetMixedPort did not sync to {target_port}");
        }
    }

    cmd_tx.send(UiCommand::Quit).expect("send quit");
    tokio::time::timeout(Duration::from_secs(6), actor)
        .await
        .expect("isolated backend shutdown timed out")
        .expect("isolated backend panicked");

    assert!(
        !dirs.pid_file.exists(),
        "meow.pid left behind after isolated shutdown"
    );
    assert!(
        !dirs.control_sock.exists(),
        "controller.sock left behind after isolated shutdown"
    );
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

    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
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

    // Wait for live core startup.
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

    // 1. Import local YAML profile and verify private source storage + clean settings.json.
    cmd_tx
        .send(UiCommand::AddLocalProfile {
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

    // 2. Edit external source file -> UiCommand::ReloadConfig must sync core /proxies and internal copy.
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
        .send(UiCommand::ReloadConfig)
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

    // 3. Edit external source file again -> RefreshSubscription(id) card button must also sync.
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
        .send(UiCommand::RefreshSubscription(sub_id.clone()))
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

    // 4A. Corrupt source file with broken YAML syntax -> ReloadConfig must reject & preserve Local-V3-SG.
    std::fs::write(&ext_yaml, "proxies: [broken :::\n").expect("write broken syntax");
    let _ = drain_events(&ev_rx);
    cmd_tx
        .send(UiCommand::ReloadConfig)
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

    // 4B. Semantically invalid Clash YAML (valid YAML mapping, fails `meow -t` schema validation) -> RefreshSubscription must reject & preserve.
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
        .send(UiCommand::RefreshSubscription(sub_id.clone()))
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

    // 4C. Unreadable external source file (permission denied when running non-root).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&ext_yaml, std::fs::Permissions::from_mode(0o000))
            .expect("chmod 000");
        let unreadable = std::fs::read_to_string(&ext_yaml).is_err();
        if unreadable {
            let _ = drain_events(&ev_rx);
            cmd_tx
                .send(UiCommand::ReloadConfig)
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

    // 5. Remove external source file -> both ReloadConfig and RefreshSubscription report missing cleanly & keep proxy running.
    std::fs::remove_file(&ext_yaml).expect("remove external yaml");
    for cmd in [
        UiCommand::ReloadConfig,
        UiCommand::RefreshSubscription(sub_id.clone()),
    ] {
        let _ = drain_events(&ev_rx);
        cmd_tx.send(cmd).expect("send command on missing file");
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

    // 6. DeleteSubscription cleans up both internal YAML copy and private .source sidecar.
    cmd_tx
        .send(UiCommand::DeleteSubscription(sub_id.clone()))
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

    cmd_tx.send(UiCommand::Quit).expect("quit");
    tokio::time::timeout(Duration::from_secs(5), actor)
        .await
        .expect("shutdown timeout")
        .expect("actor panic");
}

fn rule_summary(rules: &meowoo_model::RulesSnapshot) -> Vec<(String, String, String, bool)> {
    rules
        .rules
        .iter()
        .map(|r| {
            (
                r.rule_type.clone(),
                r.payload.clone(),
                r.proxy.clone(),
                r.extra.disabled,
            )
        })
        .collect()
}

async fn wait_edited_revision(
    rx: &mpsc::Receiver<BackendEvent>,
    subscription: Option<&str>,
    matches: impl Fn(&[meowoo_model::RuleEntry]) -> bool,
) -> u64 {
    tokio::time::timeout(Duration::from_secs(6), async {
        loop {
            while let Ok(ev) = rx.try_recv() {
                if let BackendEvent::Rules(snapshot) = ev
                    && matches(&snapshot.rules)
                {
                    return snapshot.edit_revision(subscription);
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("timed out waiting for edited rules")
}

async fn wait_for_rules_match(
    ev_rx: &mpsc::Receiver<BackendEvent>,
    expected: &[(String, String, String, bool)],
    timeout: Duration,
) -> meowoo_model::RulesSnapshot {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut last = None;
    while tokio::time::Instant::now() < deadline {
        while let Ok(ev) = ev_rx.try_recv() {
            if let BackendEvent::Rules(r) = ev {
                if rule_summary(&r) == expected {
                    return r;
                }
                last = Some(r);
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!(
        "timed out waiting for expected rules {expected:?}; last observed: {:?}",
        last.as_ref().map(rule_summary)
    );
}

#[tokio::test]
async fn live_backend_persists_rule_add_reorder_disable_across_hot_apply_port_rebind_and_restart() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().to_path_buf());
    if CoreStore::new(dirs.clone(), None).resolve_binary().is_err() {
        eprintln!("skipping real meow rule persistence test: no meow binary installed");
        return;
    }
    dirs.ensure_layout().expect("layout");

    let port_a = pick_free_port();
    let port_b = pick_free_port();
    let settings = AppSettings {
        mixed_port: port_a,
        ..AppSettings::default()
    };

    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
    let actor = tokio::spawn(run_backend_with_launch(
        BackendLaunch {
            tray_usage: None,
            after_app_update: false,
            dirs: dirs.clone(),
            settings,
            allow_auto_app_update: false,
            helper_policy: HelperEndpointPolicy::DisabledForIsolation {
                reason: "live backend rule persistence test",
            },
            sysproxy_policy: SystemProxyPolicy::DisabledForIsolation {
                reason: "live backend rule persistence test",
            },
            system_hosts_path: dirs.root.join("isolated-etc-hosts"),
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        cmd_rx,
        ev_tx,
        Arc::new(Mutex::new(None)),
    ));

    // Wait for core startup + initial bootstrap rule.
    let initial_expected = vec![("Match".into(), "".into(), "节点选择".into(), false)];
    let original = wait_for_rules_match(&ev_rx, &initial_expected, Duration::from_secs(12)).await;

    // Invalid rule must be rejected by core and never persisted to settings.json.
    cmd_tx
        .send(UiCommand::AppendRule {
            request_id: 78,
            subscription_id: None,
            rule: "NOT_A_VALID_RULE".into(),
        })
        .expect("send invalid rule");
    let dl = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut saw_error_toast = false;
    while tokio::time::Instant::now() < dl {
        while let Ok(ev) = ev_rx.try_recv() {
            if let BackendEvent::Toast(t) = ev
                && t.level == ToastLevel::Error
                && t.title.contains("添加规则失败")
            {
                saw_error_toast = true;
            }
        }
        if saw_error_toast {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(saw_error_toast, "invalid rule must emit error toast");
    assert!(
        !dirs.settings_json.exists(),
        "rejected rule must not create/persist settings overlay"
    );

    // Newly added rules are immediately reachable before MATCH.
    cmd_tx
        .send(UiCommand::AppendRule {
            request_id: 78,
            subscription_id: None,
            rule: "DOMAIN-SUFFIX,alpha.test,DIRECT".into(),
        })
        .expect("append alpha");
    cmd_tx
        .send(UiCommand::AppendRule {
            request_id: 78,
            subscription_id: None,
            rule: "DOMAIN,beta.test,节点选择".into(),
        })
        .expect("append beta");
    let after_append = vec![
        (
            "DomainSuffix".into(),
            "alpha.test".into(),
            "DIRECT".into(),
            false,
        ),
        (
            "Domain".into(),
            "beta.test".into(),
            "节点选择".into(),
            false,
        ),
        ("Match".into(), "".into(), "节点选择".into(), false),
    ];
    let snapshot = wait_for_rules_match(&ev_rx, &after_append, Duration::from_secs(6)).await;
    let revision = snapshot.edit_revision(None);
    for stale in [
        original.edit_revision(None),
        snapshot.edit_revision(Some("other")),
    ] {
        cmd_tx
            .send(UiCommand::ToggleRule {
                revision: stale,
                index: 0,
                disabled: true,
            })
            .unwrap();
        let _ = wait_for_rules_match(&ev_rx, &after_append, Duration::from_secs(6)).await;
    }

    cmd_tx
        .send(UiCommand::ReorderRule {
            revision,
            from: 1,
            to: 0,
        })
        .expect("reorder beta to top");
    let revision = wait_edited_revision(&ev_rx, None, |rules| {
        rules.first().is_some_and(|r| r.payload == "beta.test")
    })
    .await;
    cmd_tx
        .send(UiCommand::ToggleRule {
            revision,
            index: 0,
            disabled: true,
        })
        .expect("disable beta");

    let expected = vec![
        ("Domain".into(), "beta.test".into(), "节点选择".into(), true),
        (
            "DomainSuffix".into(),
            "alpha.test".into(),
            "DIRECT".into(),
            false,
        ),
        ("Match".into(), "".into(), "节点选择".into(), false),
    ];
    let _ = wait_for_rules_match(&ev_rx, &expected, Duration::from_secs(6)).await;

    // Cross-check directly against live meow /rules API.
    let secret = std::fs::read_to_string(&dirs.secret_file)
        .expect("read secret")
        .trim()
        .to_string();
    let direct_client = CoreClient::new(
        ControlEndpoint::Unix(dirs.control_sock.clone()),
        Some(secret.clone()),
    );
    assert_eq!(
        rule_summary(&direct_client.rules().await.expect("live /rules")),
        expected
    );

    // 2. Trigger hot_apply_config via SetAllowLan(true) and ReloadConfig.
    cmd_tx
        .send(UiCommand::SetAllowLan(true))
        .expect("set allow lan");
    let _ = wait_for_rules_match(&ev_rx, &expected, Duration::from_secs(8)).await;
    assert_eq!(
        rule_summary(&direct_client.rules().await.expect("after SetAllowLan")),
        expected,
        "rules must survive SetAllowLan hot_apply_config"
    );

    cmd_tx.send(UiCommand::ReloadConfig).expect("reload config");
    let dl_reload = tokio::time::Instant::now() + Duration::from_secs(8);
    let mut saw_reloaded = false;
    while tokio::time::Instant::now() < dl_reload {
        while let Ok(ev) = ev_rx.try_recv() {
            if let BackendEvent::Toast(t) = ev
                && t.title.contains("配置已重新载入")
            {
                saw_reloaded = true;
            }
        }
        if saw_reloaded {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(saw_reloaded, "ReloadConfig must succeed");
    assert_eq!(
        rule_summary(&direct_client.rules().await.expect("after ReloadConfig")),
        expected,
        "rules must survive ReloadConfig hot_apply_config"
    );

    // 3. Trigger port rebind (restart_core_on_port).
    cmd_tx
        .send(UiCommand::SetMixedPort(port_b))
        .expect("rebind mixed port");
    let dl_port = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut saw_port_b = false;
    while tokio::time::Instant::now() < dl_port {
        while let Ok(ev) = ev_rx.try_recv() {
            if let BackendEvent::ActivePort(p) = ev
                && p == port_b
            {
                saw_port_b = true;
            }
        }
        if saw_port_b {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(saw_port_b, "SetMixedPort must rebind to port_b");
    assert_eq!(
        rule_summary(&direct_client.rules().await.expect("after port rebind")),
        expected,
        "rules must survive SetMixedPort core restart"
    );

    // Shut down session 1 cleanly.
    cmd_tx.send(UiCommand::Quit).expect("quit session 1");
    tokio::time::timeout(Duration::from_secs(6), actor)
        .await
        .expect("session 1 shutdown timeout")
        .expect("session 1 panic");
    assert!(!dirs.pid_file.exists());
    assert!(!dirs.control_sock.exists());

    // 4. Restart backend on the SAME data dir loading persisted settings.json.
    let reloaded_settings: AppSettings = serde_json::from_str(
        &std::fs::read_to_string(&dirs.settings_json).expect("read settings.json"),
    )
    .expect("parse persisted settings.json");
    assert!(reloaded_settings.active_rule_overlay().is_some());

    let (cmd_tx2, cmd_rx2) = mpsc::sync_channel::<UiCommand>(32);
    let (ev_tx2, ev_rx2) = mpsc::sync_channel::<BackendEvent>(256);
    let actor2 = tokio::spawn(run_backend_with_launch(
        BackendLaunch {
            tray_usage: None,
            after_app_update: false,
            dirs: dirs.clone(),
            settings: reloaded_settings,
            allow_auto_app_update: false,
            helper_policy: HelperEndpointPolicy::DisabledForIsolation {
                reason: "live backend rule persistence restart",
            },
            sysproxy_policy: SystemProxyPolicy::DisabledForIsolation {
                reason: "live backend rule persistence restart",
            },
            system_hosts_path: dirs.root.join("isolated-etc-hosts"),
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        cmd_rx2,
        ev_tx2,
        Arc::new(Mutex::new(None)),
    ));

    let restarted_rules = wait_for_rules_match(&ev_rx2, &expected, Duration::from_secs(12)).await;
    assert_eq!(rule_summary(&restarted_rules), expected);
    let direct_after_restart = direct_client
        .rules()
        .await
        .expect("direct /rules after restart");
    assert_eq!(
        rule_summary(&direct_after_restart),
        expected,
        "live /rules API after full app restart must match pre-restart state exactly"
    );

    cmd_tx2.send(UiCommand::Quit).expect("quit session 2");
    tokio::time::timeout(Duration::from_secs(6), actor2)
        .await
        .expect("session 2 shutdown timeout")
        .expect("session 2 panic");
    assert!(!dirs.pid_file.exists());
    assert!(!dirs.control_sock.exists());
}

#[tokio::test]
async fn live_backend_isolates_rule_overlays_per_subscription_and_preserves_across_switch_and_refresh()
 {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().to_path_buf());
    if CoreStore::new(dirs.clone(), None).resolve_binary().is_err() {
        eprintln!("skipping real meow subscription overlay test: no meow binary installed");
        return;
    }
    dirs.ensure_layout().expect("layout");

    let sub_a_yaml = "# original profile A comment\nproxies: []\nproxy-groups:\n  - name: 节点选择\n    type: select\n    proxies: [DIRECT]\nrules:\n  - FINAL,节点选择\n  - DOMAIN-SUFFIX,alpha.test,DIRECT\n  - DOMAIN,beta.test,节点选择\n  - MATCH,节点选择\n";
    let sub_b_yaml = "# original profile B comment\nproxies: []\nproxy-groups:\n  - name: 节点选择\n    type: select\n    proxies: [DIRECT]\nrules:\n  - DOMAIN-SUFFIX,gamma.test,DIRECT\n  - MATCH,节点选择\n";
    let sub_a_path = tmp.path().join("import-a.yaml");
    let sub_b_path = tmp.path().join("import-b.yaml");
    std::fs::write(&sub_a_path, sub_a_yaml).expect("write import-a");
    std::fs::write(&sub_b_path, sub_b_yaml).expect("write import-b");

    let settings = AppSettings {
        mixed_port: pick_free_port(),
        ..AppSettings::default()
    };
    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
    let actor = tokio::spawn(run_backend_with_launch(
        BackendLaunch {
            tray_usage: None,
            after_app_update: false,
            dirs: dirs.clone(),
            settings,
            allow_auto_app_update: false,
            helper_policy: HelperEndpointPolicy::DisabledForIsolation {
                reason: "live backend subscription overlay test",
            },
            sysproxy_policy: SystemProxyPolicy::DisabledForIsolation {
                reason: "live backend subscription overlay test",
            },
            system_hosts_path: dirs.root.join("isolated-etc-hosts"),
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        cmd_rx,
        ev_tx,
        Arc::new(Mutex::new(None)),
    ));

    // Wait for startup.
    let _ = wait_for_rules_match(
        &ev_rx,
        &[("Match".into(), "".into(), "节点选择".into(), false)],
        Duration::from_secs(12),
    )
    .await;

    // Import profile A and wait until active.
    cmd_tx
        .send(UiCommand::AddLocalProfile {
            name: "Sub A".into(),
            path: sub_a_path.to_string_lossy().into_owned(),
        })
        .expect("import sub A");
    let sub_a_initial = vec![
        (
            "DomainSuffix".into(),
            "alpha.test".into(),
            "DIRECT".into(),
            false,
        ),
        (
            "Domain".into(),
            "beta.test".into(),
            "节点选择".into(),
            false,
        ),
        ("Match".into(), "".into(), "节点选择".into(), false),
    ];
    let _ = wait_for_rules_match(&ev_rx, &sub_a_initial, Duration::from_secs(10)).await;

    let persisted_after_a: AppSettings = serde_json::from_str(
        &std::fs::read_to_string(&dirs.settings_json).expect("read settings after A"),
    )
    .expect("parse settings after A");
    let id_a = persisted_after_a
        .active_subscription_id
        .clone()
        .expect("active sub A id");

    // Ensure unique timestamp suffix before importing profile B.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    cmd_tx
        .send(UiCommand::AddLocalProfile {
            name: "Sub B".into(),
            path: sub_b_path.to_string_lossy().into_owned(),
        })
        .expect("import sub B");
    let sub_b_clean = vec![
        (
            "DomainSuffix".into(),
            "gamma.test".into(),
            "DIRECT".into(),
            false,
        ),
        ("Match".into(), "".into(), "节点选择".into(), false),
    ];
    let _ = wait_for_rules_match(&ev_rx, &sub_b_clean, Duration::from_secs(10)).await;
    let persisted_after_b: AppSettings = serde_json::from_str(
        &std::fs::read_to_string(&dirs.settings_json).expect("read settings after B"),
    )
    .expect("parse settings after B");
    let id_b = persisted_after_b
        .active_subscription_id
        .clone()
        .expect("active sub B id");
    assert_ne!(id_a, id_b);

    // Switch to Sub A, add + reorder + disable rules.
    cmd_tx
        .send(UiCommand::SwitchSubscription(id_a.clone()))
        .expect("switch to A");
    let _ = wait_for_rules_match(&ev_rx, &sub_a_initial, Duration::from_secs(10)).await;

    cmd_tx
        .send(UiCommand::AppendRule {
            request_id: 78,
            subscription_id: Some(id_a.clone()),
            rule: "DOMAIN-SUFFIX,only-a.test,DIRECT".into(),
        })
        .expect("append only-a");
    let revision = wait_edited_revision(&ev_rx, Some(&id_a), |rules| {
        rules.get(2).is_some_and(|r| r.payload == "only-a.test")
    })
    .await;
    cmd_tx
        .send(UiCommand::ReorderRule {
            revision,
            from: 2,
            to: 0,
        })
        .expect("move only-a to top");
    let revision = wait_edited_revision(&ev_rx, Some(&id_a), |rules| {
        rules.first().is_some_and(|r| r.payload == "only-a.test")
    })
    .await;
    cmd_tx
        .send(UiCommand::ToggleRule {
            revision,
            index: 2,
            disabled: true,
        })
        .expect("disable beta.test");

    let sub_a_modified = vec![
        (
            "DomainSuffix".into(),
            "only-a.test".into(),
            "DIRECT".into(),
            false,
        ),
        (
            "DomainSuffix".into(),
            "alpha.test".into(),
            "DIRECT".into(),
            false,
        ),
        ("Domain".into(), "beta.test".into(), "节点选择".into(), true),
        ("Match".into(), "".into(), "节点选择".into(), false),
    ];
    let _ = wait_for_rules_match(&ev_rx, &sub_a_modified, Duration::from_secs(8)).await;

    // Original profile A YAML must remain byte-for-byte intact.
    let stored_a = std::fs::read_to_string(dirs.profile_path(&id_a)).expect("read profile A");
    assert_eq!(stored_a, sub_a_yaml);

    // The native menu needs the new policy even with no window running.
    cmd_tx
        .send(UiCommand::SetUiVisibility {
            main_visible: false,
            popover_visible: false,
        })
        .unwrap();
    cmd_tx
        .send(UiCommand::SwitchSubscription(id_b.clone()))
        .expect("switch to B");
    let _ = wait_for_rules_match(&ev_rx, &sub_b_clean, Duration::from_secs(10)).await;

    cmd_tx
        .send(UiCommand::SetUiVisibility {
            main_visible: true,
            popover_visible: false,
        })
        .unwrap();
    // Switch back to Sub A: Sub A's overlay must be restored intact.
    cmd_tx
        .send(UiCommand::SwitchSubscription(id_a.clone()))
        .expect("switch back to A");
    let _ = wait_for_rules_match(&ev_rx, &sub_a_modified, Duration::from_secs(10)).await;

    // Simulate upstream subscription update for Sub A (removes alpha.test, adds upstream-v2.test).
    let sub_a_v2 = "# updated profile A v2\nproxies: []\nrule-providers:\n  incomplete: {type: http}\nproxy-groups:\n  - name: 节点选择\n    type: select\n    proxies: [DIRECT]\nrules:\n  - RULE-SET,incomplete,DIRECT\n  - DOMAIN,upstream-v2.test,DIRECT\n  - DOMAIN,beta.test,节点选择\n  - FINAL,节点选择\n  - MATCH,节点选择\n";
    std::fs::write(&sub_a_path, sub_a_v2).expect("write updated external sub A v2");
    cmd_tx
        .send(UiCommand::ReloadConfig)
        .expect("reload updated sub A");
    let sub_a_v2_merged = vec![
        (
            "DomainSuffix".into(),
            "only-a.test".into(),
            "DIRECT".into(),
            false,
        ),
        (
            "Domain".into(),
            "upstream-v2.test".into(),
            "DIRECT".into(),
            false,
        ),
        ("Domain".into(), "beta.test".into(), "节点选择".into(), true),
        ("Match".into(), "".into(), "节点选择".into(), false),
    ];
    let _ = wait_for_rules_match(&ev_rx, &sub_a_v2_merged, Duration::from_secs(10)).await;

    // Deleting Sub A removes its overlay entry from settings.json and activates Sub B cleanly.
    cmd_tx
        .send(UiCommand::DeleteSubscription(id_a.clone()))
        .expect("delete sub A");
    let b = wait_for_rules_match(&ev_rx, &sub_b_clean, Duration::from_secs(10)).await;
    cmd_tx
        .send(UiCommand::ToggleRule {
            revision: b.edit_revision(Some(&id_b)),
            index: 1,
            disabled: true,
        })
        .unwrap();
    let mut expected = sub_b_clean.clone();
    expected[1].3 = true;
    wait_for_rules_match(&ev_rx, &expected, Duration::from_secs(6)).await;
    cmd_tx
        .send(UiCommand::AppendRule {
            request_id: 79,
            subscription_id: Some(id_b.clone()),
            rule: "FINAL,DIRECT".into(),
        })
        .unwrap();
    expected.push(("Match".into(), String::new(), "DIRECT".into(), false));
    wait_for_rules_match(&ev_rx, &expected, Duration::from_secs(6)).await;
    cmd_tx.send(UiCommand::ReloadConfig).unwrap();
    wait_for_rules_match(&ev_rx, &expected, Duration::from_secs(6)).await;
    let final_settings: AppSettings = serde_json::from_str(
        &std::fs::read_to_string(&dirs.settings_json).expect("read final settings"),
    )
    .expect("parse final settings");
    assert!(
        !final_settings.rule_overlays.contains_key(&id_a),
        "deleted subscription overlay must be pruned"
    );

    cmd_tx.send(UiCommand::Quit).expect("quit");
    tokio::time::timeout(Duration::from_secs(6), actor)
        .await
        .expect("shutdown timeout")
        .expect("panic");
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

    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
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

    // 1. Initial failed import against closed loopback port.
    let refused_url =
        format!("http://127.0.0.1:{closed_port}/api/v1/subscribe?token=super-secret-xyz");
    cmd_tx
        .send(UiCommand::AddRemoteSubscription {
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

    // 2. Retry same unreachable subscription URL -> still clean Chinese & redacted.
    cmd_tx
        .send(UiCommand::AddRemoteSubscription {
            name: "sub-refused".into(),
            url: refused_url,
        })
        .expect("send retry add");
    let (t2, inline2) = recv_import_failure(&ev_rx).await;
    assert_eq!(t2.summary.as_deref(), Some(s1));
    assert_eq!(inline2.as_deref(), Some(s1));
    let d2 = t2.detail.as_deref().expect("retry detail required");
    assert!(!d2.contains("super-secret-xyz"));

    // 3. HTTP 502 server failure -> specific Chinese HTTP 502 summary + redacted detail.
    cmd_tx
        .send(UiCommand::AddRemoteSubscription {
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

    cmd_tx.send(UiCommand::Quit).expect("quit actor");
    tokio::time::timeout(Duration::from_secs(6), actor)
        .await
        .expect("shutdown timeout")
        .expect("actor panic");
}

fn sha1_digest(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [
        0x6745_2301,
        0xEFCD_AB89,
        0x98BA_DCFE,
        0x1032_5476,
        0xC3D2_E1F0,
    ];
    let bit_len = (data.len() as u64) * 8;
    let mut padded = data.to_vec();
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let tmp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = tmp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn ws_text_frame(payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(2 + payload.len());
    frame.push(0x81);
    assert!(payload.len() < 126);
    frame.push(payload.len() as u8);
    frame.extend_from_slice(payload);
    frame
}

struct MockControlWsServer {
    addr: std::net::SocketAddr,
    active_by_route: Arc<Mutex<std::collections::BTreeMap<String, usize>>>,
    seen_paths: Arc<Mutex<Vec<String>>>,
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

impl MockControlWsServer {
    async fn spawn() -> Self {
        use std::collections::BTreeMap;

        use base64::Engine as _;
        use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock ws server");
        let addr = listener.local_addr().expect("mock ws local addr");
        let active_by_route: Arc<Mutex<BTreeMap<String, usize>>> =
            Arc::new(Mutex::new(BTreeMap::new()));
        let seen_paths: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let cancel = CancellationToken::new();

        let srv_active = Arc::clone(&active_by_route);
        let srv_paths = Arc::clone(&seen_paths);
        let srv_cancel = cancel.clone();
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = srv_cancel.cancelled() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { continue };
                        let active = Arc::clone(&srv_active);
                        let paths = Arc::clone(&srv_paths);
                        let conn_cancel = srv_cancel.clone();
                        tokio::spawn(async move {
                            let (r, mut w) = stream.into_split();
                            let mut reader = BufReader::new(r);
                            let mut request_line = String::new();
                            if reader.read_line(&mut request_line).await.unwrap_or(0) == 0 {
                                return;
                            }
                            let mut parts = request_line.split_whitespace();
                            let method = parts.next().unwrap_or("GET").to_string();
                            let full_path = parts.next().unwrap_or("/").to_string();
                            let route = full_path.split('?').next().unwrap_or("/").to_string();
                            let mut ws_key = String::new();
                            let mut content_len: usize = 0;
                            loop {
                                let mut hdr = String::new();
                                if reader.read_line(&mut hdr).await.unwrap_or(0) == 0 {
                                    break;
                                }
                                let trimmed = hdr.trim();
                                if trimmed.is_empty() {
                                    break;
                                }
                                if let Some((k, v)) = trimmed.split_once(':') {
                                    if k.eq_ignore_ascii_case("sec-websocket-key") {
                                        ws_key = v.trim().to_string();
                                    } else if k.eq_ignore_ascii_case("content-length") {
                                        content_len = v.trim().parse().unwrap_or(0);
                                    }
                                }
                            }
                            if ws_key.is_empty() {
                                if content_len > 0 {
                                    let mut body = vec![0u8; content_len];
                                    let _ = reader.read_exact(&mut body).await;
                                }
                                let resp = if method == "PATCH" {
                                    "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                } else {
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}"
                                };
                                let _ = w.write_all(resp.as_bytes()).await;
                                let _ = w.flush().await;
                                return;
                            }
                            let accept_input =
                                format!("{ws_key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
                            let accept = base64::engine::general_purpose::STANDARD
                                .encode(sha1_digest(accept_input.as_bytes()));
                            let response = format!(
                                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                            );
                            if w.write_all(response.as_bytes()).await.is_err() {
                                return;
                            }

                            paths.lock().expect("lock paths").push(full_path);
                            {
                                let mut map = active.lock().expect("lock active");
                                *map.entry(route.clone()).or_insert(0) += 1;
                            }

                            if route == "/traffic" {
                                let _ = w
                                    .write_all(&ws_text_frame(br#"{"up":123,"down":456}"#))
                                    .await;
                            } else if route == "/memory" {
                                let _ = w
                                    .write_all(&ws_text_frame(br#"{"inuse":4096,"oslimit":0}"#))
                                    .await;
                            }
                            let _ = w.flush().await;

                            let mut drain = [0u8; 64];
                            loop {
                                tokio::select! {
                                    _ = conn_cancel.cancelled() => break,
                                    res = reader.read(&mut drain) => {
                                        match res {
                                            Ok(0) | Err(_) => break,
                                            Ok(_) => {}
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

        Self {
            addr,
            active_by_route,
            seen_paths,
            cancel,
            task,
        }
    }

    async fn wait_for_routes(&self, expected: &[(&str, usize)]) {
        let target: std::collections::BTreeMap<String, usize> = expected
            .iter()
            .filter(|(_, c)| *c > 0)
            .map(|(k, c)| ((*k).to_string(), *c))
            .collect();
        let dl = tokio::time::Instant::now() + Duration::from_secs(4);
        while tokio::time::Instant::now() < dl {
            if *self.active_by_route.lock().expect("lock active") == target {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let actual = self.active_by_route.lock().expect("lock active").clone();
        panic!("timed out waiting for routes {target:?}; actual={actual:?}");
    }

    async fn wait_for_path(&self, expected: &str) {
        let dl = tokio::time::Instant::now() + Duration::from_secs(4);
        while tokio::time::Instant::now() < dl {
            if self
                .seen_paths
                .lock()
                .expect("lock paths")
                .iter()
                .any(|p| p == expected)
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("timed out waiting for WS path {expected}");
    }

    async fn shutdown(self) {
        self.cancel.cancel();
        let _ = self.task.await;
    }
}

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

    let t_bg = streams.set_visibility(
        UiVisibility {
            main_visible: false,
            popover_visible: false,
        },
        Some(&client),
        true,
        LogLevel::Info,
        &emit,
    );
    assert!(!t_bg.main_became_visible);
    assert!(!t_bg.popover_became_visible_alone);
    assert_eq!(streams.active_profile(), StreamProfile::Hibernate);
    server.wait_for_routes(&[]).await;

    let t_pop = streams.set_visibility(
        UiVisibility {
            main_visible: false,
            popover_visible: true,
        },
        Some(&client),
        true,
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

    streams.reconcile(Some(&client), true, LogLevel::Warning, &emit);
    tokio::time::sleep(Duration::from_millis(60)).await;
    server.wait_for_routes(&[("/traffic", 1)]).await;

    streams.reconnect(Some(&client), true, LogLevel::Warning, &emit);
    server.wait_for_routes(&[("/traffic", 1)]).await;

    let t_main = streams.set_visibility(
        UiVisibility {
            main_visible: true,
            popover_visible: false,
        },
        Some(&client),
        true,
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

    streams.reconcile(Some(&client), true, LogLevel::Debug, &emit);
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

    streams.set_visibility(
        UiVisibility {
            main_visible: false,
            popover_visible: false,
        },
        Some(&client),
        true,
        LogLevel::Debug,
        &emit,
    );
    assert_eq!(streams.active_profile(), StreamProfile::Hibernate);
    server.wait_for_routes(&[]).await;

    streams.reconnect(Some(&client), true, LogLevel::Debug, &emit);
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
async fn live_backend_hibernation_popover_traffic_only_and_reopen_immediate_refresh() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().to_path_buf());
    if CoreStore::new(dirs.clone(), None).resolve_binary().is_err() {
        return;
    }
    dirs.ensure_layout().expect("layout");

    let port1 = pick_free_port();
    let port2 = pick_free_port();
    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(64);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
    let wake_count = Arc::new(AtomicUsize::new(0));
    let wake_counter = Arc::clone(&wake_count);
    let waker: SharedWaker = Arc::new(Mutex::new(Some(Box::new(move || {
        wake_counter.fetch_add(1, Ordering::Relaxed);
    }))));

    struct SharedMockSystemProxy(Arc<MockSystemProxy>);
    impl SystemProxyBackend for SharedMockSystemProxy {
        fn current(&self) -> Result<OsProxySnapshot, SystemProxyError> {
            self.0.current()
        }
        fn set(&self, host: &str, port: u16, bypass: &[&str]) -> Result<(), SystemProxyError> {
            self.0.set(host, port, bypass)
        }
        fn clear(&self, our_port: u16) -> Result<(), SystemProxyError> {
            self.0.clear(our_port)
        }
        fn is_loopback_endpoint_alive(&self, host: &str, port: u16) -> bool {
            self.0.is_loopback_endpoint_alive(host, port)
        }
    }

    let mock_sysproxy = Arc::new(MockSystemProxy::new(OsProxySnapshot::default(), vec![]));
    let sysproxy_svc = Arc::new(SystemProxyService::new(SharedMockSystemProxy(Arc::clone(
        &mock_sysproxy,
    ))));
    let helper_bridge = HelperBridge::new(
        HelperEndpointPolicy::DisabledForIsolation {
            reason: "hibernation integration test",
        },
        Arc::new(MacHelperInstaller),
        false,
    );

    cmd_tx
        .send(UiCommand::SetUiVisibility {
            main_visible: false,
            popover_visible: false,
        })
        .expect("queue initial background visibility");

    let actor = tokio::spawn(run_backend_with_deps(
        BackendDeps {
            dirs: dirs.clone(),
            settings: AppSettings {
                mixed_port: port1,
                ..AppSettings::default()
            },
            allow_auto_app_update: false,
            sysproxy: sysproxy_svc,
            helper: helper_bridge,
            keychain: Arc::new(PlatformKeychain),
            intervals: BackendIntervals::PRODUCTION,
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        cmd_rx,
        ev_tx,
        waker,
    ));

    let dl = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut saw_running = false;
    while tokio::time::Instant::now() < dl {
        while let Ok(ev) = ev_rx.try_recv() {
            if matches!(ev, BackendEvent::CoreStatus(CoreStatus::Running { .. })) {
                saw_running = true;
            }
        }
        if saw_running {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        saw_running,
        "core failed to start in background hibernation"
    );

    tokio::time::sleep(Duration::from_millis(400)).await;
    let _ = drain_events(&ev_rx);
    let wakes_before_idle = wake_count.load(Ordering::Relaxed);

    tokio::time::sleep(Duration::from_millis(3200)).await;
    let idle_events = drain_events(&ev_rx);
    for ev in &idle_events {
        assert!(
            !matches!(
                ev,
                BackendEvent::Traffic(_)
                    | BackendEvent::ProcessMemory(_)
                    | BackendEvent::Connections(_)
                    | BackendEvent::Rules(_)
                    | BackendEvent::LogsBatch(_)
            ),
            "hibernating backend must not emit telemetry event: {ev:?}"
        );
    }
    assert_eq!(
        wake_count.load(Ordering::Relaxed),
        wakes_before_idle,
        "unchanged idle sysproxy polls must not spuriously wake hidden UI"
    );

    let other_ep = ProxyEndpoint {
        enabled: true,
        host: "127.0.0.1".into(),
        port: 9999,
    };
    mock_sysproxy.set_snapshot(OsProxySnapshot {
        http: other_ep.clone(),
        https: other_ep.clone(),
        socks: other_ep,
        auto_config: false,
    });
    let conflict_dl = tokio::time::Instant::now() + Duration::from_secs(6);
    let mut saw_other_app = false;
    while tokio::time::Instant::now() < conflict_dl {
        for ev in drain_events(&ev_rx) {
            if matches!(
                ev,
                BackendEvent::SystemProxy(SystemProxyState::OtherApp { .. })
            ) {
                saw_other_app = true;
            }
        }
        if saw_other_app {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        saw_other_app,
        "external system proxy conflict polling must remain active while hibernating"
    );

    let _ = drain_events(&ev_rx);
    cmd_tx
        .send(UiCommand::SetUiVisibility {
            main_visible: false,
            popover_visible: true,
        })
        .expect("send popover visible");
    let pop_dl = tokio::time::Instant::now() + Duration::from_secs(4);
    let mut saw_pop_proxies = false;
    let mut saw_pop_traffic = false;
    while tokio::time::Instant::now() < pop_dl {
        for ev in drain_events(&ev_rx) {
            match ev {
                BackendEvent::Proxies(_) => saw_pop_proxies = true,
                BackendEvent::Traffic(_) => saw_pop_traffic = true,
                BackendEvent::Connections(_)
                | BackendEvent::ProcessMemory(_)
                | BackendEvent::LogsBatch(_) => {
                    panic!("popover-only visibility must not emit heavy telemetry: {ev:?}");
                }
                _ => {}
            }
        }
        if saw_pop_proxies && saw_pop_traffic {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(saw_pop_proxies, "popover open must refresh proxies");
    assert!(saw_pop_traffic, "popover open must stream /traffic");

    cmd_tx
        .send(UiCommand::SetUiVisibility {
            main_visible: false,
            popover_visible: false,
        })
        .expect("send hide popover");
    tokio::time::sleep(Duration::from_millis(200)).await;
    let _ = drain_events(&ev_rx);

    cmd_tx
        .send(UiCommand::SetMixedPort(port2))
        .expect("change mixed port while hibernating");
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
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        saw_port2,
        "SetMixedPort did not update ActivePort while hibernating"
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    let _ = drain_events(&ev_rx);
    tokio::time::sleep(Duration::from_millis(1600)).await;
    for ev in drain_events(&ev_rx) {
        assert!(
            !matches!(
                ev,
                BackendEvent::Traffic(_)
                    | BackendEvent::Connections(_)
                    | BackendEvent::ProcessMemory(_)
            ),
            "port restart while hibernating must keep streams closed: {ev:?}"
        );
    }

    cmd_tx
        .send(UiCommand::SetUiVisibility {
            main_visible: true,
            popover_visible: false,
        })
        .expect("reopen main window");
    let reopen_dl = tokio::time::Instant::now() + Duration::from_secs(3);
    let mut saw_mem = false;
    let mut saw_conns = false;
    let mut saw_rules = false;
    let mut saw_reopen_traffic = false;
    while tokio::time::Instant::now() < reopen_dl {
        for ev in drain_events(&ev_rx) {
            match ev {
                BackendEvent::ProcessMemory(m)
                    if m.client_bytes.is_some() && m.core_bytes.is_some() =>
                {
                    saw_mem = true;
                }
                BackendEvent::Connections(_) => saw_conns = true,
                BackendEvent::Rules(_) => saw_rules = true,
                BackendEvent::Traffic(_) => saw_reopen_traffic = true,
                _ => {}
            }
        }
        if saw_mem && saw_conns && saw_rules && saw_reopen_traffic {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        saw_mem,
        "reopen must trigger immediate dual ProcessMemory sample"
    );
    assert!(saw_conns, "reopen must refresh connections immediately");
    assert!(saw_rules, "reopen must refresh rules immediately");
    assert!(saw_reopen_traffic, "reopen must reconnect /traffic stream");

    cmd_tx.send(UiCommand::Quit).expect("quit");
    tokio::time::timeout(Duration::from_secs(6), actor)
        .await
        .expect("shutdown timeout")
        .expect("actor panic");
    assert!(
        !dirs.pid_file.exists(),
        "meow.pid should be cleaned up on quit"
    );
    assert!(
        !dirs.control_sock.exists(),
        "controller.sock should be cleaned up on quit"
    );
}

#[tokio::test]
async fn sysproxy_coordinator_retries_conflict_after_full_channel_under_on_change_only_and_always()
{
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(1);
    let emit = Arc::new(Emitter {
        tx: ev_tx.clone(),
        waker: Arc::new(Mutex::new(None)),
    });
    let svc = Arc::new(SystemProxyService::new(MockSystemProxy::new(
        OsProxySnapshot::default(),
        vec![],
    )));
    let mut coord = SysproxyCoordinator::new(Arc::clone(&svc), SystemProxyState::Off);
    let external = SystemProxyState::OtherApp {
        endpoint: "127.0.0.1:7890".into(),
    };

    ev_tx
        .try_send(BackendEvent::ActivePort(Port::DEFAULT_MIXED))
        .expect("fill event channel");
    coord.on_periodic_inspect_done(
        0,
        Some(external.clone()),
        false,
        InspectEmitPolicy::OnChangeOnly,
        &emit,
    );
    assert_eq!(coord.known_state(), &SystemProxyState::Off);
    assert_eq!(drain_events(&ev_rx).len(), 1);

    coord.on_periodic_inspect_done(
        0,
        Some(external.clone()),
        false,
        InspectEmitPolicy::OnChangeOnly,
        &emit,
    );
    assert_eq!(coord.known_state(), &external);
    assert!(matches!(
        drain_events(&ev_rx).as_slice(),
        [BackendEvent::SystemProxy(st)] if st == &external
    ));

    coord.on_periodic_inspect_done(
        0,
        Some(external.clone()),
        false,
        InspectEmitPolicy::OnChangeOnly,
        &emit,
    );
    assert!(drain_events(&ev_rx).is_empty());

    let recovered = SystemProxyState::Off;
    ev_tx
        .try_send(BackendEvent::ActivePort(Port::DEFAULT_MIXED))
        .expect("fill event channel during Always");
    coord.on_periodic_inspect_done(
        0,
        Some(recovered.clone()),
        false,
        InspectEmitPolicy::Always,
        &emit,
    );
    assert_eq!(coord.known_state(), &external);
    let _ = drain_events(&ev_rx);

    coord.on_periodic_inspect_done(
        0,
        Some(recovered.clone()),
        false,
        InspectEmitPolicy::OnChangeOnly,
        &emit,
    );
    assert_eq!(coord.known_state(), &recovered);
    assert!(matches!(
        drain_events(&ev_rx).as_slice(),
        [BackendEvent::SystemProxy(SystemProxyState::Off)]
    ));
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
        tx: ev_tx,
        waker: Arc::new(Mutex::new(Some(Box::new(move || {
            wake_counter.fetch_add(1, Ordering::Relaxed);
        })))),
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
async fn live_backend_rapid_open_close_and_settings_change_respect_visibility_gating() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().to_path_buf());
    if CoreStore::new(dirs.clone(), None).resolve_binary().is_err() {
        return;
    }
    dirs.ensure_layout().expect("layout");

    let port = pick_free_port();
    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(64);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
    let wake_count = Arc::new(AtomicUsize::new(0));
    let wake_counter = Arc::clone(&wake_count);
    let waker: SharedWaker = Arc::new(Mutex::new(Some(Box::new(move || {
        wake_counter.fetch_add(1, Ordering::Relaxed);
    }))));
    let sysproxy = Arc::new(SystemProxyService::new(MockSystemProxy::new(
        OsProxySnapshot::default(),
        vec![],
    )));
    let helper_bridge = HelperBridge::new(
        HelperEndpointPolicy::DisabledForIsolation {
            reason: "visibility gating integration test",
        },
        Arc::new(MacHelperInstaller),
        false,
    );

    cmd_tx
        .send(UiCommand::SetUiVisibility {
            main_visible: false,
            popover_visible: false,
        })
        .expect("initial hibernate");

    let actor = tokio::spawn(run_backend_with_deps(
        BackendDeps {
            dirs: dirs.clone(),
            settings: AppSettings {
                mixed_port: port,
                ..AppSettings::default()
            },
            allow_auto_app_update: false,
            sysproxy,
            helper: helper_bridge,
            keychain: Arc::new(PlatformKeychain),
            intervals: BackendIntervals::PRODUCTION,
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        cmd_rx,
        ev_tx,
        waker,
    ));

    let dl = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut running = false;
    while tokio::time::Instant::now() < dl {
        for ev in drain_events(&ev_rx) {
            if matches!(ev, BackendEvent::CoreStatus(CoreStatus::Running { .. })) {
                running = true;
            }
        }
        if running {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(running, "core failed to start");
    tokio::time::sleep(Duration::from_millis(300)).await;
    let _ = drain_events(&ev_rx);

    let wakes_before_rapid = wake_count.load(Ordering::Relaxed);
    cmd_tx
        .send(UiCommand::SetUiVisibility {
            main_visible: true,
            popover_visible: false,
        })
        .expect("open main");
    cmd_tx
        .send(UiCommand::SetUiVisibility {
            main_visible: false,
            popover_visible: false,
        })
        .expect("close main immediately");
    tokio::time::sleep(Duration::from_millis(600)).await;
    let rapid_leaked: Vec<BackendEvent> = drain_events(&ev_rx)
        .into_iter()
        .filter(|ev| {
            matches!(
                ev,
                BackendEvent::Connections(_)
                    | BackendEvent::DnsResults(_)
                    | BackendEvent::Rules(_)
                    | BackendEvent::RuleProviders(_)
                    | BackendEvent::Statistics(_)
                    | BackendEvent::Capabilities { .. }
                    | BackendEvent::LogsBatch(_)
            )
        })
        .collect();
    assert!(
        rapid_leaked.is_empty(),
        "rapid [open, close] leaked main-only events while hibernating: {rapid_leaked:?}"
    );
    assert_eq!(
        wake_count.load(Ordering::Relaxed),
        wakes_before_rapid,
        "coalesced [open, close] must not spuriously wake hibernating UI"
    );

    cmd_tx
        .send(UiCommand::SetAllowLan(true))
        .expect("settings change while hibernating");
    tokio::time::sleep(Duration::from_millis(700)).await;
    for ev in drain_events(&ev_rx) {
        assert!(
            !matches!(
                ev,
                BackendEvent::Proxies(_)
                    | BackendEvent::Rules(_)
                    | BackendEvent::RuleProviders(_)
                    | BackendEvent::DnsResults(_)
                    | BackendEvent::Statistics(_)
            ),
            "hibernating SetAllowLan must skip snapshots: {ev:?}"
        );
    }

    cmd_tx
        .send(UiCommand::SetUiVisibility {
            main_visible: false,
            popover_visible: true,
        })
        .expect("open popover only");
    tokio::time::sleep(Duration::from_millis(300)).await;
    let _ = drain_events(&ev_rx);

    cmd_tx
        .send(UiCommand::SetAllowLan(false))
        .expect("settings change while popover visible");
    let pop_dl = tokio::time::Instant::now() + Duration::from_secs(3);
    let mut saw_pop_proxies = false;
    while tokio::time::Instant::now() < pop_dl {
        for ev in drain_events(&ev_rx) {
            match ev {
                BackendEvent::Proxies(_) => saw_pop_proxies = true,
                BackendEvent::Rules(_)
                | BackendEvent::RuleProviders(_)
                | BackendEvent::DnsResults(_)
                | BackendEvent::Statistics(_) => {
                    panic!("popover-only SetAllowLan must skip heavy snapshots: {ev:?}");
                }
                _ => {}
            }
        }
        if saw_pop_proxies {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert!(
        saw_pop_proxies,
        "popover-only SetAllowLan must still refresh proxies"
    );

    cmd_tx
        .send(UiCommand::SetUiVisibility {
            main_visible: true,
            popover_visible: false,
        })
        .expect("open main");
    tokio::time::sleep(Duration::from_millis(400)).await;
    let _ = drain_events(&ev_rx);

    cmd_tx
        .send(UiCommand::SetAllowLan(true))
        .expect("settings change while main visible");
    let full_dl = tokio::time::Instant::now() + Duration::from_secs(3);
    let mut saw_full_rules = false;
    let mut saw_full_stats = false;
    while tokio::time::Instant::now() < full_dl {
        for ev in drain_events(&ev_rx) {
            match ev {
                BackendEvent::Rules(_) => saw_full_rules = true,
                BackendEvent::Statistics(_) => saw_full_stats = true,
                _ => {}
            }
        }
        if saw_full_rules && saw_full_stats {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert!(
        saw_full_rules && saw_full_stats,
        "main-visible SetAllowLan must refresh full snapshots"
    );

    cmd_tx.send(UiCommand::Quit).expect("quit");
    tokio::time::timeout(Duration::from_secs(6), actor)
        .await
        .expect("shutdown timeout")
        .expect("actor panic");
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
    let mut last_emitted = None;

    streams.set_visibility(
        UiVisibility {
            main_visible: true,
            popover_visible: false,
        },
        Some(&client),
        true,
        LogLevel::Info,
        &emit,
    );
    tokio::time::timeout(Duration::from_secs(2), streams.ws_memory_ready.notified())
        .await
        .expect("first /memory WS frame notification");
    sample_and_emit_memory(true, Some(1), &streams, &mut last_emitted, &emit);
    assert_eq!(last_emitted.and_then(|m| m.core_bytes), Some(12_345_678));

    streams.set_visibility(
        UiVisibility {
            main_visible: false,
            popover_visible: false,
        },
        Some(&client),
        true,
        LogLevel::Info,
        &emit,
    );
    let _ = drain_events(&ev_rx);

    streams.set_visibility(
        UiVisibility {
            main_visible: true,
            popover_visible: false,
        },
        Some(&client),
        true,
        LogLevel::Info,
        &emit,
    );
    last_emitted = None;
    sample_and_emit_memory(true, Some(1), &streams, &mut last_emitted, &emit);
    assert_eq!(last_emitted.and_then(|m| m.core_bytes), Some(12_345_678));

    tokio::time::timeout(Duration::from_secs(1), streams.ws_memory_ready.notified())
        .await
        .expect("reconnected /memory WS frame must wake promptly");
    sample_and_emit_memory(true, Some(1), &streams, &mut last_emitted, &emit);
    assert_eq!(last_emitted.and_then(|m| m.core_bytes), Some(23_456_789));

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

#[cfg(unix)]
#[tokio::test]
async fn live_backend_privileged_helper_reopen_preserves_and_refreshes_core_memory() {
    use meowoo_helper_proto::{
        HelperRequest, HelperResponse, HelperStatus, PROTOCOL_VERSION, decode_request,
        encode_response,
    };
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

    if sample_os_process_memory(1) != ProcessMemorySample::PermissionDenied {
        return;
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().join("app"));
    dirs.ensure_layout().expect("layout");
    let Ok(real_meow) = CoreStore::new(dirs.clone(), None).resolve_binary() else {
        return;
    };

    let helper_sock = tmp.path().join("mock-helper.sock");
    let helper_api_sock = tmp.path().join("mock-helper-api.sock");
    let helper_dirs = AppDirs::from_root(tmp.path().join("helper-root"));
    helper_dirs.ensure_layout().expect("helper layout");
    let helper_secret = ensure_secret_file(&helper_dirs).expect("helper secret");

    let core_slot: Arc<tokio::sync::Mutex<Option<ManagedCore>>> =
        Arc::new(tokio::sync::Mutex::new(None));
    let server_cancel = CancellationToken::new();
    let api_proxy_task = spawn_mock_helper_api_proxy(
        helper_api_sock.clone(),
        helper_dirs.control_sock.clone(),
        helper_secret,
        server_cancel.clone(),
    );

    let listener = tokio::net::UnixListener::bind(&helper_sock).expect("bind mock helper sock");
    let srv_core = Arc::clone(&core_slot);
    let srv_cancel = server_cancel.clone();
    let srv_dirs = helper_dirs.clone();
    let srv_api_sock = helper_api_sock.clone();
    let srv_meow = real_meow.clone();
    let server_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = srv_cancel.cancelled() => break,
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { continue };
                    let core_slot = Arc::clone(&srv_core);
                    let hdirs = srv_dirs.clone();
                    let api_sock = srv_api_sock.clone();
                    let meow_bin = srv_meow.clone();
                    tokio::spawn(async move {
                        let (r, mut w) = stream.into_split();
                        let mut reader = BufReader::new(r);
                        let mut line = String::new();
                        if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                            return;
                        }
                        let resp = match decode_request(line.as_bytes()) {
                            Ok(HelperRequest::Ping | HelperRequest::Status) => {
                                let guard = core_slot.lock().await;
                                let running = guard.is_some();
                                HelperResponse::Ok {
                                    status: HelperStatus {
                                        protocol_version: PROTOCOL_VERSION,
                                        core_running: running,
                                        core_version: Some("0.30.0".into()),
                                        core_pid: running.then_some(1),
                                        tun_enabled: false,
                                        restart_count: 0,
                                        gave_up: false,
                                        control_socket_path: Some(
                                            api_sock.display().to_string(),
                                        ),
                                    },
                                }
                            }
                            Ok(HelperRequest::ApplyCore { config_yaml, .. }) => {
                                let mut guard = core_slot.lock().await;
                                if guard.is_none() {
                                    atomic_write_private(
                                        &hdirs.config_yaml,
                                        config_yaml.as_bytes(),
                                    )
                                    .expect("write helper config");
                                    let child = ManagedCore::spawn(&meow_bin, &hdirs)
                                        .expect("spawn helper meow");
                                    let dl = std::time::Instant::now() + Duration::from_secs(5);
                                    while !hdirs.control_sock.exists()
                                        && std::time::Instant::now() < dl
                                    {
                                        tokio::time::sleep(Duration::from_millis(25)).await;
                                    }
                                    *guard = Some(child);
                                }
                                HelperResponse::Ok {
                                    status: HelperStatus {
                                        protocol_version: PROTOCOL_VERSION,
                                        core_running: true,
                                        core_version: Some("0.30.0".into()),
                                        core_pid: Some(1),
                                        tun_enabled: false,
                                        restart_count: 0,
                                        gave_up: false,
                                        control_socket_path: Some(
                                            api_sock.display().to_string(),
                                        ),
                                    },
                                }
                            }
                            Ok(HelperRequest::StopCore) => {
                                if let Some(mut c) = core_slot.lock().await.take() {
                                    c.stop_gracefully().await;
                                }
                                HelperResponse::Ok {
                                    status: HelperStatus {
                                        protocol_version: PROTOCOL_VERSION,
                                        core_running: false,
                                        core_version: Some("0.30.0".into()),
                                        core_pid: None,
                                        tun_enabled: false,
                                        restart_count: 0,
                                        gave_up: false,
                                        control_socket_path: Some(
                                            api_sock.display().to_string(),
                                        ),
                                    },
                                }
                            }
                            _ => HelperResponse::Error {
                                code: "unsupported".into(),
                                message: "unsupported".into(),
                            },
                        };
                        let encoded = encode_response(&resp).expect("encode resp");
                        let _ = w.write_all(&encoded).await;
                        let _ = w.flush().await;
                    });
                }
            }
        }
        if let Some(mut c) = srv_core.lock().await.take() {
            c.stop_gracefully().await;
        }
    });

    let port = pick_free_port();
    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
    let waker: SharedWaker = Arc::new(Mutex::new(None));
    let sysproxy = Arc::new(SystemProxyService::new(MockSystemProxy::new(
        OsProxySnapshot::default(),
        vec![],
    )));
    let helper_bridge = HelperBridge::new(
        HelperEndpointPolicy::IsolatedOverride(helper_sock),
        Arc::new(MacHelperInstaller),
        false,
    );

    let actor = tokio::spawn(run_backend_with_deps(
        BackendDeps {
            dirs: dirs.clone(),
            settings: AppSettings {
                mixed_port: port,
                ..AppSettings::default()
            },
            allow_auto_app_update: false,
            sysproxy,
            helper: helper_bridge,
            keychain: Arc::new(PlatformKeychain),
            intervals: BackendIntervals::PRODUCTION,
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        cmd_rx,
        ev_tx,
        waker,
    ));

    let dl = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut initial_core_mem = None;
    while tokio::time::Instant::now() < dl {
        for ev in drain_events(&ev_rx) {
            if let BackendEvent::ProcessMemory(m) = ev
                && let Some(bytes) = m.core_bytes
            {
                initial_core_mem = Some(bytes);
            }
        }
        if initial_core_mem.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        initial_core_mem.is_some(),
        "expected live core memory via /memory WS fallback"
    );

    cmd_tx
        .send(UiCommand::SetUiVisibility {
            main_visible: false,
            popover_visible: false,
        })
        .expect("hibernate");
    tokio::time::sleep(Duration::from_millis(250)).await;
    let _ = drain_events(&ev_rx);

    cmd_tx
        .send(UiCommand::SetUiVisibility {
            main_visible: true,
            popover_visible: false,
        })
        .expect("reopen");
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let mem_events: Vec<ProcessMemorySnapshot> = drain_events(&ev_rx)
        .into_iter()
        .filter_map(|ev| match ev {
            BackendEvent::ProcessMemory(m) => Some(m),
            _ => None,
        })
        .collect();

    cmd_tx.send(UiCommand::Quit).expect("quit");
    let _ = tokio::time::timeout(Duration::from_secs(6), actor).await;
    server_cancel.cancel();
    let _ = server_task.await;
    let _ = api_proxy_task.await;

    assert!(
        !mem_events.is_empty(),
        "reopen must emit ProcessMemory promptly"
    );
    assert!(
        mem_events.iter().all(|m| m.core_bytes.is_some()),
        "reopening main under privileged helper must never wipe core_bytes to None: {mem_events:?}"
    );
}

async fn open_proxy_tunnel(
    mixed_port: u16,
    target_host: &str,
    sink_port: u16,
) -> tokio::net::TcpStream {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", mixed_port))
        .await
        .expect("connect to meow mixed port");
    let req = format!(
        "CONNECT {target_host}:{sink_port} HTTP/1.1\r\nHost: {target_host}:{sink_port}\r\n\r\n"
    );
    stream
        .write_all(req.as_bytes())
        .await
        .expect("write CONNECT");

    let mut resp = Vec::new();
    let mut buf = [0u8; 256];
    tokio::time::timeout(Duration::from_secs(5), async {
        while !resp.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = stream.read(&mut buf).await.expect("read CONNECT resp");
            assert!(n > 0, "proxy closed before CONNECT response");
            resp.extend_from_slice(&buf[..n]);
        }
    })
    .await
    .expect("CONNECT handshake timeout");
    let resp_str = String::from_utf8_lossy(&resp);
    assert!(
        resp_str.contains(" 200 "),
        "expected HTTP 200 CONNECT for {target_host}:{sink_port}, got: {resp_str}"
    );

    stream
}

/// Drives one HTTP CONNECT tunnel through `mixed_port` to `target_host:sink_port`, sending
/// `up_bytes` payload and expecting `down_bytes` echoed/returned from the local sink.
async fn drive_http_connect_traffic(
    mixed_port: u16,
    target_host: &str,
    sink_port: u16,
    up_bytes: usize,
    down_bytes: usize,
    hold_before_close: Duration,
) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let mut stream = open_proxy_tunnel(mixed_port, target_host, sink_port).await;
    let payload = vec![b'P'; up_bytes];
    stream
        .write_all(&payload)
        .await
        .expect("write tunnel upload payload");

    let mut received = 0usize;
    let mut recv_buf = [0u8; 2048];
    tokio::time::timeout(Duration::from_secs(5), async {
        while received < down_bytes {
            let n = stream
                .read(&mut recv_buf)
                .await
                .expect("read tunnel download payload");
            assert!(n > 0, "sink closed early at {received}/{down_bytes} bytes");
            received += n;
        }
    })
    .await
    .expect("tunnel download timeout");

    if !hold_before_close.is_zero() {
        tokio::time::sleep(hold_before_close).await;
    }
    let _ = stream.shutdown().await;
}

#[tokio::test]
async fn domain_history_excludes_the_disabled_interval_even_if_the_consent_poll_fails() {
    use meowoo_model::StatsRange;
    use meowoo_platform::InMemoryCredentialStore;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    for (status, handoff) in [(200, true), (503, true), (503, false)] {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = AppDirs::from_root(tmp.path().into());
        let (emit, events) = test_emitter();
        let mut rt = isolated_runtime(
            &dirs,
            &AppSettings::default(),
            &Arc::new(InMemoryCredentialStore::default()),
            &emit,
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = CoreClient::new(ControlEndpoint::Tcp(listener.local_addr().unwrap()), None);
        rt.client = Some(client.clone());
        let initial = if handoff { 10 } else { 0 };
        let server = tokio::spawn(async move {
            for (code, total) in [(200, initial), (status, 100), (200, 100), (200, 130)] {
                let (socket, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(socket);
                let mut request = String::new();
                while !request.ends_with("\r\n\r\n") {
                    assert!(stream.read_line(&mut request).await.unwrap() > 0);
                }
                assert!(request.starts_with("GET /connections "));
                let body = serde_json::json!({
                    "downloadTotal": total,
                    "connections": [{
                        "id": "open", "chains": ["proxy"], "download": total,
                        "metadata": { "host": "private.example", "process": "Browser" }
                    }]
                })
                .to_string();
                let response = format!(
                    "HTTP/1.1 {code} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let now = unix_now();
        rt.accounting
            .sample_from_client(&client, rt.mode, &rt.settings, now, ACCOUNTING_RPC_TIMEOUT)
            .await;
        rt.handle_command(UiCommand::SetDomainHistory(true)).await;
        let BackendEvent::TrafficAccounting(at_consent) = events.try_recv().unwrap() else {
            panic!("expected domain consent confirmation");
        };
        assert!(at_consent.domain_history_enabled);
        assert_eq!(
            at_consent.today.proxy_down,
            if status == 200 { 100 } else { initial }
        );
        assert!(
            at_consent
                .sampled_rankings
                .values()
                .all(|r| r.domains.items.is_empty())
        );
        let saved = handoff.then(|| {
            let checkpoint = rt.accounting.checkpoint_for_update(now).unwrap();
            serde_json::from_slice(&serde_json::to_vec(&checkpoint).unwrap()).unwrap()
        });
        rt.accounting = TrafficAccountingRuntime::load(dirs.traffic_ledger_json.clone(), now);
        if let Some(saved) = saved {
            rt.accounting
                .resume_live_core(&client, rt.mode, &rt.settings, now, Some(saved))
                .await;
        } else {
            rt.accounting
                .sample_from_client(&client, rt.mode, &rt.settings, now, ACCOUNTING_RPC_TIMEOUT)
                .await;
        }
        let summary = rt
            .accounting
            .next_summary_to_emit(true, true, now, &rt.settings)
            .unwrap();
        assert!(summary.domain_history_enabled);
        let ranks = &summary.sampled_rankings[&StatsRange::Today];
        assert!(ranks.domains.items.is_empty());
        assert_eq!(ranks.apps.sampled_bytes, 100);
        assert_eq!(summary.today.proxy_down, 100);
        rt.accounting.flush_if_dirty(now);
        assert!(
            !std::fs::read_to_string(&dirs.traffic_ledger_json)
                .unwrap()
                .contains("private.example")
        );

        rt.accounting
            .sample_from_client(&client, rt.mode, &rt.settings, now, ACCOUNTING_RPC_TIMEOUT)
            .await;
        let summary = rt
            .accounting
            .next_summary_to_emit(true, true, now, &rt.settings)
            .unwrap();
        let ranks = &summary.sampled_rankings[&StatsRange::Today];
        assert_eq!(ranks.domains.items[0].name, "private.example");
        assert_eq!(ranks.domains.sampled_bytes, 30);
        assert_eq!(ranks.apps.sampled_bytes, 130);
        assert_eq!(summary.today.proxy_down, 130);
        assert_eq!(
            summary
                .active_subscription_usage
                .unwrap()
                .cycle_weighted_proxy_bytes,
            130
        );
        server.await.unwrap();
    }
}

#[tokio::test]
async fn live_backend_hibernation_traffic_accounting_persists_across_core_and_app_restart_and_prunes_90d()
 {
    use meowoo_model::{
        SECS_PER_HOUR, SubscriptionUsageConfig, TRAFFIC_RETENTION_HOURS, TrafficAccountingSummary,
        TrafficLedger, TrafficSplitBytes,
    };
    use meowoo_platform::InMemoryCredentialStore;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().to_path_buf());
    if CoreStore::new(dirs.clone(), None).resolve_binary().is_err() {
        return;
    }
    dirs.ensure_layout().expect("layout");

    // 1. Seed `traffic_ledger.json` in isolated MEOWOO_DATA_DIR with one expired (>90d) bucket
    //    and one retained (10d) bucket to verify automatic startup & flush pruning.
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

    // 2. Local loopback TCP sink: reads client payload, sends fixed 4096-byte response.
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
                        // Keep connection open and drain remaining upload until client closes.
                        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
                        while tokio::time::Instant::now() < deadline {
                            match tokio::time::timeout(
                                Duration::from_millis(500),
                                conn.read(&mut buf),
                            )
                            .await
                            {
                                Ok(Ok(0)) | Ok(Err(_)) => break,
                                Ok(Ok(_)) => continue,
                                Err(_) => continue,
                            }
                        }
                    });
                }
            }
        }
    });

    // 3. Minimal loopback HTTP CONNECT upstream proxy so real `meow` routes `proxy-sink.test`
    //    over a non-DIRECT proxy chain (`Local-Proxy-Node` -> `节点选择`).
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

    // 4. Write local profile with explicit DIRECT and Proxy split rules.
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

    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(64);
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

    // Wait for core Running + initial pruned TrafficAccounting summary.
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

    // 5. Import split profile and wait for active subscription ID + initial auto delay test to settle.
    cmd_tx
        .send(UiCommand::AddLocalProfile {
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

    // 6. Configure quota/reset day and calibrate baseline on active subscription.
    cmd_tx
        .send(UiCommand::ConfigureSubscriptionUsage {
            subscription_id: sub_id.clone(),
            config: SubscriptionUsageConfig {
                enabled: true,
                quota_bytes: Some(100_000_000),
                reset_day: Some(15),
                reset_offset: Default::default(),
            },
        })
        .expect("send ConfigureSubscriptionUsage");
    cmd_tx
        .send(UiCommand::CalibrateSubscriptionUsage {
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

    // 7. Enter StreamProfile::Hibernate and drive REAL Proxy + Direct traffic.
    cmd_tx
        .send(UiCommand::SetUiVisibility {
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

    // Verify disk ledger was ALREADY flushed atomically while hibernating with accurate split.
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

    // 8. Reopen main window -> backend immediately pushes aggregated TrafficAccounting summary.
    cmd_tx
        .send(UiCommand::SetUiVisibility {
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

    // 9. Restart core via SetMixedPort(port2), drive more proxy traffic, verify totals & baseline accumulate cleanly.
    cmd_tx
        .send(UiCommand::SetMixedPort(port2))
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

    // 10. Quit actor and perform FULL app/backend restart against the SAME isolated MEOWOO_DATA_DIR.
    cmd_tx.send(UiCommand::Quit).expect("quit first actor");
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

    let (cmd_tx2, cmd_rx2) = mpsc::sync_channel::<UiCommand>(64);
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

    cmd_tx2.send(UiCommand::Quit).expect("quit second actor");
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

    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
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

    // 1. AddRemoteSubscription -> expire=1800000000 maps to Some("2027-01-15").
    cmd_tx
        .send(UiCommand::AddRemoteSubscription {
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

    // 2. RefreshSubscription -> updated expire=1831536000 maps to Some("2028-01-15").
    let _ = drain_events(&ev_rx);
    cmd_tx
        .send(UiCommand::RefreshSubscription(meta1.id.clone()))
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

    // 3. RefreshSubscription -> expire=0 clears expire_date to None.
    let _ = drain_events(&ev_rx);
    cmd_tx
        .send(UiCommand::RefreshSubscription(meta1.id.clone()))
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

    // 4. Calibrate then DeleteSubscription -> removes ledger entry cleanly on disk.
    cmd_tx
        .send(UiCommand::CalibrateSubscriptionUsage {
            subscription_id: meta1.id.clone(),
            used_bytes: 123_456,
        })
        .expect("calibrate before delete");
    tokio::time::sleep(Duration::from_millis(120)).await;
    cmd_tx
        .send(UiCommand::DeleteSubscription(meta1.id.clone()))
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

    cmd_tx.send(UiCommand::Quit).expect("quit");
    tokio::time::timeout(Duration::from_secs(6), actor)
        .await
        .expect("shutdown timeout")
        .expect("actor panic");
    let _ = server_task.await;
}

#[tokio::test]
async fn live_backend_applies_dns_strategy_and_ipv6_and_rolls_back_on_failure() {
    use meowoo_model::{DnsConfigStrategy, LogLevel};

    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().to_path_buf());
    dirs.ensure_layout().expect("layout");

    let store = CoreStore::new(dirs.clone(), None);
    if store.resolve_binary().is_err() {
        eprintln!("skipping live_backend_applies_dns_strategy_and_ipv6: no meow binary");
        return;
    }

    let dns_port = pick_free_port();
    let sub_yaml = format!(
        r#"
hosts:
  edge-alias.example.test: edge-origin.example.test
dns:
  enable: true
  use-hosts: true
  listen: 127.0.0.1:{dns_port}
  nameserver:
    - https://doh.pub/dns-query
  nftset:
    cn: inet#table#set
proxies: []
proxy-groups:
  - name: 节点选择
    type: select
    proxies:
      - DIRECT
rules:
  - MATCH,节点选择
"#
    );
    let sub_file = tmp.path().join("profile.yaml");
    std::fs::write(&sub_file, &sub_yaml).expect("write subscription profile");

    let port = pick_free_port();
    let settings = AppSettings {
        mixed_port: port,
        ..AppSettings::default()
    };
    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(64);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
    let waker: SharedWaker = Arc::new(Mutex::new(None));

    let actor_dirs = dirs.clone();
    let actor_hosts = actor_dirs.root.join("isolated-etc-hosts");
    let actor = tokio::spawn(async move {
        run_backend_with_launch(
            BackendLaunch {
                tray_usage: None,
                after_app_update: false,
                dirs: actor_dirs,
                settings,
                allow_auto_app_update: false,
                helper_policy: HelperEndpointPolicy::DisabledForIsolation {
                    reason: "dns strategy live test",
                },
                sysproxy_policy: SystemProxyPolicy::DisabledForIsolation {
                    reason: "dns strategy live test",
                },
                system_hosts_path: actor_hosts,
                on_before_app_update_handoff: None,
                shutdown: CancellationToken::new(),
            },
            cmd_rx,
            ev_tx,
            waker,
        )
        .await;
    });

    let mut running = false;
    let dl = tokio::time::Instant::now() + Duration::from_secs(8);
    while tokio::time::Instant::now() < dl {
        for ev in drain_events(&ev_rx) {
            if matches!(ev, BackendEvent::CoreStatus(CoreStatus::Running { .. })) {
                running = true;
            }
        }
        if running {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert!(running, "backend did not reach Running");

    cmd_tx
        .send(UiCommand::AddLocalProfile {
            name: "DNS Test".into(),
            path: sub_file.to_string_lossy().into_owned(),
        })
        .expect("send AddLocalProfile");
    let mut imported_id: Option<String> = None;
    let dl_imp = tokio::time::Instant::now() + Duration::from_secs(8);
    while tokio::time::Instant::now() < dl_imp {
        for ev in drain_events(&ev_rx) {
            if let BackendEvent::Subscriptions(subs, active) = ev
                && !subs.is_empty()
            {
                imported_id = active;
            }
        }
        if imported_id.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    let sub_id = imported_id.expect("active subscription id after import");

    let cfg_initial: serde_json::Value = serde_saphyr::from_str(
        &std::fs::read_to_string(&dirs.config_yaml).expect("read config.yaml"),
    )
    .expect("parse config.yaml");
    assert_eq!(cfg_initial["ipv6"], false);
    assert!(cfg_initial["dns"].get("ipv6").is_none());
    assert_eq!(cfg_initial["dns"]["use-hosts"], true);
    assert_eq!(
        cfg_initial["dns"]["listen"],
        format!("127.0.0.1:{dns_port}")
    );
    assert!(cfg_initial["dns"].get("nftset").is_none());
    assert_eq!(
        cfg_initial["hosts"]["edge-alias.example.test"],
        "edge-origin.example.test"
    );

    cmd_tx.send(UiCommand::SetIpv6(true)).expect("SetIpv6 true");
    let dl_v6 = tokio::time::Instant::now() + Duration::from_secs(6);
    loop {
        if let Ok(raw) = std::fs::read_to_string(&dirs.settings_json)
            && let Ok(disk) = serde_json::from_str::<AppSettings>(&raw)
            && disk.ipv6
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < dl_v6,
            "SetIpv6(true) did not persist to settings.json"
        );
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    let cfg_v6: serde_json::Value = serde_saphyr::from_str(
        &std::fs::read_to_string(&dirs.config_yaml).expect("read config.yaml"),
    )
    .expect("parse config.yaml");
    assert_eq!(cfg_v6["ipv6"], true);
    assert!(cfg_v6["dns"].get("ipv6").is_none());
    assert_eq!(
        cfg_v6["hosts"]["edge-alias.example.test"],
        "edge-origin.example.test"
    );

    cmd_tx
        .send(UiCommand::SetDnsStrategy(DnsConfigStrategy::Override))
        .expect("SetDnsStrategy Override");
    let dl_ov = tokio::time::Instant::now() + Duration::from_secs(6);
    loop {
        if let Ok(raw) = std::fs::read_to_string(&dirs.settings_json)
            && let Ok(disk) = serde_json::from_str::<AppSettings>(&raw)
            && disk.dns_strategy == DnsConfigStrategy::Override
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < dl_ov,
            "SetDnsStrategy(Override) did not persist to settings.json"
        );
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    let cfg_ov: serde_json::Value = serde_saphyr::from_str(
        &std::fs::read_to_string(&dirs.config_yaml).expect("read config.yaml"),
    )
    .expect("parse config.yaml");
    assert!(cfg_ov.get("hosts").is_none());
    assert!(cfg_ov["dns"].get("listen").is_none());
    assert_eq!(
        cfg_ov["dns"]["default-nameserver"],
        serde_json::json!(["223.5.5.5", "119.29.29.29"])
    );
    assert_eq!(cfg_ov["ipv6"], true);
    assert!(cfg_ov["dns"].get("ipv6").is_none());

    let cached_profile = dirs.profile_path(&sub_id);
    let original_profile = std::fs::read_to_string(&cached_profile).expect("read cached profile");
    std::fs::write(&cached_profile, "not: [valid: yaml").expect("corrupt cached profile");
    let _ = drain_events(&ev_rx);

    cmd_tx
        .send(UiCommand::SetDnsStrategy(DnsConfigStrategy::Subscription))
        .expect("send failing SetDnsStrategy");
    cmd_tx
        .send(UiCommand::SetIpv6(false))
        .expect("send failing SetIpv6");
    cmd_tx
        .send(UiCommand::SetDnsMode(meowoo_model::DnsMode::RedirHost))
        .expect("send failing SetDnsMode");
    cmd_tx
        .send(UiCommand::SetDnsUpstream(
            "https://1.1.1.1/dns-query".into(),
        ))
        .expect("send failing SetDnsUpstream");
    let mut error_toasts = 0usize;
    let mut rollback_settings_events: Vec<AppSettings> = Vec::new();
    let dl_rb = tokio::time::Instant::now() + Duration::from_secs(6);
    while tokio::time::Instant::now() < dl_rb {
        for ev in drain_events(&ev_rx) {
            match ev {
                BackendEvent::Toast(t)
                    if t.level == ToastLevel::Error && t.title.contains("应用配置失败") =>
                {
                    error_toasts += 1;
                }
                BackendEvent::Settings(s) => {
                    rollback_settings_events.push(*s);
                }
                _ => {}
            }
        }
        if error_toasts >= 4 && rollback_settings_events.len() >= 4 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert!(
        error_toasts >= 4,
        "expected 4 rollback error toasts, got {error_toasts}"
    );
    assert!(
        rollback_settings_events.len() >= 4,
        "expected 4 authoritative BackendEvent::Settings rollback syncs, got {}",
        rollback_settings_events.len()
    );
    for synced in &rollback_settings_events {
        assert_eq!(synced.dns_strategy, DnsConfigStrategy::Override);
        assert!(synced.ipv6);
        assert_eq!(synced.dns_mode, meowoo_model::DnsMode::FakeIp);
        assert_eq!(synced.dns_upstream, meowoo_model::DEFAULT_DNS_UPSTREAM);
    }

    // Verify disk `settings.json` was never overwritten by the failed applies.
    let disk_after_rollback: AppSettings = serde_json::from_str(
        &std::fs::read_to_string(&dirs.settings_json).expect("read settings.json"),
    )
    .expect("parse settings.json");
    assert_eq!(
        disk_after_rollback.dns_strategy,
        DnsConfigStrategy::Override
    );
    assert!(disk_after_rollback.ipv6);
    assert_eq!(disk_after_rollback.dns_mode, meowoo_model::DnsMode::FakeIp);
    assert_eq!(
        disk_after_rollback.dns_upstream,
        meowoo_model::DEFAULT_DNS_UPSTREAM
    );

    std::fs::write(&cached_profile, &original_profile).expect("restore cached profile");
    cmd_tx
        .send(UiCommand::SetLogLevel(LogLevel::Warning))
        .expect("send SetLogLevel");
    let dl_chk = tokio::time::Instant::now() + Duration::from_secs(5);
    let persisted: AppSettings = loop {
        if let Ok(raw) = std::fs::read_to_string(&dirs.settings_json)
            && let Ok(disk) = serde_json::from_str::<AppSettings>(&raw)
            && disk.log_level == LogLevel::Warning
        {
            break disk;
        }
        assert!(
            tokio::time::Instant::now() < dl_chk,
            "SetLogLevel did not persist"
        );
        tokio::time::sleep(Duration::from_millis(40)).await;
    };
    assert_eq!(
        persisted.dns_strategy,
        DnsConfigStrategy::Override,
        "failed SetDnsStrategy must roll back in-memory settings"
    );
    assert!(
        persisted.ipv6,
        "failed SetIpv6 must roll back in-memory settings"
    );

    cmd_tx.send(UiCommand::Quit).expect("quit");
    tokio::time::timeout(Duration::from_secs(6), actor)
        .await
        .expect("shutdown timeout")
        .expect("actor panic");
}

#[tokio::test]
async fn usage_alerts_calibration_does_not_consume_a_crossing_from_the_previous_sample() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let temp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(temp.path().into());
    dirs.ensure_layout().unwrap();
    let (emit, events) = test_emitter();
    let mut settings = AppSettings {
        active_subscription_id: Some("local".into()),
        subscriptions: vec![SubscriptionMeta {
            id: "local".into(),
            kind: SubscriptionKind::LocalFile,
            ..Default::default()
        }],
        ..Default::default()
    };
    settings.usage_estimate_mut(Some("local")).quota_bytes = Some(100 << 30);
    let mut rt = isolated_runtime(&dirs, &settings, &Arc::default(), &emit);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    rt.client = Some(CoreClient::new(
        ControlEndpoint::Tcp(listener.local_addr().unwrap()),
        None,
    ));
    let server = tokio::spawn(async move {
        for gb in [10u64, 12, 13] {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 8192];
            let n = socket.read(&mut request).await.unwrap();
            assert!(request[..n].starts_with(b"GET /connections "));
            let total = gb << 30;
            let body = format!(
                r#"{{"downloadTotal":{total},"connections":[{{"id":"a","chains":["proxy"],"download":{total}}}]}}"#
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        }
    });
    rt.sample_usage(UsageRefresh::Sample).await;
    assert!(
        rt.accounting
            .calibrate_subscription("local", 79 << 30, unix_now())
    );
    let cmd = UiCommand::CalibrateSubscriptionUsage {
        subscription_id: "local".into(),
        used_bytes: 79 << 30,
    };
    rt.handle_command(cmd).await;
    assert!(
        rt.settings.usage_estimates["local"]
            .fired_alerts_by_cycle
            .is_empty()
    );
    assert!(
        !events
            .try_iter()
            .any(|e| matches!(e, BackendEvent::Toast(_)))
    );
    rt.sample_usage(UsageRefresh::Sample).await;
    let cycle = meowoo_model::billing_cycle_key_utc(unix_now(), 1);
    assert_eq!(
        rt.settings.usage_estimates["local"].fired_alerts_by_cycle[&cycle],
        [80]
    );
    assert!(
        events
            .try_iter()
            .any(|e| matches!(e, BackendEvent::Toast(t) if t.title.contains("80%")))
    );
    server.await.unwrap();
}

#[tokio::test]
async fn usage_alerts_calibration_commands_keep_the_resident_thresholds_across_window_saves() {
    let tmp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(tmp.path().into());
    let (emit, events) = test_emitter();
    let mut settings = AppSettings {
        active_subscription_id: Some("primary".into()),
        subscriptions: ["primary", "backup"]
            .map(|id| SubscriptionMeta {
                id: id.into(),
                name: "Private plan".into(),
                kind: SubscriptionKind::LocalFile,
                ..Default::default()
            })
            .into(),
        ..Default::default()
    };
    let mut window = settings.clone();
    let cfg = window.usage_estimate_mut(Some("backup"));
    cfg.quota_bytes = Some(200 << 30);
    cfg.system_notifications_enabled = true;
    let cycle = meowoo_model::billing_cycle_key_utc(unix_now(), 1);
    cfg.fired_alerts_by_cycle.insert(cycle.clone(), vec![100]);
    let calibrate = |gb: u64| UiCommand::CalibrateSubscriptionUsage {
        subscription_id: "backup".into(),
        used_bytes: gb << 30,
    };
    let mut jobs = CoreUpdateJobs::default();
    let credentials = Arc::default();
    for (cmd, expected) in [
        (UiCommand::SaveSettings(window.clone()), None),
        (calibrate(184), Some((ToastLevel::Warning, "90%"))),
        (UiCommand::SaveSettings(window), None),
        (calibrate(188), None),
        (calibrate(206), Some((ToastLevel::Error, "超出"))),
    ] {
        dispatch_isolated(cmd, &dirs, &mut settings, &credentials, &mut jobs, &emit).await;
        let toasts: Vec<_> = events
            .try_iter()
            .filter_map(|event| match event {
                BackendEvent::Toast(notice) => Some(notice),
                _ => None,
            })
            .collect();
        if let Some((level, title)) = expected {
            assert_eq!(toasts.len(), 1);
            assert_eq!(toasts[0].level, level);
            assert!(toasts[0].title.contains(title));
            assert!(!toasts[0].title.contains("Private plan"));
        } else {
            assert!(toasts.is_empty(), "{toasts:?}");
        }
    }
    assert_eq!(settings.active_subscription_id.as_deref(), Some("primary"));
    assert!(!settings.usage_estimates.contains_key("primary"));
    let backup = &settings.usage_estimates["backup"];
    assert!(backup.system_notifications_enabled);
    assert_eq!(backup.fired_alerts_by_cycle[&cycle], [80, 90, 100]);
}

#[test]
fn legacy_usage_alerts_require_explicit_opt_in_for_system_notifications() {
    let settings: AppSettings = serde_json::from_str(
        r#"{"usage_estimates":{"sub-1":{"alerts_enabled":true,"alert_thresholds_pct":[75,95],"fired_alerts_by_cycle":{"2026-12-01":[75]}}}}"#,
    )
    .unwrap();
    let cfg = &settings.usage_estimates["sub-1"];
    assert!(cfg.alerts_enabled);
    assert!(!cfg.system_notifications_enabled);
    assert_eq!(cfg.alert_thresholds_pct, [75, 95]);
    assert_eq!(cfg.fired_alerts_by_cycle["2026-12-01"], [75]);
}

#[test]
fn app_settings_json_roundtrip_preserves_usage_estimates_and_migrates_legacy_dns_upstream() {
    use std::collections::BTreeMap;

    use meowoo_model::{
        DEFAULT_DNS_UPSTREAM, DnsConfigStrategy, NodeMultiplier, StatsUsageConfig, UsageCalibration,
    };

    let mut node_overrides = BTreeMap::new();
    node_overrides.insert("HK-01 2x".to_string(), NodeMultiplier::from_milli(2000));
    let mut fired = BTreeMap::new();
    fired.insert("2026-12".to_string(), vec![80, 90]);

    let mut settings = AppSettings {
        theme: meowoo_model::ThemePreference::Light,
        dns_strategy: DnsConfigStrategy::Override,
        ipv6: true,
        dns_upstream: "https://1.1.1.1/dns-query".into(),
        auto_check_app_update: false,
        update_channel: UpdateChannel::Alpha,
        ..AppSettings::default()
    };
    settings.usage_estimates.insert(
        "sub-1".to_string(),
        StatsUsageConfig {
            quota_bytes: Some(200 * 1024 * 1024 * 1024),
            reset_day: 15,
            reset_offset: meowoo_model::BillingOffset::from(480),
            auto_parse_multiplier: false,
            node_multiplier_overrides: node_overrides,
            alerts_enabled: true,
            system_notifications_enabled: true,
            alert_thresholds_pct: vec![75, 95, 100],
            calibration: Some(UsageCalibration {
                cycle_key: "2026-12".into(),
                calibrated_used_bytes: 42_000_000_000,
                baseline_weighted_bytes: 12_000_000_000,
                updated_label: "2026-12-05".into(),
                anchored_at_unix: 0,
            }),
            fired_alerts_by_cycle: fired,
        },
    );

    let serialized = serde_json::to_string_pretty(&settings).expect("serialize AppSettings");
    let roundtripped: AppSettings =
        serde_json::from_str(&serialized).expect("deserialize AppSettings");
    assert_eq!(roundtripped, settings);
    assert_eq!(roundtripped.dns_upstream, "https://1.1.1.1/dns-query");
    assert_eq!(
        roundtripped
            .usage_estimates
            .get("sub-1")
            .and_then(|c| c.quota_bytes),
        Some(200 * 1024 * 1024 * 1024)
    );
    assert_eq!(
        roundtripped
            .usage_estimates
            .get("sub-1")
            .map(|c| c.reset_day),
        Some(15)
    );

    // Legacy JSON without `dns_strategy` migrates `1.1.1.1` -> domestic default while
    // preserving PR #37's `usage_estimates` and other fields intact.
    let mut legacy_val: serde_json::Value =
        serde_json::from_str(&serialized).expect("parse serialized json");
    legacy_val
        .as_object_mut()
        .expect("json object")
        .remove("dns_strategy");
    let migrated: AppSettings =
        serde_json::from_value(legacy_val).expect("deserialize legacy settings");
    assert_eq!(migrated.dns_strategy, DnsConfigStrategy::Subscription);
    assert_eq!(migrated.dns_upstream, DEFAULT_DNS_UPSTREAM);
    assert_eq!(migrated.usage_estimates, settings.usage_estimates);
    assert_eq!(migrated.theme, settings.theme);
    assert_eq!(
        migrated.auto_check_app_update,
        settings.auto_check_app_update
    );
    assert_eq!(migrated.update_channel, settings.update_channel);
}

#[tokio::test]
async fn failing_dns_strategy_rollback_converges_with_concurrent_settings_mutations() {
    use meowoo_model::{AppState, DnsConfigStrategy, LogLevel, StatsUsageConfig, ThemePreference};

    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().to_path_buf());
    dirs.ensure_layout().expect("layout");

    // Pre-seed a corrupt active profile so SetDnsStrategy reliably fails validation and
    // triggers a BackendEvent::Settings rollback regardless of whether `meow` is installed.
    let sub_id = "sub-corrupt".to_string();
    std::fs::write(dirs.profile_path(&sub_id), "not: [valid: yaml").expect("write corrupt profile");

    let initial_settings = AppSettings {
        mixed_port: pick_free_port(),
        theme: ThemePreference::Dark,
        dns_strategy: DnsConfigStrategy::Subscription,
        auto_check_app_update: true,
        update_channel: UpdateChannel::Stable,
        log_level: LogLevel::Info,
        active_subscription_id: Some(sub_id.clone()),
        ..AppSettings::default()
    };
    save_settings(&dirs, &initial_settings).unwrap();

    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(64);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
    let waker: SharedWaker = Arc::new(Mutex::new(None));

    let actor_dirs = dirs.clone();
    let actor_hosts = actor_dirs.root.join("isolated-etc-hosts");
    let actor_settings = initial_settings.clone();
    let actor = tokio::spawn(async move {
        run_backend_with_launch(
            BackendLaunch {
                tray_usage: None,
                after_app_update: false,
                dirs: actor_dirs,
                settings: actor_settings,
                allow_auto_app_update: false,
                helper_policy: HelperEndpointPolicy::DisabledForIsolation {
                    reason: "rollback convergence test",
                },
                sysproxy_policy: SystemProxyPolicy::DisabledForIsolation {
                    reason: "rollback convergence test",
                },
                system_hosts_path: actor_hosts,
                on_before_app_update_handoff: None,
                shutdown: CancellationToken::new(),
            },
            cmd_rx,
            ev_tx,
            waker,
        )
        .await;
    });

    // Simulated UI AppState starting from the same initial settings.
    let mut ui_app = AppState::default();
    ui_app.settings = initial_settings.clone();

    // Phase 1 (immediate burst): failing SetDnsStrategy queued right ahead of
    // SaveSettings(Light + AuroraMist + usage_estimates), SetAutoCheckAppUpdate(false),
    // SetUpdateChannel(Alpha), and SetLogLevel(Debug).
    let mut next_saved = ui_app.settings.clone();
    next_saved.theme = ThemePreference::Light;
    next_saved.window_material = meowoo_model::WindowMaterial::Glass;
    next_saved.usage_estimates.insert(
        sub_id.clone(),
        StatsUsageConfig {
            quota_bytes: Some(500 * 1024 * 1024 * 1024),
            reset_day: 5,
            ..StatsUsageConfig::default()
        },
    );

    // Apply optimistic UI mutations matching what the frontend does before sending commands.
    ui_app.settings.dns_strategy = DnsConfigStrategy::Override;
    ui_app.settings.theme = next_saved.theme;
    ui_app.settings.window_material = next_saved.window_material;
    ui_app.settings.usage_estimates = next_saved.usage_estimates.clone();
    ui_app.settings.auto_check_app_update = false;
    ui_app.settings.update_channel = UpdateChannel::Alpha;
    ui_app.settings.log_level = LogLevel::Debug;

    cmd_tx
        .send(UiCommand::SetDnsStrategy(DnsConfigStrategy::Override))
        .expect("send failing SetDnsStrategy");
    cmd_tx
        .send(UiCommand::SaveSettings(next_saved.clone()))
        .expect("send SaveSettings");
    cmd_tx
        .send(UiCommand::SetAutoCheckAppUpdate(false))
        .expect("send SetAutoCheckAppUpdate");
    cmd_tx
        .send(UiCommand::SetUpdateChannel(UpdateChannel::Alpha))
        .expect("send SetUpdateChannel");
    cmd_tx
        .send(UiCommand::SetLogLevel(LogLevel::Debug))
        .expect("send SetLogLevel");

    let dl1 = tokio::time::Instant::now() + Duration::from_secs(6);
    let mut saw_rollback_toast = false;
    let mut settings_sync_count = 0usize;
    while tokio::time::Instant::now() < dl1 {
        for ev in drain_events(&ev_rx) {
            if matches!(
                &ev,
                BackendEvent::Toast(t)
                    if t.level == ToastLevel::Error && t.title.contains("应用配置失败")
            ) {
                saw_rollback_toast = true;
            }
            if matches!(&ev, BackendEvent::Settings(_)) {
                settings_sync_count += 1;
            }
            ui_app.apply_event(ev);
        }
        if saw_rollback_toast
            && settings_sync_count >= 5
            && ui_app.settings.log_level == LogLevel::Debug
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(saw_rollback_toast, "expected SetDnsStrategy rollback toast");

    let disk_phase1: AppSettings = serde_json::from_str(
        &std::fs::read_to_string(&dirs.settings_json).expect("read settings.json phase 1"),
    )
    .expect("parse settings.json phase 1");
    assert_eq!(ui_app.settings, disk_phase1);
    assert_eq!(
        ui_app.settings.dns_strategy,
        DnsConfigStrategy::Subscription
    );
    assert_eq!(ui_app.settings.theme, ThemePreference::Light);
    assert_eq!(
        ui_app.settings.window_material,
        meowoo_model::WindowMaterial::Glass
    );
    assert_eq!(ui_app.settings.usage_estimates, next_saved.usage_estimates);
    assert!(!ui_app.settings.auto_check_app_update);
    assert_eq!(ui_app.settings.update_channel, UpdateChannel::Alpha);
    assert_eq!(ui_app.settings.log_level, LogLevel::Debug);

    // Phase 2 (staggered): send failing SetDnsStrategy, observe its rollback event first
    // while a new SaveSettings + SetAutoCheckAppUpdate + SetUpdateChannel follow right behind.
    let mut next_saved_2 = ui_app.settings.clone();
    next_saved_2.theme = ThemePreference::System;
    next_saved_2.window_material = meowoo_model::WindowMaterial::Solid;

    let mut phase2_rollback_toast = false;
    let mut phase2_settings_syncs = 0usize;

    ui_app.settings.dns_strategy = DnsConfigStrategy::Override;
    cmd_tx
        .send(UiCommand::SetDnsStrategy(DnsConfigStrategy::Override))
        .expect("send staggered failing SetDnsStrategy");
    tokio::time::sleep(Duration::from_millis(25)).await;
    for ev in drain_events(&ev_rx) {
        if matches!(
            &ev,
            BackendEvent::Toast(t)
                if t.level == ToastLevel::Error && t.title.contains("应用配置失败")
        ) {
            phase2_rollback_toast = true;
        }
        if matches!(&ev, BackendEvent::Settings(_)) {
            phase2_settings_syncs += 1;
        }
        ui_app.apply_event(ev);
    }

    ui_app.settings.theme = next_saved_2.theme;
    ui_app.settings.window_material = next_saved_2.window_material;
    ui_app.settings.auto_check_app_update = true;
    ui_app.settings.update_channel = UpdateChannel::Stable;
    cmd_tx
        .send(UiCommand::SaveSettings(next_saved_2.clone()))
        .expect("send staggered SaveSettings");
    cmd_tx
        .send(UiCommand::SetAutoCheckAppUpdate(true))
        .expect("send staggered SetAutoCheckAppUpdate");
    cmd_tx
        .send(UiCommand::SetUpdateChannel(UpdateChannel::Stable))
        .expect("send staggered SetUpdateChannel");

    let dl2 = tokio::time::Instant::now() + Duration::from_secs(6);
    while tokio::time::Instant::now() < dl2 {
        for ev in drain_events(&ev_rx) {
            if matches!(
                &ev,
                BackendEvent::Toast(t)
                    if t.level == ToastLevel::Error && t.title.contains("应用配置失败")
            ) {
                phase2_rollback_toast = true;
            }
            if matches!(&ev, BackendEvent::Settings(_)) {
                phase2_settings_syncs += 1;
            }
            ui_app.apply_event(ev);
        }
        if phase2_rollback_toast && phase2_settings_syncs >= 4 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        phase2_rollback_toast && phase2_settings_syncs >= 4,
        "expected phase 2 rollback toast and 4 BackendEvent::Settings syncs, got toast={phase2_rollback_toast}, syncs={phase2_settings_syncs}"
    );

    let disk_phase2: AppSettings = serde_json::from_str(
        &std::fs::read_to_string(&dirs.settings_json).expect("read settings.json phase 2"),
    )
    .expect("parse settings.json phase 2");
    assert_eq!(ui_app.settings, disk_phase2);
    assert_eq!(
        ui_app.settings.dns_strategy,
        DnsConfigStrategy::Subscription
    );
    assert_eq!(ui_app.settings.theme, ThemePreference::System);
    assert_eq!(
        ui_app.settings.window_material,
        meowoo_model::WindowMaterial::Solid
    );
    assert!(ui_app.settings.auto_check_app_update);
    assert_eq!(ui_app.settings.update_channel, UpdateChannel::Stable);

    cmd_tx.send(UiCommand::Quit).expect("quit");
    tokio::time::timeout(Duration::from_secs(6), actor)
        .await
        .expect("shutdown timeout")
        .expect("actor panic");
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

    // 1. Hidden + not taking over -> full Hibernate (0 WS connections).
    streams.set_visibility(
        UiVisibility {
            main_visible: false,
            popover_visible: false,
        },
        Some(&client),
        true,
        LogLevel::Info,
        &emit,
    );
    assert_eq!(streams.active_profile(), StreamProfile::Hibernate);
    wait_routes(&active_by_route, &[]).await;

    // 2. Enable takeover while hidden -> TrafficOnly (ONLY /traffic connected, receives live frame).
    streams.set_taking_over(true, Some(&client), true, LogLevel::Info, &emit);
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

    // 3. Open main window -> Full (all 4 streams), then close main window -> drops to TrafficOnly.
    streams.set_visibility(
        UiVisibility {
            main_visible: true,
            popover_visible: false,
        },
        Some(&client),
        true,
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
    streams.set_visibility(
        UiVisibility {
            main_visible: false,
            popover_visible: false,
        },
        Some(&client),
        true,
        LogLevel::Info,
        &emit,
    );
    assert_eq!(streams.active_profile(), StreamProfile::TrafficOnly);
    wait_routes(&active_by_route, &[("/traffic", 1)]).await;

    // 4. Disable takeover while hidden -> drops /traffic back to Hibernate (0 WS connections).
    streams.set_taking_over(false, Some(&client), true, LogLevel::Info, &emit);
    assert_eq!(streams.active_profile(), StreamProfile::Hibernate);
    wait_routes(&active_by_route, &[]).await;

    server_cancel.cancel();
    let _ = server.await;
}

#[tokio::test]
async fn live_backend_hidden_window_takeover_streams_traffic_for_tray_and_hibernates_when_off() {
    use meowoo_platform::InMemoryCredentialStore;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().to_path_buf());
    if CoreStore::new(dirs.clone(), None).resolve_binary().is_err() {
        return;
    }
    dirs.ensure_layout().expect("layout");

    // Local sink so traffic routed through `mixed_port` generates real non-zero throughput.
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
                        let reply = vec![b'R'; 32 * 1024];
                        let _ = conn.write_all(&reply).await;
                        let _ = conn.flush().await;
                    });
                }
            }
        }
    });

    let mut settings = AppSettings::default();
    let port_probe = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    settings.mixed_port =
        Port::try_new(port_probe.local_addr().expect("port").port()).expect("valid port");
    drop(port_probe);
    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(64);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
    // Start with main window closed (headless daemon / closed-window state).
    cmd_tx
        .send(UiCommand::SetUiVisibility {
            main_visible: false,
            popover_visible: false,
        })
        .expect("send initial hidden visibility");

    let sysproxy = Arc::new(SystemProxyService::new(
        meowoo_platform::InMemorySystemProxy::default(),
    ));
    let helper = HelperBridge::new(
        HelperEndpointPolicy::DisabledForIsolation {
            reason: "unit test",
        },
        Arc::new(MacHelperInstaller),
        false,
    );
    let actor = tokio::spawn(run_backend_with_deps(
        BackendDeps {
            dirs: dirs.clone(),
            settings,
            allow_auto_app_update: false,
            sysproxy,
            helper,
            keychain: Arc::new(InMemoryCredentialStore::default()),
            intervals: BackendIntervals::PRODUCTION,
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        cmd_rx,
        ev_tx,
        Arc::new(Mutex::new(None)),
    ));

    let mut app = meowoo_model::AppState::default();
    let start_dl = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < start_dl {
        for ev in drain_events(&ev_rx) {
            app.apply_event(ev);
        }
        if app.core_status.is_running() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(app.core_status.is_running(), "core must reach Running");
    assert!(
        !app.is_taking_over_traffic(),
        "initial takeover must be Off"
    );

    // 1. Window closed + NOT taking over -> must hibernate with ZERO /traffic events.
    tokio::time::sleep(Duration::from_millis(1400)).await;
    let idle_events = drain_events(&ev_rx);
    let idle_traffic_count = idle_events
        .iter()
        .filter(|ev| matches!(ev, BackendEvent::Traffic(_)))
        .count();
    for ev in idle_events {
        app.apply_event(ev);
    }
    assert_eq!(
        idle_traffic_count, 0,
        "closed window with no takeover must stay hibernated (zero /traffic events)"
    );

    // 2. Enable SystemProxy while window remains closed -> /traffic must start streaming
    //    and real throughput must update live rates for the status bar.
    cmd_tx
        .send(UiCommand::ToggleSystemProxy)
        .expect("enable system proxy");
    let sp_dl = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < sp_dl {
        for ev in drain_events(&ev_rx) {
            app.apply_event(ev);
        }
        if app.is_taking_over_traffic() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(app.is_taking_over_traffic(), "system proxy must be Ours");

    let mixed_port = app.active_mixed_port().get();
    let traffic_driver = tokio::spawn(async move {
        drive_http_connect_traffic(
            mixed_port,
            "127.0.0.1",
            sink_port,
            16 * 1024,
            32 * 1024,
            Duration::from_millis(200),
        )
        .await;
    });

    let mut saw_nonzero_rate = false;
    let rate_dl = tokio::time::Instant::now() + Duration::from_secs(6);
    while tokio::time::Instant::now() < rate_dl {
        for ev in drain_events(&ev_rx) {
            if let BackendEvent::Traffic(sample) = &ev
                && (sample.up > 0 || sample.down > 0)
            {
                saw_nonzero_rate = true;
            }
            app.apply_event(ev);
        }
        if saw_nonzero_rate {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    let _ = traffic_driver.await;
    assert!(
        saw_nonzero_rate,
        "closed window with active system proxy must receive live non-zero /traffic samples for tray"
    );

    // 3. Turn off SystemProxy while window remains closed -> /traffic disconnects and hibernates.
    cmd_tx
        .send(UiCommand::ToggleSystemProxy)
        .expect("disable system proxy");
    let off_dl = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < off_dl {
        for ev in drain_events(&ev_rx) {
            app.apply_event(ev);
        }
        if !app.is_taking_over_traffic() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!app.is_taking_over_traffic(), "system proxy must be Off");
    // Drain any in-flight event right around teardown, then assert silence over >1.3s.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let _ = drain_events(&ev_rx);
    tokio::time::sleep(Duration::from_millis(1400)).await;
    let post_off_traffic = drain_events(&ev_rx)
        .into_iter()
        .filter(|ev| matches!(ev, BackendEvent::Traffic(_)))
        .count();
    assert_eq!(
        post_off_traffic, 0,
        "disabling takeover while hidden must stop /traffic stream and hibernate"
    );

    cmd_tx.send(UiCommand::Quit).expect("quit");
    tokio::time::timeout(Duration::from_secs(6), actor)
        .await
        .expect("shutdown timeout")
        .expect("actor panic");
    net_cancel.cancel();
    let _ = sink_task.await;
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

    // === Session 1: import valid sub -> break URL -> SyncSubscriptionUsage fails & degrades -> route traffic ===
    let (sub_id, expected_after_traffic) = {
        let settings = AppSettings {
            mixed_port,
            ..AppSettings::default()
        };
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(64);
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
            .send(UiCommand::AddRemoteSubscription {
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

        // Flip mock server to 404 Not Found and trigger one-click remote calibration.
        sub_mode.store(1, Ordering::SeqCst);
        let hits_before = sub_hits.load(Ordering::SeqCst);
        app.toast = None;
        cmd_tx
            .send(UiCommand::SyncSubscriptionUsage(sub_id.clone()))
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

        cmd_tx.send(UiCommand::Quit).expect("quit session 1");
        tokio::time::timeout(Duration::from_secs(6), actor)
            .await
            .expect("session 1 shutdown timeout")
            .expect("session 1 panic");
        (sub_id, after_traffic.used_bytes)
    };

    // === Session 2: restart from persisted settings.json + traffic_ledger.json ===
    let persisted_settings: AppSettings = serde_json::from_str(
        &std::fs::read_to_string(&dirs.settings_json).expect("read persisted settings.json"),
    )
    .expect("parse persisted settings.json");
    let keychain2 = InMemoryCredentialStore::default();
    keychain2
        .store(&format!("subscription:{sub_id}"), &sub_url)
        .expect("seed keychain for session 2");
    let (cmd_tx2, cmd_rx2) = mpsc::sync_channel::<UiCommand>(64);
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

    // Recover mock server to 200 OK (50 GiB / 200 GiB) and verify SyncSubscriptionUsage re-anchors cleanly.
    sub_mode.store(2, Ordering::SeqCst);
    cmd_tx2
        .send(UiCommand::SyncSubscriptionUsage(sub_id.clone()))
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

    cmd_tx2.send(UiCommand::Quit).expect("quit session 2");
    tokio::time::timeout(Duration::from_secs(6), actor2)
        .await
        .expect("session 2 shutdown timeout")
        .expect("session 2 panic");
    net_cancel.cancel();
    let _ = sub_server.await;
    let _ = upstream_task.await;
    let _ = sink_task.await;
}

/// Strategy bake-off for "a stale core of ours still holds the saved port on cold start".
/// Compares three candidates against a REAL `meow` holding the port, and records measured
/// outcomes so the shipped choice is evidence-based rather than guessed.
#[cfg(unix)]
#[tokio::test]
async fn startup_port_strategy_bakeoff_foreign_vs_own_stale_core() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let stale_dirs = AppDirs::from_root(tmp.path().join("stale"));
    stale_dirs.ensure_layout().expect("stale layout");
    let Ok(meow) = CoreStore::new(stale_dirs.clone(), None).resolve_binary() else {
        eprintln!("skipping port strategy bakeoff: no meow binary installed");
        return;
    };

    let saved_port = pick_free_port();
    let yaml = meowoo_core_manager::build_runtime_config(
        &AppSettings {
            mixed_port: saved_port,
            ..AppSettings::default()
        },
        OutboundMode::Rule,
        false,
        None,
    )
    .expect("stale config");
    atomic_write_private(&stale_dirs.config_yaml, yaml.as_bytes()).expect("write config");
    ensure_secret_file(&stale_dirs).expect("stale secret");
    let mut stale = ManagedCore::spawn(&meow, &stale_dirs).expect("spawn stale core");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while is_loopback_port_free(saved_port.get()) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        !is_loopback_port_free(saved_port.get()),
        "stale core must hold the saved port for the bakeoff"
    );

    let mut report = String::new();

    // Strategy A: current 3s grace, then temporary port. The stale core never exits on its
    // own, so a longer wait cannot help; measure that it falls back and keeps expectations.
    let (emit_a, ev_a) = test_emitter();
    let t0 = tokio::time::Instant::now();
    let picked_a = pick_startup_port_with_grace(
        saved_port,
        Duration::from_secs(3),
        Duration::from_millis(150),
        &emit_a,
    )
    .await;
    let elapsed_a = t0.elapsed();
    let toasts_a = drain_events(&ev_a)
        .iter()
        .filter(|e| matches!(e, BackendEvent::Toast(_)))
        .count();
    report.push_str(&format!(
        "A grace_3s_then_temp: picked={} saved={} elapsed_ms={} toasts={}\n",
        picked_a.get(),
        saved_port.get(),
        elapsed_a.as_millis(),
        toasts_a
    ));

    // Strategy B: extended grace (8s). Same stale holder, so it must still fall back but
    // pays a longer startup delay. This is the cost side of "just wait longer".
    let (emit_b, _ev_b) = test_emitter();
    let t0 = tokio::time::Instant::now();
    let picked_b = pick_startup_port_with_grace(
        saved_port,
        Duration::from_secs(8),
        Duration::from_millis(150),
        &emit_b,
    )
    .await;
    let elapsed_b = t0.elapsed();
    report.push_str(&format!(
        "B grace_8s_then_temp: picked={} saved={} elapsed_ms={}\n",
        picked_b.get(),
        saved_port.get(),
        elapsed_b.as_millis()
    ));

    // Strategy C: identify and reap OUR OWN stale core (recorded pid + our home_dir in its
    // command line), then take the saved port back. This is what `reap_stale_pid` does.
    let t0 = tokio::time::Instant::now();
    reap_stale_pid(&stale_dirs).await;
    let mut reclaimed = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    while tokio::time::Instant::now() < deadline {
        if is_loopback_port_free(saved_port.get()) {
            reclaimed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let elapsed_c = t0.elapsed();
    report.push_str(&format!(
        "C reap_own_stale_then_saved: reclaimed={reclaimed} elapsed_ms={}\n",
        elapsed_c.as_millis()
    ));

    // A genuinely foreign holder (not our pid file, not our home_dir) must NOT be reaped.
    let foreign = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind foreign");
    let foreign_port = Port::try_new(foreign.local_addr().unwrap().port()).unwrap();
    let foreign_dirs = AppDirs::from_root(tmp.path().join("foreign"));
    foreign_dirs.ensure_layout().expect("foreign layout");
    // Point our pid file at the foreign holder's pid is impossible here; instead assert the
    // documented guard: with no pid file at all, reaping is a no-op and the port stays held.
    reap_stale_pid(&foreign_dirs).await;
    assert!(
        !is_loopback_port_free(foreign_port.get()),
        "a foreign holder must never be killed by our stale-pid reaper"
    );
    report.push_str("foreign_holder_preserved=true\n");
    drop(foreign);

    eprintln!("PORT STRATEGY BAKEOFF\n{report}");
    std::fs::write(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/port-strategy-bakeoff.txt"),
        &report,
    )
    .expect("write bakeoff report");

    // Measured recommendation: reaping our own stale core recovers the saved port, while
    // merely waiting longer only delays the same temporary-port fallback.
    assert!(
        reclaimed,
        "reaping our own stale core must reclaim the saved port"
    );
    assert_ne!(
        picked_a, saved_port,
        "3s grace must fall back while port is held"
    );
    assert_ne!(
        picked_b, saved_port,
        "8s grace must also fall back while port is held"
    );
    assert!(
        elapsed_b > elapsed_a,
        "extended grace must cost more startup time for the same outcome"
    );

    stale.stop_gracefully().await;
}

/// Operator decision (2026-12-10): when a genuinely foreign process holds the saved port,
/// keep the current behaviour — notify, use a temporary port for THIS session, follow the
/// system proxy onto that temporary port so connectivity survives, and never rewrite the
/// saved port in settings.json so the next launch retries the user's chosen port.
#[tokio::test]
async fn foreign_port_holder_keeps_saved_port_on_disk_and_follows_sysproxy_to_temp_port() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().to_path_buf());
    dirs.ensure_layout().expect("layout");

    // A foreign holder: an ordinary listener that is NOT our core and NOT in our pid file.
    let foreign = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind foreign holder");
    let saved_port = Port::try_new(foreign.local_addr().unwrap().port()).unwrap();
    let settings = AppSettings {
        mixed_port: saved_port,
        last_session_sysproxy_enabled: Some(true),
        ..AppSettings::default()
    };
    save_settings(&dirs, &settings).unwrap();

    let (emit, ev_rx) = test_emitter();
    let active_port = pick_startup_port_with_grace(
        saved_port,
        Duration::from_millis(150),
        Duration::from_millis(30),
        &emit,
    )
    .await;
    assert_ne!(
        active_port, saved_port,
        "a foreign holder must push this session onto a temporary port"
    );

    // The saved port on disk is untouched, so the next launch retries the user's choice.
    let reloaded: AppSettings = serde_json::from_str(
        &std::fs::read_to_string(&dirs.settings_json).expect("read settings.json"),
    )
    .expect("parse settings.json");
    assert_eq!(
        reloaded.mixed_port, saved_port,
        "temporary fallback must never rewrite the saved port"
    );

    // The system proxy follows the ACTIVE (temporary) port, not the saved one, so traffic
    // keeps flowing instead of pointing at a port nobody listens on.
    let svc = Arc::new(SystemProxyService::new(MockSystemProxy::new(
        OsProxySnapshot::default(),
        vec![],
    )));
    let mut coord = SysproxyCoordinator::new(Arc::clone(&svc), SystemProxyState::Off);
    coord.enqueue(SysproxyIntent::Enable {
        port: active_port.get(),
        force: false,
        origin: SysproxyIntentOrigin::User,
        bypass: meowoo_model::default_system_proxy_bypass(),
    });
    drive_coord_until_idle(&mut coord, &emit).await;
    assert_eq!(
        inspect_sysproxy(&svc, active_port.get()).await.unwrap(),
        SystemProxyState::Ours {
            port: active_port.get()
        },
        "system proxy must point at the temporary port actually in use"
    );

    let events = drain_events(&ev_rx);
    assert!(
        events.iter().any(|ev| matches!(
            ev,
            BackendEvent::Toast(t)
                if t.level == ToastLevel::Info
                    && t.title.contains(&saved_port.get().to_string())
        )),
        "the user must be told the saved port was occupied"
    );
    drop(foreign);
}

#[tokio::test]
async fn startup_port_grace_waits_for_releasing_port_and_falls_back_after_deadline() {
    // 1. Preferred port is temporarily held (e.g. exiting core after app update) and released
    // within the grace window -> must return preferred without falling back or toasting.
    let (emit, ev_rx) = test_emitter();
    let holder = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind temp port");
    let releasing_port = Port::try_new(holder.local_addr().unwrap().port()).unwrap();
    let releaser = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(250)).await;
        drop(holder);
    });

    let picked = pick_startup_port_with_grace(
        releasing_port,
        Duration::from_secs(2),
        Duration::from_millis(50),
        &emit,
    )
    .await;
    releaser.await.expect("releaser task");
    assert_eq!(
        picked, releasing_port,
        "must wait for releasing preferred port instead of falling back"
    );
    let events = drain_events(&ev_rx);
    assert!(
        !events.iter().any(|ev| matches!(ev, BackendEvent::Toast(_))),
        "must not emit fallback toast when preferred port becomes free during grace window"
    );

    // 2. Preferred port remains occupied past the grace window -> must fall back to a free
    // candidate port and emit the info toast.
    let (emit2, ev_rx2) = test_emitter();
    let permanent_holder =
        std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind occupied port");
    let occupied_port = Port::try_new(permanent_holder.local_addr().unwrap().port()).unwrap();

    let fallback = pick_startup_port_with_grace(
        occupied_port,
        Duration::from_millis(120),
        Duration::from_millis(30),
        &emit2,
    )
    .await;
    drop(permanent_holder);

    assert_ne!(
        fallback, occupied_port,
        "must fall back when preferred port stays occupied past grace window"
    );
    assert!(
        [17890, 17893, 17894, 17895, 17896].contains(&fallback.get()),
        "fallback port {fallback} must come from candidate list"
    );
    let events2 = drain_events(&ev_rx2);
    assert!(
        events2.iter().any(|ev| matches!(
            ev,
            BackendEvent::Toast(t)
                if t.level == ToastLevel::Info
                    && t.title.contains(&occupied_port.get().to_string())
        )),
        "must emit info toast explaining fallback port"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn helper_tun_port_change_orchestrates_three_steps_retries_and_degrades_cleanly() {
    use meowoo_helper_proto::{
        HelperRequest, HelperResponse, HelperStatus, PROTOCOL_VERSION, decode_request,
        encode_response,
    };
    use meowoo_platform::InMemoryCredentialStore;
    use meowoo_platform::helper::{HelperInstallError, HelperInstallRequest};
    use std::sync::atomic::AtomicU32;
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

    struct NoopInstaller;
    impl HelperServiceInstaller for NoopInstaller {
        fn install(&self, _req: &HelperInstallRequest) -> Result<(), HelperInstallError> {
            Ok(())
        }
        fn uninstall(&self, _helper_bin: Option<&Path>) -> Result<(), HelperInstallError> {
            Ok(())
        }
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().join("app"));
    dirs.ensure_layout().expect("layout");
    let helper_sock = tmp.path().join("mock-helper.sock");

    let recorded_calls: Arc<Mutex<Vec<(u16, bool)>>> = Arc::new(Mutex::new(Vec::new()));
    let fail_tun_enable_remaining = Arc::new(AtomicU32::new(0));
    let port_failures = Arc::new(AtomicU32::new(0));
    let port_errors = Arc::clone(&port_failures);
    let api_path = tmp.path().join("api.sock").to_string_lossy().into_owned();
    let server_cancel = CancellationToken::new();

    let listener = tokio::net::UnixListener::bind(&helper_sock).expect("bind mock helper sock");
    let srv_calls = Arc::clone(&recorded_calls);
    let srv_fails = Arc::clone(&fail_tun_enable_remaining);
    let srv_cancel = server_cancel.clone();
    let server_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = srv_cancel.cancelled() => break,
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { continue };
                    let calls = Arc::clone(&srv_calls);
                    let fails = Arc::clone(&srv_fails);
                    let rebind_errors = Arc::clone(&port_errors);
                    let control_path = api_path.clone();
                    tokio::spawn(async move {
                        let (r, mut w) = stream.into_split();
                        let mut reader = BufReader::new(r);
                        let mut line = String::new();
                        if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                            return;
                        }
                        let resp = match decode_request(line.as_bytes()) {
                            Ok(HelperRequest::ApplyCore {
                                config_yaml,
                                tun_enabled,
                            }) => {
                                let parsed: serde_json::Value =
                                    serde_saphyr::from_str(&config_yaml)
                                        .expect("valid yaml in ApplyCore");
                                let port = parsed
                                    .get("mixed-port")
                                    .and_then(serde_json::Value::as_u64)
                                    .and_then(|p| u16::try_from(p).ok())
                                    .expect("mixed-port in yaml");
                                calls.lock().unwrap().push((port, tun_enabled));

                                if rebind_errors.try_update(Ordering::AcqRel, Ordering::Acquire, |left| left.checked_sub(1)).is_ok() {
                                    HelperResponse::Error {code:"spawn_failed".into(), message:"simulated port failure".into()}
                                } else if tun_enabled
                                    && fails
                                        .try_update(
                                            Ordering::AcqRel,
                                            Ordering::Acquire,
                                            |cur| cur.checked_sub(1),
                                        )
                                        .is_ok()
                                {
                                    HelperResponse::Error {
                                        code: "tun_apply_failed".into(),
                                        message: "simulated utun teardown race".into(),
                                    }
                                } else {
                                    HelperResponse::Ok {
                                        status: HelperStatus {
                                            protocol_version: PROTOCOL_VERSION,
                                            core_running: true,
                                            core_version: Some("0.30.0".into()),
                                            core_pid: Some(4242),
                                            tun_enabled,
                                            restart_count: 0,
                                            gave_up: false,
                                            control_socket_path: Some(control_path),
                                        },
                                    }
                                }
                            }
                            _ => HelperResponse::Error {
                                code: "unexpected".into(),
                                message: "unexpected helper request".into(),
                            },
                        };
                        let bytes = encode_response(&resp).expect("encode helper response");
                        let _ = w.write_all(&bytes).await;
                        let _ = w.shutdown().await;
                    });
                }
            }
        }
    });

    let port_a = pick_free_port();
    let port_b = pick_free_port();
    let port_c = pick_free_port();
    let port_d = pick_free_port();

    let (emit, ev_rx) = test_emitter();
    let store = CoreStore::new(dirs.clone(), None);
    let init_snap = OsProxySnapshot {
        http: ProxyEndpoint {
            enabled: true,
            host: "127.0.0.1".into(),
            port: port_a.get(),
        },
        https: ProxyEndpoint {
            enabled: true,
            host: "127.0.0.1".into(),
            port: port_a.get(),
        },
        socks: ProxyEndpoint {
            enabled: true,
            host: "127.0.0.1".into(),
            port: port_a.get(),
        },
        ..OsProxySnapshot::default()
    };
    let sysproxy = Arc::new(SystemProxyService::new(MockSystemProxy::new(
        init_snap,
        vec![],
    )));
    let sysproxy_coord = SysproxyCoordinator::new(
        Arc::clone(&sysproxy),
        SystemProxyState::Ours { port: port_a.get() },
    );
    let settings = AppSettings {
        mixed_port: port_a,
        ..AppSettings::default()
    };
    let mut machine = CoreMachine::new();
    let _ = step_supervision_running(&mut machine, "0.30.0".into(), Some(4242), true);
    let mut helper = HelperBridge::new(
        HelperEndpointPolicy::IsolatedOverride(helper_sock.clone()),
        Arc::new(NoopInstaller),
        true,
    );
    helper.service_state = HelperServiceState::Installed;
    helper.tun_desired = true;
    helper.tun_status = TunStatus::Running;
    helper.core_pid = Some(4242);
    let (internal_tx, _internal_rx) = async_mpsc::channel(8);
    let mut rt = BackendRuntime {
        dirs: dirs.clone(),
        store,
        sysproxy_coord,
        system_hosts_path: dirs.root.join("system-hosts.isolated"),
        system_hosts: SystemHostsSnapshot::default(),
        system_hosts_fingerprint: None,
        keychain: Arc::new(InMemoryCredentialStore::default()),
        settings,
        active_port: port_a,
        mode: OutboundMode::Rule,
        machine,
        managed_core: None,
        pending_under_helper: false,
        pending_core_version: None,
        helper,
        client: None,
        streams: StreamSupervisor::new(),
        accounting: TrafficAccountingRuntime::load(
            dirs.root.join("traffic-ledger.json"),
            unix_now(),
        ),
        delay_test: None,
        backoff_deadline: None,
        internal_tx,
        app_updater: AppUpdateRuntime::new(&dirs, false, false, &emit),
        core_updates: CoreUpdateJobs::default(),
        subscriptions: SubscriptionJobs::default(),
        rule_provider_refresh: None,
        shutdown: CancellationToken::new(),
        emit: Arc::clone(&emit),
    };

    // Scenario 1: Happy path 3-step sequence: (old, false) -> (new, false) -> (new, true).
    rt.handle_command(UiCommand::SetMixedPort(port_b)).await;
    drive_coord_until_idle(&mut rt.sysproxy_coord, &emit).await;

    assert_eq!(
        *recorded_calls.lock().unwrap(),
        vec![
            (port_a.get(), false),
            (port_b.get(), false),
            (port_b.get(), true),
        ]
    );
    assert_eq!(rt.active_port, port_b);
    assert_eq!(rt.settings.mixed_port, port_b);
    assert!(rt.helper.tun_desired);
    assert_eq!(rt.helper.tun_status, TunStatus::Running);
    let evs1 = drain_events(&ev_rx);
    assert!(evs1.iter().any(|ev| matches!(
        ev,
        BackendEvent::SystemProxy(SystemProxyState::Ours { port }) if *port == port_b.get()
    )));
    assert!(evs1.iter().any(|ev| matches!(
        ev,
        BackendEvent::Toast(t)
            if t.level == ToastLevel::Success
                && t.title.contains(&port_b.get().to_string())
    )));

    // Scenario 2: Step 3 fails once with tun_apply_failed, succeeds on retry.
    recorded_calls.lock().unwrap().clear();
    fail_tun_enable_remaining.store(1, Ordering::Release);
    rt.handle_command(UiCommand::SetMixedPort(port_c)).await;
    drive_coord_until_idle(&mut rt.sysproxy_coord, &emit).await;

    assert_eq!(
        *recorded_calls.lock().unwrap(),
        vec![
            (port_b.get(), false),
            (port_c.get(), false),
            (port_c.get(), true),
            (port_c.get(), true),
        ]
    );
    assert_eq!(rt.active_port, port_c);
    assert_eq!(rt.settings.mixed_port, port_c);
    assert!(rt.helper.tun_desired);
    assert_eq!(rt.helper.tun_status, TunStatus::Running);
    let evs2 = drain_events(&ev_rx);
    assert!(evs2.iter().any(|ev| matches!(
        ev,
        BackendEvent::SystemProxy(SystemProxyState::Ours { port }) if *port == port_c.get()
    )));

    // Scenario 3: Step 3 fails permanently -> keep new port, degrade TUN to Off, sysproxy
    // follows new port, and emit degradation toast without conflicting success toast.
    recorded_calls.lock().unwrap().clear();
    fail_tun_enable_remaining.store(10, Ordering::Release);
    rt.handle_command(UiCommand::SetMixedPort(port_d)).await;
    drive_coord_until_idle(&mut rt.sysproxy_coord, &emit).await;

    assert_eq!(
        *recorded_calls.lock().unwrap(),
        vec![
            (port_c.get(), false),
            (port_d.get(), false),
            (port_d.get(), true),
            (port_d.get(), true),
        ]
    );
    assert_eq!(
        rt.active_port, port_d,
        "new port must be kept when TUN restore fails"
    );
    assert_eq!(rt.settings.mixed_port, port_d);
    assert!(!rt.helper.tun_desired);
    assert_eq!(rt.helper.tun_status, TunStatus::Off);
    let evs3 = drain_events(&ev_rx);
    assert!(
        evs3.iter()
            .any(|ev| matches!(ev, BackendEvent::Tun(TunStatus::Off)))
    );
    assert!(evs3.iter().any(|ev| matches!(
        ev,
        BackendEvent::SystemProxy(SystemProxyState::Ours { port }) if *port == port_d.get()
    )));
    assert!(evs3.iter().any(|ev| matches!(
        ev,
        BackendEvent::Toast(t)
            if t.level == ToastLevel::Error
                && t.title.contains("代理端口已切换，但恢复 TUN 模式失败")
    )));
    assert!(
        !evs3.iter().any(|ev| matches!(
            ev,
            BackendEvent::Toast(t) if t.level == ToastLevel::Success
        )),
        "must not emit conflicting success toast when TUN degraded"
    );

    for failures in [1, 2] {
        port_failures.store(failures, Ordering::Release);
        recorded_calls.lock().unwrap().clear();
        let target = pick_free_port();
        rt.handle_command(UiCommand::SetMixedPort(target)).await;
        assert_eq!(
            *recorded_calls.lock().unwrap(),
            vec![(target.get(), false), (port_d.get(), false)]
        );
        assert_eq!(rt.active_port, port_d);
        if failures == 1 {
            assert!(rt.machine.status.is_running() && rt.client.is_some());
            assert_eq!(rt.machine.status.running_pid(), rt.helper.core_pid);
            assert!(rt.sysproxy_coord.known_state().is_ours());
        } else {
            assert!(matches!(rt.machine.status, CoreStatus::Backoff { .. }));
            assert!(rt.client.is_none() && rt.backoff_deadline.is_some());
            assert_eq!(rt.sysproxy_coord.known_state(), &SystemProxyState::Off);
        }
    }

    server_cancel.cancel();
    let _ = server_task.await;
}

#[cfg(unix)]
#[tokio::test]
async fn helper_upgrade_sync_passes_staged_core_and_geodata_and_preserves_tun() {
    use meowoo_platform::helper::{HelperInstallError, HelperInstallRequest};

    struct RecordingInstaller {
        captured: Arc<Mutex<Vec<HelperInstallRequest>>>,
        result: fn() -> Result<(), HelperInstallError>,
    }
    impl HelperServiceInstaller for RecordingInstaller {
        fn install(&self, req: &HelperInstallRequest) -> Result<(), HelperInstallError> {
            self.captured.lock().unwrap().push(req.clone());
            (self.result)()
        }
        fn uninstall(&self, _log: Option<&Path>) -> Result<(), HelperInstallError> {
            Ok(())
        }
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().join("app"));
    dirs.ensure_layout().expect("layout");
    let mmdb = dirs.home_dir.join("Country.mmdb");
    std::fs::write(&mmdb, b"mmdb-seed").expect("write Country.mmdb");
    let staged_bin = dirs.cores_dir.join("0.99.0").join("meow");
    std::fs::create_dir_all(staged_bin.parent().unwrap()).expect("create cores dir");
    std::fs::write(&staged_bin, b"staged-core").expect("write staged core");
    let helper_bin = tmp.path().join("meowoo-helper");
    std::fs::write(&helper_bin, b"helper-bin").expect("write helper bin");

    let server = RestartMockHelper::start_with_version(tmp.path(), "0.99.0").await;
    let helper_sock = server.socket.clone();

    let (emit, ev_rx) = test_emitter();
    let store = CoreStore::new(dirs.clone(), None);
    let settings = AppSettings {
        mixed_port: pick_free_port(),
        ..AppSettings::default()
    };

    // 1. User cancels admin authorization -> aborts cleanly without touching current.json or applying core.
    let captured_cancel = Arc::new(Mutex::new(Vec::new()));
    let cancel_installer = Arc::new(RecordingInstaller {
        captured: Arc::clone(&captured_cancel),
        result: || Err(HelperInstallError::UserCanceled),
    });
    let mut helper_cancel = HelperBridge::new(
        HelperEndpointPolicy::IsolatedOverride(helper_sock.clone()),
        cancel_installer,
        true,
    );
    helper_cancel.service_state = HelperServiceState::Installed;
    helper_cancel.tun_desired = true;
    helper_cancel.tun_status = TunStatus::Running;
    let mut machine = CoreMachine::new();
    let _ = step_supervision_running(&mut machine, "0.30.0".into(), Some(42), true);
    let _ = machine.step(CoreEvent::UpgradeRequested {
        target_version: "0.99.0".into(),
    });
    let (internal_tx, mut internal_rx) = async_mpsc::channel(8);
    let mut rt = BackendRuntime {
        dirs: dirs.clone(),
        store: store.clone(),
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
        settings: settings.clone(),
        active_port: settings.mixed_port,
        mode: OutboundMode::Rule,
        machine,
        managed_core: None,
        pending_under_helper: false,
        pending_core_version: None,
        helper: helper_cancel,
        client: None,
        streams: StreamSupervisor::new(),
        accounting: TrafficAccountingRuntime::load(dirs.traffic_ledger_json.clone(), unix_now()),
        delay_test: None,
        backoff_deadline: None,
        internal_tx,
        app_updater: AppUpdateRuntime::new(&dirs, false, false, &emit),
        core_updates: CoreUpdateJobs::default(),
        subscriptions: SubscriptionJobs::default(),
        rule_provider_refresh: None,
        shutdown: CancellationToken::new(),
        emit: Arc::clone(&emit),
    };

    let runtime_yaml =
        meowoo_core_manager::build_runtime_config(&settings, OutboundMode::Rule, true, None)
            .unwrap();
    let sync_request = || HelperCoreSyncRequest {
        channel: UpdateChannel::Stable,
        version: "0.99.0".into(),
        actual_version: CoreVersion::new(0, 99, 0),
        expected_sha: "deadbeef".into(),
        staged_bin: staged_bin.clone(),
        runtime_yaml: runtime_yaml.clone(),
        profile: None,
        source_helper_binary: helper_bin.clone(),
        socket_path: helper_sock.clone(),
        allow_uid: 501,
    };
    rt.sync_verified_core_to_helper(&settings, sync_request())
        .await;
    let ev = internal_rx.recv().await.expect("cancel event");
    assert_eq!(ev, CoreEvent::UpgradeCanceled);
    rt.handle_core_event(ev).await;
    assert_eq!(rt.machine.status.running_pid(), Some(42));
    let events = drain_events(&ev_rx);
    assert!(events.contains(&BackendEvent::CoreUpgradeStage(UpgradeStage::Authorizing)));
    assert!(!events.iter().any(|e| matches!(
        e,
        BackendEvent::Toast(_)
            | BackendEvent::CoreUpgradeStage(
                UpgradeStage::Restarting | UpgradeStage::HealthChecking
            )
    )));
    assert!(server.applied_calls.lock().unwrap().is_empty());
    assert!(store.read_pointer().unwrap().is_none());
    let _ = rt.machine.step(CoreEvent::UpgradeRequested {
        target_version: "0.99.0".into(),
    });

    rt.helper.installer = Arc::new(RecordingInstaller {
        captured: captured_cancel,
        result: || {
            Err(HelperInstallError::Io(std::io::Error::other(
                "bootstrap failed",
            )))
        },
    });
    rt.sync_verified_core_to_helper(&settings, sync_request())
        .await;
    let failed = internal_rx.recv().await.unwrap();
    assert!(matches!(failed, CoreEvent::UpgradeFailed { .. }));
    rt.handle_core_event(failed).await;
    let restored = internal_rx.recv().await.unwrap();
    assert!(
        matches!(
            restored,
            CoreEvent::RollbackSucceeded {
                pid: Some(4242),
                under_helper: true,
                ..
            }
        ),
        "installer already restored the files, avoid a second rollback: {restored:?}"
    );
    assert_eq!(server.rollback_calls.load(Ordering::Acquire), 0);
    rt.handle_core_event(restored).await;
    assert!(server.state.lock().await.tun_enabled);
    assert!(store.read_pointer().unwrap().is_none());
    server.applied_calls.lock().unwrap().clear();
    drain_events(&ev_rx);
    let live_pid = Some(std::process::id());
    rt.helper.core_pid = live_pid;
    {
        let mut state = server.state.lock().await;
        state.core_pid = live_pid;
        state.timeout_next_probe = true;
        state.download_total = 550;
    }
    rt.accounting
        .sample_from_client(
            rt.client.as_ref().unwrap(),
            OutboundMode::Global,
            &settings,
            unix_now(),
            ACCOUNTING_RPC_TIMEOUT,
        )
        .await;
    let before = rt
        .accounting
        .next_summary_to_emit(true, true, unix_now(), &settings)
        .unwrap();
    assert_eq!(before.today.total_down(), 550);
    let _ = rt.machine.step(CoreEvent::UpgradeRequested {
        target_version: "0.99.0".into(),
    });
    let started = tokio::time::Instant::now();
    rt.sync_verified_core_to_helper(&settings, sync_request())
        .await;
    assert!(started.elapsed() >= Duration::from_secs(2));
    {
        let mut state = server.state.lock().await;
        assert!(!state.timeout_next_probe);
        state.download_total = 900;
    }
    rt.accounting
        .sample_from_client(
            rt.client.as_ref().unwrap(),
            OutboundMode::Global,
            &settings,
            unix_now(),
            ACCOUNTING_RPC_TIMEOUT,
        )
        .await;
    let after = rt
        .accounting
        .next_summary_to_emit(true, true, unix_now(), &settings)
        .unwrap();
    assert_eq!(after.today.total_down(), 900);
    let aborted = internal_rx.recv().await.unwrap();
    assert!(matches!(aborted, CoreEvent::UpgradeAborted { .. }));
    rt.handle_core_event(aborted).await;
    assert!(server.applied_calls.lock().unwrap().is_empty());
    let aborted_events = drain_events(&ev_rx);
    assert!(aborted_events.contains(&BackendEvent::CoreUpgradeStage(UpgradeStage::Authorizing)));
    assert!(!aborted_events.contains(&BackendEvent::CoreUpgradeStage(UpgradeStage::Restarting)));

    server.state.lock().await.core_pid = Some(4242);
    let _ = rt.machine.step(CoreEvent::UpgradeRequested {
        target_version: "0.99.0".into(),
    });

    // 2. Authorized sync -> passes staged_bin + Country.mmdb, preserves TUN, commits pointer, emits UpgradeSucceeded.
    let captured_ok = Arc::new(Mutex::new(Vec::new()));
    let ok_installer = Arc::new(RecordingInstaller {
        captured: Arc::clone(&captured_ok),
        result: || Ok(()),
    });
    let mut helper_ok = HelperBridge::new(
        HelperEndpointPolicy::IsolatedOverride(helper_sock.clone()),
        ok_installer,
        true,
    );
    helper_ok.service_state = HelperServiceState::Installed;
    helper_ok.tun_desired = true;
    helper_ok.tun_status = TunStatus::Running;
    rt.helper = helper_ok;

    rt.sync_verified_core_to_helper(&settings, sync_request())
        .await;
    assert!(
        !rt.machine.has_live_core(),
        "post-swap helper sync must transition CoreMachine out of live pre-swap stages before terminal event drains"
    );

    // Authorized sync reports the switch and health-check stages straight to the UI (they must
    // not be queued on the actor loop, which is still awaiting this flow), then commits the
    // terminal event on the internal channel.
    let ui_events = drain_events(&ev_rx);
    let stages: Vec<UpgradeStage> = ui_events
        .iter()
        .filter_map(|e| match e {
            BackendEvent::CoreUpgradeStage(stage) => Some(*stage),
            _ => None,
        })
        .collect();
    assert_eq!(
        stages,
        vec![
            UpgradeStage::Authorizing,
            UpgradeStage::Restarting,
            UpgradeStage::HealthChecking
        ],
        "UI must see the stages live and in order: {ui_events:?}"
    );
    let ev = internal_rx.recv().await.expect("success event");
    assert!(matches!(
        ev,
        CoreEvent::UpgradeSucceeded {
            ref version,
            pid: Some(4242),
            under_helper: true,
            ..
        } if version == "0.99.0"
    ));
    {
        let reqs = captured_ok.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        assert_eq!(
            reqs[0].source_core_binary.as_deref(),
            Some(staged_bin.as_path())
        );
        assert_eq!(reqs[0].source_geodata_files, vec![mmdb]);
    }
    assert_eq!(
        *server.applied_calls.lock().unwrap(),
        vec![(settings.mixed_port.get(), "rule".into(), true)]
    );
    assert_eq!(
        store.read_pointer().unwrap().map(|p| p.version),
        Some("0.99.0".to_string())
    );

    rt.rollback_pending_helper_core().await.unwrap();
    assert_eq!(server.rollback_calls.load(Ordering::Acquire), 0);
    rt.handle_core_event(ev).await;
    rt.helper.core_pid = live_pid;
    server.state.lock().await.core_pid = live_pid;
    let _ = rt.machine.step(CoreEvent::UpgradeRequested {
        target_version: "0.99.0-alpha+bad".into(),
    });
    rt.sync_verified_core_to_helper(
        &settings,
        HelperCoreSyncRequest {
            channel: UpdateChannel::Alpha,
            version: "0.99.0-alpha+bad".into(),
            actual_version: "0.99.0-alpha+bad".parse().unwrap(),
            expected_sha: "deadbeef".into(),
            staged_bin,
            runtime_yaml,
            profile: None,
            source_helper_binary: tmp.path().join("meowoo-helper"),
            socket_path: server.socket.clone(),
            allow_uid: 501,
        },
    )
    .await;
    assert_eq!(store.read_pointer().unwrap().unwrap().version, "0.99.0");
    let client = rt.client.as_ref().unwrap();
    let expected = CoreVersion::new(0, 99, 0);
    for (mode, tun) in [(OutboundMode::Rule, false), (OutboundMode::Global, true)] {
        assert!(
            verify_upgraded_core(client, &settings, mode, tun, &expected)
                .await
                .is_err()
        );
    }

    let endpoint = std::mem::replace(
        &mut rt.helper.policy,
        HelperEndpointPolicy::DisabledForIsolation {
            reason: "helper temporarily unavailable",
        },
    );
    assert!(rt.rollback_pending_helper_core().await.is_err());
    rt.helper.policy = endpoint;
    rt.shutdown.cancel();
    rt.teardown_core_and_proxy().await;
    assert_eq!(server.rollback_calls.load(Ordering::Acquire), 1);
    assert!(matches!(
        internal_rx.recv().await,
        Some(CoreEvent::UpgradeFailed { reason }) if reason.contains("版本不匹配")
    ));

    server.shutdown().await;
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
        tx: ev_tx,
        waker: Arc::new(Mutex::new(None)),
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
    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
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
        .send(UiCommand::AddRemoteSubscription {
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
        .send(UiCommand::LoadSubscriptionSource(sub_id.clone()))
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
        .send(UiCommand::EditSubscription {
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
        .send(UiCommand::EditSubscription {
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
        .send(UiCommand::EditSubscription {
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
        .send(UiCommand::EditSubscription {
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
    cmd_tx.send(UiCommand::Quit).expect("quit");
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
    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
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
        .send(UiCommand::EditSubscription {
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
    cmd_tx.send(UiCommand::Quit).expect("quit");
    let _ = actor.await;
    assert_eq!(
        std::fs::read_to_string(dirs.profile_path("sub-1")).unwrap(),
        yaml_v1
    );
    Some(events)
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RuleReloadCase {
    RefreshIgnoredDisable,
    SwitchWrongOrder,
    ReloadRejectedDisable,
    DroppedReply,
    HostsIgnoredDisable,
    HostsRejectedDisable,
    StartupIgnoredDisable,
    RollbackIgnoredDisable,
    NoOverlay,
}

async fn exercise_rule_reload(case: RuleReloadCase) {
    use RuleReloadCase::*;
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use serde_json::json;
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};

    let temp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(temp.path().into());
    dirs.ensure_layout().unwrap();
    if CoreStore::new(dirs.clone(), None).resolve_binary().is_err() {
        eprintln!("skipping rule reload: no meow validator installed");
        return;
    }
    let profile =
        "proxies: []\nrules: ['MATCH,REJECT', 'DOMAIN,old.test,DIRECT', 'MATCH,DIRECT']\n";
    let updated = profile.replace("old.test", "new.test");
    std::fs::write(dirs.profile_path("old"), profile).unwrap();
    std::fs::write(dirs.profile_path("next"), &updated).unwrap();
    let mut initial = AppSettings {
        active_subscription_id: Some("old".into()),
        subscriptions: ["old", "next"]
            .map(|id| SubscriptionMeta {
                id: id.into(),
                kind: SubscriptionKind::LocalFile,
                ..Default::default()
            })
            .into(),
        ..Default::default()
    };
    if case != NoOverlay {
        initial
            .active_rule_overlay_mut()
            .set_disabled(meowoo_model::RuleRef::new("MATCH,REJECT", 0), true);
    }
    let command = match case {
        RefreshIgnoredDisable | DroppedReply => {
            let source = dirs.root.join("source.yaml");
            std::fs::write(&source, &updated).unwrap();
            write_local_profile_source(&dirs, "old", &source).unwrap();
            UiCommand::RefreshSubscription("old".into())
        }
        SwitchWrongOrder => {
            initial
                .rule_overlays
                .entry("next".into())
                .or_default()
                .record_move(
                    meowoo_model::RuleRef::new("DOMAIN,new.test,DIRECT", 0),
                    RulePlacement::Top,
                    &extract_base_rules(Some(&updated)).unwrap(),
                );
            UiCommand::SwitchSubscription("next".into())
        }
        _ => UiCommand::ReloadConfig,
    };
    save_settings(&dirs, &initial).unwrap();
    let original_yaml = meowoo_core_manager::build_runtime_config(
        &initial,
        OutboundMode::Rule,
        false,
        Some(profile),
    )
    .unwrap();
    atomic_write_private(&dirs.config_yaml, original_yaml.as_bytes()).unwrap();

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let client = CoreClient::new(ControlEndpoint::Tcp(listener.local_addr().unwrap()), None);
    let reloads = Arc::new(Mutex::new(Vec::new()));
    let applied = Arc::clone(&reloads);
    let reads = Arc::new(AtomicUsize::new(0));
    let gets = Arc::clone(&reads);
    let server = tokio::spawn(async move {
        let mut rows = vec![
            json!({"type":"Match","proxy":"REJECT"}),
            json!({"type":"Domain","payload":"old.test","proxy":"DIRECT"}),
            json!({"type":"Match","proxy":"DIRECT"}),
        ];
        // The live domain is disabled too, independently of the saved overlay.
        if !matches!(case, NoOverlay | StartupIgnoredDisable) {
            rows[0]["extra"]["disabled"] = true.into();
            rows[1]["extra"]["disabled"] = true.into();
        }
        let mut loads = 0;
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let mut request = String::new();
            stream.read_line(&mut request).await.unwrap();
            let mut length = 0;
            loop {
                let mut header = String::new();
                if stream.read_line(&mut header).await.unwrap() == 0 || header.trim().is_empty() {
                    break;
                }
                if let Some((key, value)) = header.split_once(':')
                    && key.eq_ignore_ascii_case("content-length")
                {
                    length = value.trim().parse().unwrap();
                }
            }
            let mut bytes = vec![0; length];
            stream.read_exact(&mut bytes).await.unwrap();
            let mut status = 200;
            let mut body = json!({});
            if request.starts_with("GET /rules ") {
                gets.fetch_add(1, Ordering::SeqCst);
                body = json!({"rules": rows});
            } else if request.starts_with("PUT /configs") {
                let config: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                let yaml = String::from_utf8(
                    STANDARD
                        .decode(config["payload"].as_str().unwrap())
                        .unwrap(),
                )
                .unwrap();
                if rows.len() == 4 {
                    rows.remove(0);
                }
                rows[1]["payload"] = if yaml.contains("new.test") {
                    "new.test"
                } else {
                    "old.test"
                }
                .into();
                for row in &mut rows {
                    row["extra"]["disabled"] = false.into();
                }
                if yaml.contains("hosts.dev.test") {
                    rows.insert(
                        0,
                        json!({"type":"Domain","payload":"hosts.dev.test","proxy":"DIRECT"}),
                    );
                }
                applied.lock().unwrap().push(yaml);
                loads += 1;
                if loads == 1 && case == DroppedReply {
                    continue;
                }
            } else if request.starts_with("PATCH /rules/disable") {
                if loads == 1 && matches!(case, ReloadRejectedDisable | HostsRejectedDisable) {
                    status = 503;
                } else if loads == 2 && case != RollbackIgnoredDisable {
                    let patch: std::collections::BTreeMap<usize, bool> =
                        serde_json::from_slice(&bytes).unwrap();
                    for (i, disabled) in patch {
                        rows[i]["extra"]["disabled"] = disabled.into();
                    }
                }
            }
            let reply = format!(
                "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.to_string().len()
            );
            stream.write_all(reply.as_bytes()).await.unwrap();
        }
    });

    let (emit, rx) = test_emitter();
    let mut rt = isolated_runtime(&dirs, &initial, &Arc::default(), &emit);
    rt.client = Some(client.clone());
    rt.streams.visibility = UiVisibility {
        main_visible: false,
        popover_visible: false,
    };
    if case == StartupIgnoredDisable {
        assert!(
            !replay_active_disabled_rules(&client, &dirs, &initial, &rt.system_hosts, &emit).await
        );
        assert!(rx.try_iter().any(
            |e| matches!(e, BackendEvent::Toast(t) if t.title.contains("未能恢复停用的规则"))
        ));
        assert!(reads.load(Ordering::SeqCst) >= 4);
        server.abort();
        return;
    }
    let hosts = matches!(case, HostsIgnoredDisable | HostsRejectedDisable);
    if hosts {
        std::fs::write(&rt.system_hosts_path, "10.0.0.1 hosts.dev.test\n").unwrap();
        rt.sync_system_hosts_if_changed().await;
        assert!(rt.system_hosts.routing_domains.is_empty());
        assert!(rt.system_hosts_fingerprint.is_none());
    } else {
        rt.handle_command(command).await;
    }
    let events = drain_events(&rx);
    let configs = reloads.lock().unwrap().clone();
    if case == NoOverlay {
        assert_eq!(configs.len(), 1, "{events:?}");
        assert_eq!(reads.load(Ordering::SeqCst), 1);
        assert!(
            events
                .iter()
                .any(|ev| matches!(ev, BackendEvent::Toast(t) if t.level == ToastLevel::Success))
        );
    } else {
        assert_eq!(configs.len(), 2, "{case:?}: {events:?}");
        assert_eq!(configs[1], original_yaml);
        if matches!(
            case,
            RefreshIgnoredDisable | SwitchWrongOrder | DroppedReply
        ) {
            assert!(configs[0].contains("new.test"));
        } else if hosts {
            assert!(configs[0].contains("hosts.dev.test"));
            assert!(
                reads.load(Ordering::SeqCst) >= if case == HostsIgnoredDisable { 5 } else { 4 }
            );
        }
        assert_eq!(rt.settings, initial);
        assert_eq!(crate::load_settings_with_env(&dirs, false, None), initial);
        assert_eq!(
            std::fs::read_to_string(&dirs.config_yaml).unwrap(),
            original_yaml
        );
        assert_eq!(
            std::fs::read_to_string(dirs.profile_path("old")).unwrap(),
            profile
        );
        let failed = case == RollbackIgnoredDisable;
        let title = if failed {
            "恢复配置均失败"
        } else {
            "已撤销变更"
        };
        if !hosts {
            let stage = if case == DroppedReply {
                "应用配置"
            } else {
                "应用规则"
            };
            assert!(events.iter().any(|ev| matches!(ev, BackendEvent::Toast(t)
                if t.level == ToastLevel::Error && t.title.contains(stage) && t.title.contains(title))), "{case:?}: {events:?}");
        }
        for event in events {
            match event {
                BackendEvent::Toast(t) => {
                    assert_ne!(t.level, ToastLevel::Success);
                    assert!(!failed || !t.title.contains("已撤销"));
                }
                BackendEvent::Settings(s) => assert_eq!(*s, initial),
                BackendEvent::Subscriptions(_, id) => assert_eq!(id.as_deref(), Some("old")),
                _ => {}
            }
        }
        let live = client.rules().await.unwrap().rules;
        assert_eq!(live[1].payload, "old.test");
        assert_eq!(
            live.iter().map(|r| r.extra.disabled).collect::<Vec<_>>(),
            [!failed, !failed, false]
        );
    }
    server.abort();
}

#[tokio::test]
async fn rule_overlay_failure_aborts_refresh_switch_and_reload_and_verifies_rollback() {
    for case in [
        RuleReloadCase::RefreshIgnoredDisable,
        RuleReloadCase::SwitchWrongOrder,
        RuleReloadCase::ReloadRejectedDisable,
        RuleReloadCase::RollbackIgnoredDisable,
    ] {
        exercise_rule_reload(case).await;
    }
}

#[tokio::test]
async fn rule_reload_recovers_after_lost_reply_and_failed_hosts_sync() {
    for case in [
        RuleReloadCase::DroppedReply,
        RuleReloadCase::HostsIgnoredDisable,
        RuleReloadCase::HostsRejectedDisable,
        RuleReloadCase::StartupIgnoredDisable,
    ] {
        exercise_rule_reload(case).await;
    }
}

#[tokio::test]
async fn rule_reload_without_overlay_only_reads_the_existing_rollback_snapshot() {
    exercise_rule_reload(RuleReloadCase::NoOverlay).await;
}

#[tokio::test]
async fn live_rule_write_failures_restore_order_disabled_bits_and_both_files() {
    let temp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(temp.path().into());
    dirs.ensure_layout().unwrap();
    let Ok(binary) = CoreStore::new(dirs.clone(), None).resolve_binary() else {
        eprintln!("skipping live rule rollback: no meow binary installed");
        return;
    };
    let mut initial = AppSettings {
        mixed_port: pick_free_port(),
        ..Default::default()
    };
    let old = "DOMAIN,old.test,DIRECT";
    let overlay = initial.active_rule_overlay_mut();
    overlay.insert_user_rule(old, &extract_base_rules(None).unwrap());
    overlay.set_disabled(meowoo_model::RuleRef::new(old, 0), true);
    save_settings(&dirs, &initial).unwrap();
    let settings_bytes = std::fs::read(&dirs.settings_json).unwrap();
    let yaml = meowoo_core_manager::build_runtime_config(&initial, OutboundMode::Rule, false, None)
        .unwrap();
    atomic_write_private(&dirs.config_yaml, yaml.as_bytes()).unwrap();
    let client = make_core_client(&dirs, ensure_secret_file(&dirs).unwrap());
    let mut core = ManagedCore::spawn(&binary, &dirs).unwrap();
    health_check(&client, initial.mixed_port.get(), Duration::from_secs(5))
        .await
        .unwrap();
    client.set_rule_disabled(0, true).await.unwrap();
    let snapshot = client.rules().await.unwrap();
    let revision = snapshot.edit_revision(None);
    let before = rule_summary(&snapshot);
    assert!(before[0].3);
    let (emit, rx) = test_emitter();
    let mut rt = isolated_runtime(&dirs, &initial, &Arc::default(), &emit);
    rt.client = Some(client.clone());
    for path in [&dirs.config_yaml, &dirs.settings_json] {
        let backup = path.with_extension("bak");
        std::fs::rename(path, &backup).unwrap();
        std::os::unix::fs::symlink(&backup, path).unwrap();
        let mut commands = vec![
            UiCommand::AppendRule {
                request_id: 78,
                subscription_id: None,
                rule: "DOMAIN,new.test,DIRECT".into(),
            },
            UiCommand::ReorderRule {
                revision,
                from: 0,
                to: 1,
            },
        ];
        if path == &dirs.settings_json {
            commands.push(UiCommand::ToggleRule {
                revision,
                index: 0,
                disabled: false,
            });
        }
        for cmd in commands {
            let adding = matches!(cmd, UiCommand::AppendRule { .. });
            rt.handle_command(cmd).await;
            let events = drain_events(&rx);
            assert!(events.iter().any(|e| matches!(e, BackendEvent::Toast(t) if t.level == ToastLevel::Error && t.title.contains("已恢复原规则") && t.detail.as_deref().is_some_and(|d| d.contains("symlink")))), "{events:?}");
            assert!(
                !events
                    .iter()
                    .any(|e| matches!(e, BackendEvent::Toast(t) if t.level == ToastLevel::Success))
            );
            if adding {
                assert!(
                    events
                        .iter()
                        .any(|e| matches!(e, BackendEvent::RuleSaved { index: None, .. }))
                );
            }
            assert_eq!(rule_summary(&client.rules().await.unwrap()), before);
            assert_eq!(rt.settings, initial);
            assert_eq!(std::fs::read(&dirs.settings_json).unwrap(), settings_bytes);
            assert_eq!(std::fs::read_to_string(&dirs.config_yaml).unwrap(), yaml);
        }
        std::fs::remove_file(path).unwrap();
        std::fs::rename(backup, path).unwrap();
    }
    core.stop_gracefully().await;
}

#[tokio::test]
async fn rule_append_rollback_never_claims_recovery_when_disable_patch_is_ignored() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let temp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(temp.path().into());
    dirs.ensure_layout().unwrap();
    let (emit, rx) = test_emitter();
    let mut initial = AppSettings::default();
    let base = extract_base_rules(None).unwrap();
    initial
        .active_rule_overlay_mut()
        .set_disabled(meowoo_model::RuleRef::new(&base[0], 0), true);
    let mut rt = isolated_runtime(&dirs, &initial, &Arc::default(), &emit);
    std::fs::create_dir(&dirs.settings_json).unwrap();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    rt.client = Some(CoreClient::new(
        ControlEndpoint::Tcp(listener.local_addr().unwrap()),
        None,
    ));
    let server = tokio::spawn(async move {
        let mut rows =
            vec![serde_json::json!({"type":"Match","proxy":"节点选择","extra":{"disabled":true}})];
        loop {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0; 16384];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            let body = if req.starts_with("GET /rules ") {
                serde_json::json!({"rules":rows}).to_string()
            } else {
                if req.starts_with("POST /rules/append") {
                    rows.push(
                        serde_json::json!({"type":"Domain","payload":"new.test","proxy":"DIRECT"}),
                    );
                } else if req.starts_with("PUT /configs") {
                    rows.truncate(1);
                    rows[0]["extra"]["disabled"] = false.into();
                }
                String::new()
            };
            let reply = format!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(reply.as_bytes()).await.unwrap();
        }
    });
    rt.handle_command(UiCommand::AppendRule {
        request_id: 78,
        subscription_id: None,
        rule: "DOMAIN,new.test,DIRECT".into(),
    })
    .await;
    let events = drain_events(&rx);
    assert!(events.iter().any(|e| matches!(e, BackendEvent::Toast(t) if t.level == ToastLevel::Error && t.title.contains("无法恢复原规则") && t.detail.as_deref().is_some_and(|d| d.contains("禁用状态")))), "{events:?}");
    assert!(!events.iter().any(|e| matches!(e, BackendEvent::Toast(t) if t.title.contains("已恢复") || t.level == ToastLevel::Success)));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, BackendEvent::RuleSaved { index: None, .. }))
    );
    assert_eq!(rt.settings, initial);
    assert!(!dirs.config_yaml.exists());
    server.abort();
}

#[tokio::test]
async fn settings_json_is_0600_and_rule_and_port_persist_failures_roll_back() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    let tmp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(tmp.path().to_path_buf());
    dirs.ensure_layout().unwrap();

    let port = pick_free_port();
    let initial = AppSettings {
        mixed_port: port,
        ..AppSettings::default()
    };
    save_settings(&dirs, &initial).unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&dirs.settings_json)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "settings.json must be persisted with 0600");
    }

    std::fs::write(&dirs.config_yaml, "# original-config\n").unwrap();
    let settings_bak = dirs.root.join("settings.json.bak");
    std::fs::rename(&dirs.settings_json, &settings_bak).unwrap();
    std::os::unix::fs::symlink(&settings_bak, &dirs.settings_json).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first = req.lines().next().unwrap_or("");
                let (status, body) = if first.starts_with("GET /rules") {
                    (
                        "200 OK",
                        r#"{"rules":[{"type":"DOMAIN","payload":"example.com","proxy":"DIRECT","disabled":false},{"type":"MATCH","payload":"","proxy":"DIRECT","disabled":false}]}"#,
                    )
                } else {
                    ("204 No Content", "")
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    let (emit, ev_rx) = test_emitter();
    let (tx, _rx) = async_mpsc::channel(8);
    let mut machine = CoreMachine::new();
    let _ = step_supervision_running(&mut machine, "0.30.0".into(), Some(10), false);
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
        settings: initial.clone(),
        active_port: port,
        mode: OutboundMode::Rule,
        machine,
        managed_core: None,
        pending_under_helper: false,
        pending_core_version: None,
        helper: isolated_helper(),
        client: Some(CoreClient::new(ControlEndpoint::Tcp(addr), None)),
        streams: StreamSupervisor::new(),
        accounting: TrafficAccountingRuntime::load(dirs.traffic_ledger_json.clone(), unix_now()),
        delay_test: None,
        backoff_deadline: None,
        internal_tx: tx,
        app_updater: AppUpdateRuntime::new(&dirs, false, false, &emit),
        core_updates: CoreUpdateJobs::default(),
        subscriptions: SubscriptionJobs::default(),
        rule_provider_refresh: None,
        shutdown: CancellationToken::new(),
        emit: Arc::clone(&emit),
    };

    let revision = rt
        .client
        .as_ref()
        .unwrap()
        .rules()
        .await
        .unwrap()
        .edit_revision(None);
    for cmd in [
        UiCommand::ToggleRule {
            revision,
            index: 0,
            disabled: true,
        },
        UiCommand::ReorderRule {
            revision,
            from: 1,
            to: 0,
        },
        UiCommand::AppendRule {
            request_id: 78,
            subscription_id: None,
            rule: "DOMAIN,added.example,DIRECT".into(),
        },
        UiCommand::SetMixedPort(port),
    ] {
        rt.handle_command(cmd).await;
        assert_eq!(
            rt.settings, initial,
            "failed settings.json persist must roll back in-memory settings"
        );
        assert_eq!(
            std::fs::read_to_string(&dirs.config_yaml).unwrap(),
            "# original-config\n",
            "failed settings persist must not write mismatched config.yaml"
        );
        let events = drain_events(&ev_rx);
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, BackendEvent::Toast(t) if t.level == ToastLevel::Success)),
            "failed persist must not emit success toast: {events:?}"
        );
    }

    srv.abort();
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
        tx: ev_tx,
        waker: Arc::new(Mutex::new(None)),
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
        pending_under_helper: false,
        pending_core_version: None,
        helper: isolated_helper(),
        client: Some(CoreClient::new(ControlEndpoint::Tcp(addr), None)),
        streams,
        accounting: TrafficAccountingRuntime::load(dirs.traffic_ledger_json.clone(), unix_now()),
        delay_test: None,
        backoff_deadline: None,
        internal_tx,
        app_updater: AppUpdateRuntime::new(&dirs, false, false, &emit),
        core_updates: CoreUpdateJobs::default(),
        subscriptions: SubscriptionJobs::with_shutdown(shutdown.clone()),
        rule_provider_refresh: None,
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
            match ev_rx.recv_timeout(Duration::from_millis(50)) {
                Ok(_) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => return true,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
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

#[test]
fn validate_core_binary_version_handles_build_metadata_across_channels() {
    use meowoo_model::{CoreVersion, UpdateChannel};

    let stable_with_build: CoreVersion = "0.31.2+e82adf4".parse().unwrap();
    let stable_other_build: CoreVersion = "0.31.2+deadbee".parse().unwrap();
    let alpha_with_build: CoreVersion = "0.31.2-alpha+e82adf4".parse().unwrap();
    let below_min: CoreVersion = "0.29.9+e82adf4".parse().unwrap();

    assert!(
        core_update::validate_core_binary_version(
            UpdateChannel::Stable,
            "0.31.2",
            &stable_with_build
        )
        .is_ok()
    );
    assert!(
        core_update::validate_core_binary_version(
            UpdateChannel::Stable,
            "0.31.2+e82adf4",
            &stable_with_build
        )
        .is_ok()
    );
    assert!(
        core_update::validate_core_binary_version(
            UpdateChannel::Stable,
            "0.31.2+e82adf4",
            &stable_other_build
        )
        .is_err()
    );
    assert!(
        core_update::validate_core_binary_version(
            UpdateChannel::Stable,
            "0.31.2",
            &alpha_with_build
        )
        .is_err()
    );
    assert!(
        core_update::validate_core_binary_version(
            UpdateChannel::Alpha,
            "Prerelease-Alpha",
            &alpha_with_build
        )
        .is_ok()
    );
    assert!(
        core_update::validate_core_binary_version(
            UpdateChannel::Alpha,
            "0.31.2-alpha+e82adf4",
            &alpha_with_build
        )
        .is_ok()
    );
    assert!(
        core_update::validate_core_binary_version(
            UpdateChannel::Alpha,
            "0.31.2-alpha+f93bcf5",
            &alpha_with_build
        )
        .is_err()
    );
    assert!(
        core_update::validate_core_binary_version(
            UpdateChannel::Alpha,
            "Prerelease-Alpha",
            &below_min
        )
        .is_err()
    );
    assert!(
        core_update::validate_core_binary_version(UpdateChannel::Stable, "0.29.9", &below_min)
            .is_err()
    );
}

#[cfg(unix)]
fn tar_gz_binary(tmp_root: &Path, tag: &str, script: &[u8]) -> (Vec<u8>, String) {
    use std::os::unix::fs::PermissionsExt as _;

    let stage = tmp_root.join(format!("pkg-{tag}"));
    std::fs::create_dir_all(&stage).unwrap();
    let bin = stage.join("meow");
    std::fs::write(&bin, script).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let archive_path = tmp_root.join(format!("pkg-{tag}.tar.gz"));
    let status = std::process::Command::new("/usr/bin/tar")
        .args(["-czf"])
        .arg(&archive_path)
        .arg("-C")
        .arg(&stage)
        .arg("meow")
        .status()
        .expect("run /usr/bin/tar");
    assert!(status.success(), "tar -czf failed: {status}");
    let bytes = std::fs::read(&archive_path).unwrap();
    let sha = meowoo_core_manager::compute_sha256_hex(&bytes);
    (bytes, sha)
}

#[cfg(unix)]
#[tokio::test]
async fn core_upgrade_flow_supports_consecutive_semver_build_metadata_upgrades() {
    use meowoo_model::{CompatibilityStatus, CoreVersion, UpdateChannel};
    use std::os::unix::fs::PermissionsExt as _;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().join("app"));
    dirs.ensure_layout().expect("layout");
    let store = CoreStore::new(dirs.clone(), None);

    let mixed_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind fake mixed port");
    let mixed_port = Port::try_new(mixed_listener.local_addr().unwrap().port()).unwrap();

    let ctrl_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind fake control listener");
    let ctrl_addr = ctrl_listener.local_addr().expect("ctrl addr");
    let reported_version = Arc::new(Mutex::new("0.31.2-alpha+e82adf4".to_string()));
    let srv_ver = Arc::clone(&reported_version);
    let srv_port = mixed_port.get();
    let ctrl_server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = ctrl_listener.accept().await else {
                break;
            };
            let ver = srv_ver.lock().unwrap().clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let Ok(n) = stream.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let body = if first_line.starts_with("GET /version") {
                    format!(r#"{{"version":"{ver}"}}"#)
                } else if first_line.starts_with("GET /configs") {
                    format!(
                        r#"{{"mixed-port":{srv_port},"allow-lan":false,"mode":"rule","log-level":"info"}}"#
                    )
                } else {
                    "{}".to_string()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

    let (emit, _ev_rx) = test_emitter();
    let (internal_tx, mut internal_rx) = async_mpsc::channel(8);
    let settings = AppSettings {
        mixed_port,
        update_channel: UpdateChannel::Alpha,
        ..AppSettings::default()
    };
    let mut machine = CoreMachine::new();
    let _ = step_supervision_running(&mut machine, "0.30.0".into(), Some(100), false);
    let mut rt = BackendRuntime {
        dirs: dirs.clone(),
        store: store.clone(),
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
        settings,
        active_port: mixed_port,
        mode: OutboundMode::Rule,
        machine,
        managed_core: None,
        pending_under_helper: false,
        pending_core_version: None,
        helper: isolated_helper(),
        client: Some(CoreClient::new(ControlEndpoint::Tcp(ctrl_addr), None)),
        streams: StreamSupervisor::new(),
        accounting: TrafficAccountingRuntime::load(dirs.traffic_ledger_json.clone(), unix_now()),
        delay_test: None,
        backoff_deadline: None,
        internal_tx,
        app_updater: AppUpdateRuntime::new(&dirs, false, false, &emit),
        core_updates: CoreUpdateJobs::default(),
        subscriptions: SubscriptionJobs::default(),
        rule_provider_refresh: None,
        shutdown: CancellationToken::new(),
        emit,
    };

    for (ver_str, prev_expected) in [
        ("0.31.2-alpha+e82adf4", None),
        ("0.31.2-alpha+f93bcf5", Some("0.31.2-alpha+e82adf4")),
    ] {
        *reported_version.lock().unwrap() = ver_str.to_string();
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = \"-v\" ]; then echo 'Meow Meta {ver_str}'; exit 0; fi\nif [ \"$1\" = \"-t\" ]; then exit 0; fi\nexec /bin/sleep 30\n"
        );
        let (archive, sha) = tar_gz_binary(tmp.path(), ver_str, script.as_bytes());
        let staged_bin = store
            .stage_verified_archive(ver_str, "meow.tar.gz", &archive, &sha)
            .expect("stage +build archive");
        let parsed = meowoo_core_manager::validate_version(&staged_bin)
            .await
            .expect("validate_version -v on +build");
        assert_eq!(parsed.to_string(), ver_str);
        assert_eq!(
            parsed.compatibility(),
            CompatibilityStatus::UnverifiedHigher
        );
        core_update::validate_core_binary_version(UpdateChannel::Alpha, ver_str, &parsed)
            .expect("validate_core_binary_version");

        let _ = rt.machine.step(CoreEvent::UpgradeRequested {
            target_version: ver_str.to_string(),
        });
        rt.run_upgrade_flow(core_update::PreparedCore {
            channel: UpdateChannel::Alpha,
            version: ver_str.to_string(),
            actual_version: parsed.clone(),
            sha: sha.clone(),
            binary: staged_bin.clone(),
        })
        .await;

        let ev = internal_rx.recv().await.expect("upgrade result event");
        match ev {
            CoreEvent::UpgradeSucceeded { version, .. } => {
                assert_eq!(version, ver_str);
                let api_parsed = CoreVersion::parse_api_version(&version)
                    .expect("parse /version response with +build");
                assert_eq!(api_parsed, parsed);
                let _ = rt.machine.step(CoreEvent::UpgradeSucceeded {
                    version,
                    pid: rt.managed_core.as_ref().and_then(ManagedCore::pid),
                    started_at_unix: unix_now(),
                    under_helper: false,
                });
            }
            other => panic!("expected UpgradeSucceeded for {ver_str}, got {other:?}"),
        }

        let ptr = store.read_pointer().unwrap().expect("pointer committed");
        assert_eq!(ptr.version, ver_str);
        assert_eq!(ptr.previous.as_deref(), prev_expected);
        assert_eq!(
            std::fs::metadata(&staged_bin).unwrap().permissions().mode() & 0o111,
            0o111
        );
    }

    if let Some(mut core) = rt.managed_core.take() {
        core.stop_gracefully().await;
    }
    ctrl_server.abort();
}

#[cfg(unix)]
struct RestartMockHelper {
    socket: PathBuf,
    api_sock: PathBuf,
    applied_calls: Arc<Mutex<Vec<(u16, String, bool)>>>,
    rollback_calls: Arc<std::sync::atomic::AtomicU32>,
    stop_calls: Arc<std::sync::atomic::AtomicU32>,
    fail_tun_apply_remaining: Arc<std::sync::atomic::AtomicU32>,
    state: Arc<tokio::sync::Mutex<RestartMockHelperState>>,
    cancel: CancellationToken,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

#[cfg(unix)]
struct RestartMockHelperState {
    core_running: bool,
    core_pid: Option<u32>,
    timeout_next_probe: bool,
    download_total: u64,
    tun_enabled: bool,
    mixed_port: u16,
    mode: String,
    port_holder: Option<tokio::net::TcpListener>,
}

#[cfg(unix)]
impl RestartMockHelper {
    async fn start(tmp: &Path) -> Self {
        Self::start_with_version(tmp, "0.30.5").await
    }

    async fn start_with_version(tmp: &Path, version: &'static str) -> Self {
        use meowoo_helper_proto::{
            HelperRequest, HelperResponse, HelperStatus, PROTOCOL_VERSION, decode_request,
            encode_response,
        };
        use std::sync::atomic::AtomicU32;
        use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};

        let socket = tmp.join("restart-mock-helper.sock");
        let api_sock = tmp.join("restart-mock-api.sock");
        let applied_calls: Arc<Mutex<Vec<(u16, String, bool)>>> = Arc::new(Mutex::new(Vec::new()));
        let rollback_calls = Arc::new(AtomicU32::new(0));
        let stop_calls = Arc::new(AtomicU32::new(0));
        let fail_tun_apply_remaining = Arc::new(AtomicU32::new(0));
        let state = Arc::new(tokio::sync::Mutex::new(RestartMockHelperState {
            core_running: false,
            core_pid: None,
            timeout_next_probe: false,
            download_total: 0,
            tun_enabled: false,
            mixed_port: 0,
            mode: "rule".into(),
            port_holder: None,
        }));
        let cancel = CancellationToken::new();

        let api_listener = tokio::net::UnixListener::bind(&api_sock).expect("bind mock api sock");
        let api_state = Arc::clone(&state);
        let api_cancel = cancel.clone();
        let api_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = api_cancel.cancelled() => break,
                    accepted = api_listener.accept() => {
                        let Ok((mut stream, _)) = accepted else { continue };
                        let st = Arc::clone(&api_state);
                        tokio::spawn(async move {
                            let mut buf = [0u8; 4096];
                            let Ok(n) = stream.read(&mut buf).await else { return };
                            if n == 0 {
                                return;
                            }
                            let req = String::from_utf8_lossy(&buf[..n]);
                            let first_line = req.lines().next().unwrap_or("");
                            let (status_line, body) = if first_line.starts_with("GET /version") {
                                ("200 OK", format!(r#"{{"version":"{version}"}}"#))
                            } else if first_line.starts_with("GET /connections") {
                                let total = st.lock().await.download_total;
                                ("200 OK", format!(r#"{{"downloadTotal":{total},"connections":[]}}"#))
                            } else if first_line.starts_with("PATCH /configs") {
                                if let Some((_, raw_body)) = req.split_once("\r\n\r\n")
                                    && let Ok(val) = serde_json::from_str::<serde_json::Value>(raw_body)
                                    && let Some(m) = val.get("mode").and_then(serde_json::Value::as_str)
                                {
                                    st.lock().await.mode = m.to_string();
                                }
                                ("204 No Content", String::new())
                            } else if first_line.starts_with("GET /configs") {
                                let guard = st.lock().await;
                                let body = serde_json::json!({
                                    "mixed-port": guard.mixed_port,
                                    "allow-lan": false,
                                    "mode": guard.mode,
                                    "log-level": "info",
                                    "tun-enable": guard.tun_enabled
                                })
                                .to_string();
                                ("200 OK", body)
                            } else if first_line.starts_with("GET /proxies") {
                                ("200 OK", r#"{"proxies":{}}"#.to_string())
                            } else if first_line.starts_with("GET /rules") {
                                ("200 OK", r#"{"rules":[]}"#.to_string())
                            } else {
                                ("200 OK", "{}".to_string())
                            };
                            let resp = format!(
                                "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = stream.write_all(resp.as_bytes()).await;
                        });
                    }
                }
            }
        });

        let helper_listener =
            tokio::net::UnixListener::bind(&socket).expect("bind mock helper sock");
        let srv_state = Arc::clone(&state);
        let srv_calls = Arc::clone(&applied_calls);
        let srv_rollbacks = Arc::clone(&rollback_calls);
        let srv_stops = Arc::clone(&stop_calls);
        let srv_fails = Arc::clone(&fail_tun_apply_remaining);
        let srv_api = api_sock.clone();
        let srv_cancel = cancel.clone();
        let helper_task = tokio::spawn(async move {
            let make_status = |g: &RestartMockHelperState, api: &Path| HelperStatus {
                protocol_version: PROTOCOL_VERSION,
                core_running: g.core_running,
                core_version: Some(version.into()),
                core_pid: g.core_pid,
                tun_enabled: g.tun_enabled,
                restart_count: 0,
                gave_up: false,
                control_socket_path: Some(api.display().to_string()),
            };
            loop {
                tokio::select! {
                    _ = srv_cancel.cancelled() => break,
                    accepted = helper_listener.accept() => {
                        let Ok((stream, _)) = accepted else { continue };
                        let st = Arc::clone(&srv_state);
                        let calls = Arc::clone(&srv_calls);
                        let rollbacks = Arc::clone(&srv_rollbacks);
                        let stops = Arc::clone(&srv_stops);
                        let fails = Arc::clone(&srv_fails);
                        let api = srv_api.clone();
                        tokio::spawn(async move {
                            let (r, mut w) = stream.into_split();
                            let mut reader = BufReader::new(r);
                            let mut line = String::new();
                            if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                                return;
                            }
                            let resp = match decode_request(line.as_bytes()) {
                                Ok(HelperRequest::Ping | HelperRequest::Status) => {
                                    if std::mem::take(&mut st.lock().await.timeout_next_probe) {
                                        tokio::time::sleep(Duration::from_secs(3)).await;
                                        drop(w);
                                        return;
                                    }
                                    let g = st.lock().await;
                                    HelperResponse::Ok {
                                        status: make_status(&g, &api),
                                    }
                                }
                                Ok(HelperRequest::ApplyCore {
                                    config_yaml,
                                    tun_enabled,
                                }) => {
                                    let parsed: serde_json::Value =
                                        serde_saphyr::from_str(&config_yaml)
                                            .expect("valid yaml in ApplyCore");
                                    let port = parsed
                                        .get("mixed-port")
                                        .and_then(serde_json::Value::as_u64)
                                        .and_then(|p| u16::try_from(p).ok())
                                        .expect("mixed-port");
                                    let mode = parsed
                                        .get("mode")
                                        .and_then(serde_json::Value::as_str)
                                        .unwrap_or("rule")
                                        .to_string();
                                    calls.lock().unwrap().push((port, mode.clone(), tun_enabled));

                                    if tun_enabled
                                        && fails
                                            .try_update(Ordering::AcqRel, Ordering::Acquire, |left| {
                                                left.checked_sub(1)
                                            })
                                            .is_ok()
                                    {
                                        HelperResponse::Error {
                                            code: "tun_apply_failed".into(),
                                            message: "simulated macOS utun teardown race".into(),
                                        }
                                    } else {
                                        let mut g = st.lock().await;
                                        if g.port_holder.is_none() || g.mixed_port != port {
                                            g.port_holder = None;
                                            match tokio::net::TcpListener::bind(("127.0.0.1", port))
                                                .await
                                            {
                                                Ok(listener) => g.port_holder = Some(listener),
                                                Err(err) => {
                                                    let bytes = encode_response(
                                                        &HelperResponse::Error {
                                                            code: "spawn_failed".into(),
                                                            message: format!(
                                                                "bind 127.0.0.1:{port} failed: {err}"
                                                            ),
                                                        },
                                                    )
                                                    .expect("encode error");
                                                    let _ = w.write_all(&bytes).await;
                                                    let _ = w.shutdown().await;
                                                    return;
                                                }
                                            }
                                        }
                                        g.core_running = true;
                                        g.core_pid = Some(4242);
                                        g.tun_enabled = tun_enabled;
                                        g.mixed_port = port;
                                        g.mode = mode;
                                        HelperResponse::Ok {
                                            status: make_status(&g, &api),
                                        }
                                    }
                                }
                                Ok(op @ (HelperRequest::StopCore | HelperRequest::RollbackCore)) => {
                                    if op == HelperRequest::RollbackCore {
                                        rollbacks.fetch_add(1, Ordering::AcqRel);
                                    } else {
                                        stops.fetch_add(1, Ordering::AcqRel);
                                    }
                                    let mut g = st.lock().await;
                                    g.core_running = false;
                                    g.core_pid = None;
                                    g.tun_enabled = false;
                                    g.port_holder = None;
                                    HelperResponse::Ok {
                                        status: make_status(&g, &api),
                                    }
                                }
                                _ => HelperResponse::Error {
                                    code: "unexpected".into(),
                                    message: "unexpected request".into(),
                                },
                            };
                            let bytes = encode_response(&resp).expect("encode helper response");
                            let _ = w.write_all(&bytes).await;
                            let _ = w.shutdown().await;
                        });
                    }
                }
            }
        });

        Self {
            socket,
            api_sock,
            applied_calls,
            rollback_calls,
            stop_calls,
            fail_tun_apply_remaining,
            state,
            cancel,
            tasks: vec![api_task, helper_task],
        }
    }

    async fn seed_running_core(&self, port: Port, mode: OutboundMode, tun_enabled: bool) {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", port.get()))
            .await
            .expect("bind seeded helper port");
        let mut g = self.state.lock().await;
        g.core_running = true;
        g.core_pid = Some(4242);
        g.tun_enabled = tun_enabled;
        g.mixed_port = port.get();
        g.mode = mode.as_api_str().to_string();
        g.port_holder = Some(listener);
    }

    fn bridge(&self) -> HelperBridge<SessionMockInstaller> {
        HelperBridge::new(
            HelperEndpointPolicy::IsolatedOverride(self.socket.clone()),
            Arc::new(SessionMockInstaller {
                installed: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            }),
            false,
        )
    }

    async fn shutdown(self) {
        self.cancel.cancel();
        self.state.lock().await.port_holder = None;
        for t in self.tasks {
            t.abort();
        }
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn live_backend_update_adopts_real_core_and_quits_it_normally() {
    let tmp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(tmp.path().join("app"));
    dirs.ensure_layout().unwrap();
    let Ok(binary) = CoreStore::new(dirs.clone(), None).resolve_binary() else {
        eprintln!("skipping app update adoption: no meow binary installed");
        return;
    };
    let settings = AppSettings {
        mixed_port: pick_free_port(),
        last_session_outbound_mode: Some(OutboundMode::Global),
        last_session_sysproxy_enabled: Some(true),
        ..Default::default()
    };
    let port = settings.mixed_port.get();
    let yaml =
        meowoo_core_manager::build_runtime_config(&settings, OutboundMode::Global, false, None)
            .unwrap();
    atomic_write_private(&dirs.config_yaml, yaml.as_bytes()).unwrap();
    let client = make_core_client(&dirs, ensure_secret_file(&dirs).unwrap());
    let bundle = tmp.path().join("Old Meowoo.app");
    std::fs::create_dir(&bundle).unwrap();
    let old_binary = bundle.join("meow");
    std::fs::copy(binary, &old_binary).unwrap();
    let core = ManagedCore::spawn(&old_binary, &dirs).unwrap();
    let pid = core.pid().unwrap();
    health_check(&client, port, Duration::from_secs(5))
        .await
        .unwrap();
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let mut tunnel =
        open_proxy_tunnel(port, "127.0.0.1", listener.local_addr().unwrap().port()).await;
    let timeout = Duration::from_secs(3);
    tunnel.write_u8(1).await.unwrap();
    let (mut sink, _) = tokio::time::timeout(timeout, listener.accept())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        tokio::time::timeout(timeout, sink.read_u8())
            .await
            .unwrap()
            .unwrap(),
        1
    );
    let proxy = Arc::new(SystemProxyService::new(
        meowoo_platform::InMemorySystemProxy::new(),
    ));
    proxy.force_takeover(port).unwrap();
    let (cmd, rx) = mpsc::sync_channel(32);
    let (tx, events) = mpsc::sync_channel(256);
    core.detach_for_update();
    std::fs::remove_dir_all(bundle).unwrap();
    let actor = tokio::spawn(run_backend_with_deps_and_hosts(
        BackendDeps {
            dirs: dirs.clone(),
            settings,
            allow_auto_app_update: false,
            sysproxy: Arc::clone(&proxy),
            helper: isolated_helper(),
            keychain: Arc::new(meowoo_platform::InMemoryCredentialStore::default()),
            intervals: BackendIntervals::PRODUCTION,
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        dirs.root.join("system-hosts.isolated"),
        true,
        None,
        rx,
        tx,
        Arc::new(Mutex::new(None)),
    ));
    let mut state = meowoo_model::AppState::default();
    state.update_restore = UpdateRestore::Restoring;
    let limit = tokio::time::Instant::now() + Duration::from_secs(8);
    while state.update_restore.is_active() && tokio::time::Instant::now() < limit {
        for ev in drain_events(&events) {
            state.apply_event(ev);
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    tunnel.write_u8(2).await.unwrap();
    assert_eq!(
        tokio::time::timeout(timeout, sink.read_u8())
            .await
            .unwrap()
            .unwrap(),
        2
    );
    drop(tunnel);
    drop(sink);
    let live = client.configs().await;
    cmd.send(UiCommand::Quit).unwrap();
    tokio::time::timeout(Duration::from_secs(8), actor)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state.core_status.running_pid(), Some(pid));
    assert_eq!(state.update_restore, UpdateRestore::Idle);
    assert_eq!(state.system_proxy, SystemProxyState::Ours { port });
    assert_eq!(state.mode, OutboundMode::Global);
    assert_eq!(live.unwrap().mixed_port, port);
    assert!(is_loopback_port_free(port));
    assert!(!dirs.pid_file.exists() && !dirs.control_sock.exists());
    assert_eq!(proxy.inspect(port).unwrap(), SystemProxyState::Off);
}

#[tokio::test]
async fn live_backend_update_quit_while_waiting_leaves_foreign_system_proxy_untouched() {
    let tmp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(tmp.path().join("app"));
    dirs.ensure_layout().unwrap();
    let holder = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = Port::try_new(holder.local_addr().unwrap().port()).unwrap();
    let settings = AppSettings {
        mixed_port: port,
        ..Default::default()
    };
    let proxy = Arc::new(SystemProxyService::new(
        meowoo_platform::InMemorySystemProxy::new(),
    ));
    let before = proxy.force_takeover(port.get()).unwrap();
    let (cmd, rx) = mpsc::sync_channel(32);
    let (tx, events) = mpsc::sync_channel(256);
    let actor = tokio::spawn(run_backend_with_deps_and_hosts(
        BackendDeps {
            dirs: dirs.clone(),
            settings,
            allow_auto_app_update: false,
            sysproxy: Arc::clone(&proxy),
            helper: isolated_helper(),
            keychain: Arc::new(meowoo_platform::InMemoryCredentialStore::default()),
            intervals: BackendIntervals::PRODUCTION,
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        dirs.root.join("system-hosts.isolated"),
        true,
        None,
        rx,
        tx,
        Arc::new(Mutex::new(None)),
    ));
    let limit = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let events = drain_events(&events);
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, BackendEvent::SystemProxy(SystemProxyState::Ours { .. })))
        );
        if events.contains(&BackendEvent::UpdateRestore(UpdateRestore::WaitingForPort)) {
            break;
        }
        assert!(tokio::time::Instant::now() < limit);
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    cmd.send(UiCommand::Quit).unwrap();
    actor.await.unwrap();
    assert_eq!(proxy.inspect(port.get()).unwrap(), before);
    assert!(!dirs.settings_json.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn live_backend_update_waits_past_old_deadline_and_restores_only_on_saved_port() {
    let tmp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(tmp.path().join("app"));
    dirs.ensure_layout().unwrap();
    let holder = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = Port::try_new(holder.local_addr().unwrap().port()).unwrap();
    let settings = AppSettings {
        mixed_port: port,
        last_session_sysproxy_enabled: Some(true),
        last_session_tun_enabled: Some(true),
        ..Default::default()
    };
    save_settings(&dirs, &settings).unwrap();
    let server = RestartMockHelper::start(tmp.path()).await;
    let proxy = Arc::new(SystemProxyService::new(
        meowoo_platform::InMemorySystemProxy::new(),
    ));
    let (cmd, rx) = mpsc::sync_channel(32);
    let (tx, events) = mpsc::sync_channel(256);
    let actor = tokio::spawn(run_backend_with_deps_and_hosts(
        BackendDeps {
            dirs: dirs.clone(),
            settings,
            allow_auto_app_update: false,
            sysproxy: Arc::clone(&proxy),
            helper: server.bridge(),
            keychain: Arc::new(meowoo_platform::InMemoryCredentialStore::default()),
            intervals: BackendIntervals::PRODUCTION,
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        dirs.root.join("system-hosts.isolated"),
        true,
        None,
        rx,
        tx,
        Arc::new(Mutex::new(None)),
    ));
    tokio::time::sleep(Duration::from_millis(3300)).await;
    let mut state = meowoo_model::AppState::default();
    for event in drain_events(&events) {
        state.apply_event(event);
    }
    assert_eq!(state.update_restore, UpdateRestore::WaitingForPort);
    assert_eq!(state.active_port, Some(port));
    assert!(state.toast.is_none());
    assert!(server.applied_calls.lock().unwrap().is_empty());
    assert_eq!(proxy.inspect(port.get()).unwrap(), SystemProxyState::Off);
    drop(holder);
    let limit = tokio::time::Instant::now() + Duration::from_secs(6);
    while state.update_restore.is_active() && tokio::time::Instant::now() < limit {
        for event in drain_events(&events) {
            state.apply_event(event);
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert_eq!(state.update_restore, UpdateRestore::Idle);
    assert_eq!(state.active_port, Some(port));
    assert!(state.core_status.is_running() && state.tun_status.is_active());
    assert_eq!(
        state.system_proxy,
        SystemProxyState::Ours { port: port.get() }
    );
    assert!(
        server
            .applied_calls
            .lock()
            .unwrap()
            .iter()
            .all(|(p, _, _)| *p == port.get())
    );
    assert_eq!(
        crate::load_settings_with_env(&dirs, false, None).mixed_port,
        port
    );
    cmd.send(UiCommand::Quit).unwrap();
    actor.await.unwrap();
    server.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn live_backend_apply_and_restart_keeps_helper_port_sysproxy_tun_and_mode() {
    check_app_update_helper_handoff(false).await;
}

#[cfg(unix)]
#[tokio::test]
async fn live_backend_update_reconnects_to_late_control_socket_without_reconfiguring_core() {
    check_app_update_helper_handoff(true).await;
}

#[cfg(unix)]
async fn check_app_update_helper_handoff(delay_control: bool) {
    use std::os::unix::fs::PermissionsExt as _;

    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().join("app"));
    dirs.ensure_layout().expect("layout");
    let saved_port = pick_free_port();
    let helper_srv = RestartMockHelper::start(tmp.path()).await;
    helper_srv
        .seed_running_core(saved_port, OutboundMode::Global, true)
        .await;

    let pid = std::process::id();
    helper_srv.state.lock().await.core_pid = Some(pid);
    let os_proxy = Arc::new(SystemProxyService::new(
        meowoo_platform::InMemorySystemProxy::new(),
    ));
    let enabled_state = os_proxy
        .force_takeover(saved_port.get())
        .expect("enable sysproxy");
    assert_eq!(
        enabled_state,
        SystemProxyState::Ours {
            port: saved_port.get()
        }
    );

    let apps_dir = tmp.path().join("apps");
    let target_app = apps_dir.join("Meowoo.app");
    let staged_app = tmp.path().join("staged/Meowoo.app");
    for (dir, ver) in [(&target_app, "0.8.0"), (&staged_app, "0.9.0")] {
        let macos = dir.join("Contents/MacOS");
        std::fs::create_dir_all(&macos).expect("create app dirs");
        std::fs::write(
            dir.join("Contents/Info.plist"),
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>meowoo</string>
<key>CFBundleIdentifier</key><string>app.meowoo</string>
<key>CFBundleShortVersionString</key><string>{ver}</string>
</dict></plist>"#
            ),
        )
        .expect("write plist");
        let bin = macos.join("meowoo");
        std::fs::write(&bin, "#!/bin/sh\nexit 0\n").expect("write app bin");
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }
    let handoff_marker = tmp.path().join("handoff-ran.txt");
    let fake_current_exe = tmp.path().join("fake-meowoo-helper-runner");
    std::fs::write(
        &fake_current_exe,
        format!(
            "#!/bin/sh\necho ok > '{}'\nexit 0\n",
            handoff_marker.display()
        ),
    )
    .expect("write fake exe");
    std::fs::set_permissions(&fake_current_exe, std::fs::Permissions::from_mode(0o755))
        .expect("chmod fake exe");
    let handoff = prepare_same_volume_handoff(
        &target_app,
        &staged_app,
        &fake_current_exe,
        "0.9.0",
        Some(dirs.root.join(ROLLBACK_NOTICE_FILENAME)),
        LaunchModeArg::DirectExec,
    )
    .expect("prepare same-volume handoff");

    let old_settings = AppSettings {
        mixed_port: saved_port,
        last_session_tun_enabled: None,
        last_session_sysproxy_enabled: None,
        last_session_outbound_mode: None,
        ..AppSettings::default()
    };
    save_settings(&dirs, &old_settings).unwrap();

    let (emit, ev_rx) = test_emitter();
    let (internal_tx, _internal_rx) = async_mpsc::channel(8);
    let mut old_helper = helper_srv.bridge();
    old_helper.service_state = HelperServiceState::Installed;
    old_helper.tun_desired = true;
    old_helper.tun_status = TunStatus::Running;
    old_helper.core_pid = Some(pid);
    let mut old_machine = CoreMachine::new();
    let original_start = unix_now() - 1200;
    let _ = step_supervision_running_since(
        &mut old_machine,
        "0.30.5".into(),
        Some(pid),
        true,
        original_start,
    );
    let mut old_rt = BackendRuntime {
        dirs: dirs.clone(),
        store: CoreStore::new(dirs.clone(), None),
        sysproxy_coord: SysproxyCoordinator::new(Arc::clone(&os_proxy), enabled_state),
        system_hosts_path: dirs.root.join("system-hosts.isolated"),
        system_hosts: SystemHostsSnapshot::default(),
        system_hosts_fingerprint: None,
        keychain: Arc::new(meowoo_platform::InMemoryCredentialStore::default()),
        settings: old_settings,
        active_port: saved_port,
        mode: OutboundMode::Global,
        machine: old_machine,
        managed_core: None,
        pending_under_helper: false,
        pending_core_version: None,
        helper: old_helper,
        client: Some(CoreClient::new(
            ControlEndpoint::Unix(helper_srv.api_sock.clone()),
            None,
        )),
        streams: StreamSupervisor::new(),
        accounting: TrafficAccountingRuntime::load(dirs.traffic_ledger_json.clone(), unix_now()),
        delay_test: None,
        backoff_deadline: None,
        internal_tx,
        app_updater: AppUpdateRuntime::new(&dirs, false, false, &emit),
        core_updates: CoreUpdateJobs::default(),
        subscriptions: SubscriptionJobs::default(),
        rule_provider_refresh: None,
        shutdown: CancellationToken::new(),
        emit: Arc::clone(&emit),
    };

    assert!(
        !is_loopback_port_free(saved_port.get()),
        "old helper core must hold saved_port prior to ApplyAndRestart"
    );
    let mut broken = handoff.clone();
    broken.stage_dir = tmp.path().join("failed-stage");
    std::fs::create_dir(&broken.stage_dir).unwrap();
    broken.helper_bin = broken.stage_dir.join("missing-updater");
    assert!(!old_rt.execute_apply_and_restart_handoff(broken).await);
    assert!(!has_pending_app_handoff(&dirs));
    assert!(!drain_events(&ev_rx).contains(&BackendEvent::RequestAppQuitForUpdate));
    assert!(old_rt.machine.has_live_core());
    assert!(helper_srv.state.lock().await.tun_enabled);
    assert!(os_proxy.inspect(saved_port.get()).unwrap().is_ours());
    let quit_for_update = old_rt.execute_apply_and_restart_handoff(handoff).await;
    assert!(
        quit_for_update,
        "ApplyAndRestart handoff must complete and request app quit"
    );
    assert!(
        drain_events(&ev_rx)
            .iter()
            .any(|ev| matches!(ev, BackendEvent::RequestAppQuitForUpdate)),
        "ApplyAndRestart must emit RequestAppQuitForUpdate"
    );
    assert_eq!(helper_srv.stop_calls.load(Ordering::Acquire), 0);
    assert!(helper_srv.applied_calls.lock().unwrap().is_empty());
    assert!(helper_srv.state.lock().await.tun_enabled);
    assert!(has_pending_app_handoff(&dirs));
    assert!(!is_loopback_port_free(saved_port.get()));
    assert_eq!(
        os_proxy.inspect(saved_port.get()).unwrap(),
        SystemProxyState::Ours {
            port: saved_port.get()
        },
        "the OS proxy must keep routing through the live helper"
    );

    let pending =
        serde_json::from_slice(&std::fs::read(dirs.root.join("app-update-session.json")).unwrap())
            .unwrap();
    helper_srv.state.lock().await.core_pid = Some(pid + 1);
    assert!(!old_rt.confirm_update_owner_for_quit(Some(&pending)).await);
    helper_srv.state.lock().await.core_pid = Some(pid);
    assert!(old_rt.confirm_update_owner_for_quit(Some(&pending)).await);

    let persisted = crate::load_settings_with_env(&dirs, false, None);
    assert_eq!(persisted.last_session_sysproxy_enabled, Some(true));
    assert_eq!(persisted.last_session_tun_enabled, Some(true));
    assert_eq!(
        persisted.last_session_outbound_mode,
        Some(OutboundMode::Global)
    );
    assert_eq!(persisted.mixed_port, saved_port);

    let delayed_socket = tmp.path().join("delayed.sock");
    if delay_control {
        std::fs::rename(&helper_srv.api_sock, &delayed_socket).unwrap();
    }
    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
    let (ev_tx, ev_rx_new) = mpsc::sync_channel::<BackendEvent>(256);
    let new_actor = tokio::spawn(run_backend_with_deps_and_hosts(
        BackendDeps {
            dirs: dirs.clone(),
            settings: persisted,
            allow_auto_app_update: false,
            sysproxy: Arc::clone(&os_proxy),
            helper: helper_srv.bridge(),
            keychain: Arc::new(meowoo_platform::InMemoryCredentialStore::default()),
            intervals: BackendIntervals::PRODUCTION,
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        dirs.root.join("system-hosts.isolated"),
        true,
        None,
        cmd_rx,
        ev_tx,
        Arc::new(Mutex::new(None)),
    ));

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut active_port = None;
    let mut proxy_state = SystemProxyState::Off;
    let mut tun_state = TunStatus::Off;
    let mut ui_mode = None;
    let mut core_running = false;
    let mut waiting_seen = false;
    let mut settled = false;
    let mut toasts = Vec::new();
    while tokio::time::Instant::now() < deadline {
        while let Ok(ev) = ev_rx_new.try_recv() {
            match ev {
                BackendEvent::UpdateRestore(UpdateRestore::Idle) => settled = true,
                BackendEvent::UpdateRestore(UpdateRestore::Reconnecting) => {
                    assert!(delay_control);
                    waiting_seen = true;
                    std::fs::rename(&delayed_socket, &helper_srv.api_sock).unwrap();
                }
                BackendEvent::UpdateRestore(UpdateRestore::WaitingForPort) => {
                    panic!("a slow control socket is not a port conflict")
                }
                BackendEvent::CoreStatus(CoreStatus::Starting { .. })
                | BackendEvent::SystemProxy(SystemProxyState::Off)
                | BackendEvent::Tun(TunStatus::Off) => {
                    panic!("live handoff must not publish a stopped or starting session")
                }
                BackendEvent::ActivePort(p) => active_port = Some(p),
                BackendEvent::SystemProxy(st) => proxy_state = st,
                BackendEvent::Tun(t) => tun_state = t,
                BackendEvent::Config(cfg) => ui_mode = Some(OutboundMode::parse_lenient(&cfg.mode)),
                BackendEvent::CoreStatus(CoreStatus::Running {
                    pid: active_pid,
                    started_at_unix,
                    ..
                }) => {
                    assert_eq!(active_pid, Some(pid));
                    assert_eq!(started_at_unix, original_start);
                    core_running = true;
                }
                BackendEvent::Toast(t) => toasts.push(t),
                _ => {}
            }
        }
        if settled
            && core_running
            && active_port == Some(saved_port)
            && matches!(proxy_state, SystemProxyState::Ours { port } if port == saved_port.get())
            && tun_state == TunStatus::Running
            && ui_mode == Some(OutboundMode::Global)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    assert_eq!(waiting_seen, delay_control);
    assert!(settled && core_running);
    assert!(!has_pending_app_handoff(&dirs));
    assert!(helper_srv.applied_calls.lock().unwrap().is_empty());
    assert_eq!(active_port, Some(saved_port));
    assert!(
        !toasts.iter().any(|t| t.title.contains("已被占用")),
        "restarted instance must not emit port-occupied toast: {toasts:?}"
    );
    assert_eq!(
        proxy_state,
        SystemProxyState::Ours {
            port: saved_port.get()
        }
    );
    assert_eq!(tun_state, TunStatus::Running);
    assert_eq!(ui_mode, Some(OutboundMode::Global));
    assert_eq!(helper_srv.state.lock().await.mode, "global");
    assert_eq!(helper_srv.stop_calls.load(Ordering::Acquire), 0);
    assert_eq!(helper_srv.state.lock().await.core_pid, Some(pid));

    cmd_tx
        .send(UiCommand::SetMode(OutboundMode::Direct))
        .expect("set direct mode");
    let mode_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < mode_deadline {
        if crate::load_settings_with_env(&dirs, false, None).last_session_outbound_mode
            == Some(OutboundMode::Direct)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(
        crate::load_settings_with_env(&dirs, false, None).last_session_outbound_mode,
        Some(OutboundMode::Direct)
    );
    cmd_tx.send(UiCommand::Quit).expect("quit");
    tokio::time::timeout(Duration::from_secs(10), new_actor)
        .await
        .expect("new actor shutdown timeout")
        .expect("new actor panic");
    assert!(is_loopback_port_free(saved_port.get()));
    assert_eq!(
        os_proxy.inspect(saved_port.get()).unwrap(),
        SystemProxyState::Off
    );
    assert_eq!(helper_srv.stop_calls.load(Ordering::Acquire), 1);

    let (cmd_tx3, cmd_rx3) = mpsc::sync_channel::<UiCommand>(32);
    let (ev_tx3, ev_rx3) = mpsc::sync_channel::<BackendEvent>(256);
    let third_actor = tokio::spawn(run_backend_with_deps(
        BackendDeps {
            dirs: dirs.clone(),
            settings: crate::load_settings_with_env(&dirs, false, None),
            allow_auto_app_update: false,
            sysproxy: Arc::clone(&os_proxy),
            helper: helper_srv.bridge(),
            keychain: Arc::new(meowoo_platform::InMemoryCredentialStore::default()),
            intervals: BackendIntervals::PRODUCTION,
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        cmd_rx3,
        ev_tx3,
        Arc::new(Mutex::new(None)),
    ));
    let d3 = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut mode3 = None;
    let mut running3 = false;
    while tokio::time::Instant::now() < d3 {
        while let Ok(ev) = ev_rx3.try_recv() {
            match ev {
                BackendEvent::Config(cfg) => mode3 = Some(OutboundMode::parse_lenient(&cfg.mode)),
                BackendEvent::CoreStatus(CoreStatus::Running { .. }) => running3 = true,
                _ => {}
            }
        }
        if running3 && mode3 == Some(OutboundMode::Direct) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(mode3, Some(OutboundMode::Direct));
    assert_eq!(helper_srv.state.lock().await.mode, "direct");
    cmd_tx3.send(UiCommand::Quit).expect("quit third");
    tokio::time::timeout(Duration::from_secs(10), third_actor)
        .await
        .expect("third actor shutdown timeout")
        .expect("third actor panic");

    helper_srv.shutdown().await;
}

#[cfg(unix)]
#[test]
#[ignore = "internal cross-process sentinel child for stale meow.pid port holding test"]
fn stale_port_holder_sentinel_child() {
    let port: u16 = std::env::var("MEOWOO_TEST_HOLD_PORT")
        .expect("MEOWOO_TEST_HOLD_PORT")
        .parse()
        .expect("valid port");
    let _listener = std::net::TcpListener::bind(("127.0.0.1", port)).expect("bind held port");
    std::thread::sleep(Duration::from_secs(30));
}

#[cfg(unix)]
#[tokio::test]
async fn cold_start_reaps_own_stale_meow_pid_before_port_pick_without_fallback_or_warning() {
    use std::os::unix::fs::PermissionsExt as _;

    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().join("app"));
    dirs.ensure_layout().expect("layout");
    let saved_port = pick_free_port();

    let fake_meow = tmp.path().join("meow");
    let current_exe = std::env::current_exe().expect("current test exe");
    std::fs::write(
        &fake_meow,
        format!(
            "#!/bin/sh\ntrap 'kill \"$child\" 2>/dev/null; exit 0' TERM INT\n\"{}\" --exact backend::tests::stale_port_holder_sentinel_child --ignored >/dev/null 2>&1 &\nchild=$!\nwait \"$child\"\n",
            current_exe.display()
        ),
    )
    .expect("write fake meow wrapper");
    std::fs::set_permissions(&fake_meow, std::fs::Permissions::from_mode(0o755))
        .expect("chmod fake meow");

    let mut stale_child = std::process::Command::new(&fake_meow)
        .arg("-d")
        .arg(&dirs.home_dir)
        .arg("-f")
        .arg(&dirs.config_yaml)
        .env("MEOWOO_TEST_HOLD_PORT", saved_port.get().to_string())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn stale meow");
    std::fs::write(&dirs.pid_file, stale_child.id().to_string()).expect("write stale meow.pid");

    let bind_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while is_loopback_port_free(saved_port.get()) && tokio::time::Instant::now() < bind_deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        !is_loopback_port_free(saved_port.get()),
        "stale own meow must hold saved_port before cold start"
    );

    let helper_srv = RestartMockHelper::start(tmp.path()).await;
    let os_proxy = Arc::new(SystemProxyService::new(
        meowoo_platform::InMemorySystemProxy::new(),
    ));
    let settings = AppSettings {
        mixed_port: saved_port,
        last_session_sysproxy_enabled: Some(true),
        last_session_tun_enabled: Some(true),
        last_session_outbound_mode: Some(OutboundMode::Global),
        ..AppSettings::default()
    };
    save_settings(&dirs, &settings).unwrap();

    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
    let actor = tokio::spawn(run_backend_with_deps(
        BackendDeps {
            dirs: dirs.clone(),
            settings,
            allow_auto_app_update: false,
            sysproxy: Arc::clone(&os_proxy),
            helper: helper_srv.bridge(),
            keychain: Arc::new(meowoo_platform::InMemoryCredentialStore::default()),
            intervals: BackendIntervals::PRODUCTION,
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        cmd_rx,
        ev_tx,
        Arc::new(Mutex::new(None)),
    ));

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut active_port = None;
    let mut proxy_state = SystemProxyState::Off;
    let mut tun_state = TunStatus::Off;
    let mut ui_mode = None;
    let mut running = false;
    let mut toasts = Vec::new();
    while tokio::time::Instant::now() < deadline {
        while let Ok(ev) = ev_rx.try_recv() {
            match ev {
                BackendEvent::ActivePort(p) => active_port = Some(p),
                BackendEvent::SystemProxy(st) => proxy_state = st,
                BackendEvent::Tun(t) => tun_state = t,
                BackendEvent::Config(cfg) => ui_mode = Some(OutboundMode::parse_lenient(&cfg.mode)),
                BackendEvent::CoreStatus(CoreStatus::Running { .. }) => running = true,
                BackendEvent::Toast(t) => toasts.push(t),
                _ => {}
            }
        }
        if running
            && active_port == Some(saved_port)
            && matches!(proxy_state, SystemProxyState::Ours { port } if port == saved_port.get())
            && tun_state == TunStatus::Running
            && ui_mode == Some(OutboundMode::Global)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let _ = stale_child.wait();
    assert_eq!(
        active_port,
        Some(saved_port),
        "cold start must reap own stale meow.pid and reclaim saved_port"
    );
    assert!(
        !dirs.pid_file.exists(),
        "stale meow.pid must be removed after reaping"
    );
    assert!(
        !toasts.iter().any(|t| t.title.contains("已被占用")),
        "reaping own stale meow.pid must emit zero port-occupied warnings: {toasts:?}"
    );
    assert_eq!(
        proxy_state,
        SystemProxyState::Ours {
            port: saved_port.get()
        }
    );
    assert_eq!(tun_state, TunStatus::Running);
    assert_eq!(ui_mode, Some(OutboundMode::Global));
    assert_eq!(helper_srv.state.lock().await.mode, "global");

    let mut unrelated = std::process::Command::new("/bin/sleep")
        .arg("30")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn unrelated sleep");
    std::fs::write(&dirs.pid_file, unrelated.id().to_string()).expect("write unrelated pid");
    reap_stale_pid(&dirs).await;
    assert!(
        matches!(unrelated.try_wait(), Ok(None)),
        "reap_stale_pid must NEVER kill an unrelated process"
    );
    let _ = unrelated.kill();
    let _ = unrelated.wait();

    cmd_tx.send(UiCommand::Quit).expect("quit");
    tokio::time::timeout(Duration::from_secs(10), actor)
        .await
        .expect("actor shutdown timeout")
        .expect("actor panic");
    helper_srv.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn cold_start_tun_recovery_uses_two_phase_hot_switch_and_retries_transient_tun_apply_failed()
{
    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().join("app"));
    dirs.ensure_layout().expect("layout");
    let saved_port = pick_free_port();

    let helper_srv = RestartMockHelper::start(tmp.path()).await;
    helper_srv
        .fail_tun_apply_remaining
        .store(2, Ordering::Release);

    let os_proxy = Arc::new(SystemProxyService::new(
        meowoo_platform::InMemorySystemProxy::new(),
    ));
    let settings = AppSettings {
        mixed_port: saved_port,
        last_session_sysproxy_enabled: Some(true),
        last_session_tun_enabled: Some(true),
        last_session_outbound_mode: Some(OutboundMode::Direct),
        ..AppSettings::default()
    };
    save_settings(&dirs, &settings).unwrap();

    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
    let actor = tokio::spawn(run_backend_with_deps(
        BackendDeps {
            dirs: dirs.clone(),
            settings,
            allow_auto_app_update: false,
            sysproxy: Arc::clone(&os_proxy),
            helper: helper_srv.bridge(),
            keychain: Arc::new(meowoo_platform::InMemoryCredentialStore::default()),
            intervals: BackendIntervals::PRODUCTION,
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        cmd_rx,
        ev_tx,
        Arc::new(Mutex::new(None)),
    ));

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut active_port = None;
    let mut proxy_state = SystemProxyState::Off;
    let mut tun_state = TunStatus::Off;
    let mut ui_mode = None;
    let mut running = false;
    let mut toasts = Vec::new();
    while tokio::time::Instant::now() < deadline {
        while let Ok(ev) = ev_rx.try_recv() {
            match ev {
                BackendEvent::ActivePort(p) => active_port = Some(p),
                BackendEvent::SystemProxy(st) => proxy_state = st,
                BackendEvent::Tun(t) => tun_state = t,
                BackendEvent::Config(cfg) => ui_mode = Some(OutboundMode::parse_lenient(&cfg.mode)),
                BackendEvent::CoreStatus(CoreStatus::Running { .. }) => running = true,
                BackendEvent::Toast(t) => toasts.push(t),
                _ => {}
            }
        }
        if running
            && active_port == Some(saved_port)
            && matches!(proxy_state, SystemProxyState::Ours { port } if port == saved_port.get())
            && tun_state == TunStatus::Running
            && ui_mode == Some(OutboundMode::Direct)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    assert_eq!(active_port, Some(saved_port));
    assert_eq!(tun_state, TunStatus::Running);
    assert_eq!(
        proxy_state,
        SystemProxyState::Ours {
            port: saved_port.get()
        }
    );
    assert_eq!(ui_mode, Some(OutboundMode::Direct));
    assert_eq!(helper_srv.state.lock().await.mode, "direct");
    assert_eq!(
        *helper_srv.applied_calls.lock().unwrap(),
        vec![
            (saved_port.get(), "direct".to_string(), false),
            (saved_port.get(), "direct".to_string(), true),
            (saved_port.get(), "direct".to_string(), true),
            (saved_port.get(), "direct".to_string(), true),
        ],
        "cold start must run two-phase TUN off -> hot-switch TUN on with backoff retries"
    );
    assert!(
        !toasts
            .iter()
            .any(|t| t.title.contains("已被占用") || t.title.contains("恢复 TUN 模式失败")),
        "recovered cold start must emit zero conflict or TUN failure toasts: {toasts:?}"
    );

    cmd_tx.send(UiCommand::Quit).expect("quit");
    tokio::time::timeout(Duration::from_secs(10), actor)
        .await
        .expect("actor shutdown timeout")
        .expect("actor panic");
    helper_srv.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn legacy_settings_defaults_to_rule_startup_inherits_state_and_preserves_sysproxy_on_transient_failure()
 {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().join("app"));
    dirs.ensure_layout().expect("layout");
    let saved_port = pick_free_port();

    std::fs::write(
        &dirs.settings_json,
        format!(r#"{{"theme":"dark","mixed_port":{}}}"#, saved_port.get()),
    )
    .expect("write legacy settings.json");
    let legacy_loaded = crate::load_settings_with_env(&dirs, false, None);
    assert_eq!(legacy_loaded.last_session_outbound_mode, None);
    assert_eq!(legacy_loaded.effective_outbound_mode(), OutboundMode::Rule);
    assert_eq!(legacy_loaded.last_session_tun_enabled, None);
    assert_eq!(legacy_loaded.last_session_sysproxy_enabled, None);

    let helper_srv = RestartMockHelper::start(tmp.path()).await;
    helper_srv
        .seed_running_core(saved_port, OutboundMode::Rule, true)
        .await;
    let os_proxy = Arc::new(SystemProxyService::new(
        meowoo_platform::InMemorySystemProxy::new(),
    ));
    os_proxy
        .force_takeover(saved_port.get())
        .expect("seed inherited OS proxy");

    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
    let actor = tokio::spawn(run_backend_with_deps(
        BackendDeps {
            dirs: dirs.clone(),
            settings: legacy_loaded,
            allow_auto_app_update: false,
            sysproxy: Arc::clone(&os_proxy),
            helper: helper_srv.bridge(),
            keychain: Arc::new(meowoo_platform::InMemoryCredentialStore::default()),
            intervals: BackendIntervals::PRODUCTION,
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        cmd_rx,
        ev_tx,
        Arc::new(Mutex::new(None)),
    ));

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut active_port = None;
    let mut ui_mode = None;
    let mut running = false;
    while tokio::time::Instant::now() < deadline {
        while let Ok(ev) = ev_rx.try_recv() {
            match ev {
                BackendEvent::ActivePort(p) => active_port = Some(p),
                BackendEvent::Config(cfg) => ui_mode = Some(OutboundMode::parse_lenient(&cfg.mode)),
                BackendEvent::CoreStatus(CoreStatus::Running { .. }) => running = true,
                _ => {}
            }
        }
        if running && active_port == Some(saved_port) && ui_mode == Some(OutboundMode::Rule) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    assert_eq!(active_port, Some(saved_port));
    assert_eq!(ui_mode, Some(OutboundMode::Rule));
    assert_eq!(helper_srv.state.lock().await.mode, "rule");

    let persisted_after_inherit = crate::load_settings_with_env(&dirs, false, None);
    assert_eq!(
        persisted_after_inherit.last_session_tun_enabled,
        Some(true),
        "startup-inherited active TUN must be persisted to settings.json"
    );
    assert_eq!(
        persisted_after_inherit.last_session_sysproxy_enabled,
        Some(true),
        "startup-inherited active system proxy must be persisted to settings.json"
    );

    cmd_tx.send(UiCommand::Quit).expect("quit");
    tokio::time::timeout(Duration::from_secs(10), actor)
        .await
        .expect("actor shutdown timeout")
        .expect("actor panic");
    helper_srv.shutdown().await;

    let fail_dirs = AppDirs::from_root(tmp.path().join("sysproxy-fail"));
    fail_dirs.ensure_layout().expect("layout");
    let mut fail_settings = AppSettings {
        mixed_port: saved_port,
        last_session_sysproxy_enabled: Some(true),
        ..AppSettings::default()
    };
    save_settings(&fail_dirs, &fail_settings).unwrap();

    struct TransientFailProxy {
        inner: meowoo_platform::InMemorySystemProxy,
        fail_writes: Arc<std::sync::atomic::AtomicBool>,
    }
    impl SystemProxyBackend for TransientFailProxy {
        fn current(&self) -> Result<OsProxySnapshot, SystemProxyError> {
            self.inner.current()
        }
        fn set(&self, host: &str, port: u16, bypass: &[&str]) -> Result<(), SystemProxyError> {
            if self.fail_writes.load(Ordering::Acquire) {
                return Err(SystemProxyError::Command(
                    "transient networksetup failure".into(),
                ));
            }
            self.inner.set(host, port, bypass)
        }
        fn clear(&self, port: u16) -> Result<(), SystemProxyError> {
            if self.fail_writes.load(Ordering::Acquire) {
                return Err(SystemProxyError::Command(
                    "transient networksetup failure".into(),
                ));
            }
            self.inner.clear(port)
        }
        fn is_loopback_endpoint_alive(&self, host: &str, port: u16) -> bool {
            self.inner.is_loopback_endpoint_alive(host, port)
        }
    }

    let fail_writes = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let failing_svc = Arc::new(SystemProxyService::new(TransientFailProxy {
        inner: meowoo_platform::InMemorySystemProxy::new(),
        fail_writes: Arc::clone(&fail_writes),
    }));
    let mut coord = SysproxyCoordinator::new(failing_svc, SystemProxyState::Off);
    coord.restore_when_ready = true;
    let (emit, _ev) = test_emitter();
    let mut machine = CoreMachine::new();
    let _ = step_supervision_running(&mut machine, "0.30.5".into(), Some(1), false);
    coord
        .reconcile_core(&machine.status, saved_port.get(), &emit)
        .await;
    let done = coord
        .done_rx
        .recv()
        .await
        .expect("startup auto-restore completion");
    coord.finish_task(done, &mut fail_settings, &fail_dirs, &emit);

    assert_eq!(
        fail_settings.last_session_sysproxy_enabled,
        Some(true),
        "transient startup sysproxy restore failure must not clear in-memory expectation"
    );
    assert_eq!(
        crate::load_settings_with_env(&fail_dirs, false, None).last_session_sysproxy_enabled,
        Some(true),
        "transient startup sysproxy restore failure must not overwrite settings.json with false"
    );
    assert!(
        coord.desired_enabled_for_persistence(),
        "ApplyAndRestart persistence must still preserve true after transient startup failure"
    );

    fail_writes.store(false, Ordering::Release);
    let intended = coord.toggle_for_core(true, saved_port.get(), &emit);
    persist_session_proxy_expectation_value(&mut fail_settings, intended, &fail_dirs, &emit);
    let done2 = coord.done_rx.recv().await.expect("explicit toggle done");
    coord.finish_task(done2, &mut fail_settings, &fail_dirs, &emit);
    assert_eq!(
        crate::load_settings_with_env(&fail_dirs, false, None).last_session_sysproxy_enabled,
        Some(true)
    );
    let intended_off = coord.toggle_for_core(true, saved_port.get(), &emit);
    assert!(!intended_off);
    persist_session_proxy_expectation_value(&mut fail_settings, intended_off, &fail_dirs, &emit);
    let done3 = coord.done_rx.recv().await.expect("explicit disable done");
    coord.finish_task(done3, &mut fail_settings, &fail_dirs, &emit);
    assert_eq!(
        crate::load_settings_with_env(&fail_dirs, false, None).last_session_sysproxy_enabled,
        Some(false)
    );
    assert!(!coord.desired_enabled_for_persistence());
}

#[tokio::test]
async fn backend_sysproxy_bypass_hot_update_and_system_hosts_sync_preserve_rules_alignment() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().to_path_buf());
    dirs.ensure_layout().expect("ensure layout");
    let store = CoreStore::new(dirs.clone(), None);
    if store.resolve_binary().is_err() {
        eprintln!("skipping backend bypass & /etc/hosts live test: no meow binary installed");
        return;
    }

    let hosts_path = tmp.path().join("etc-hosts.test");
    std::fs::write(
        &hosts_path,
        "127.0.0.1 localhost\n0.0.0.0 ad.blackhole.test\n127.0.0.1 api.dev.test\n",
    )
    .expect("write initial hosts");

    let sub_yaml = r#"
dns:
  enable: true
  use-hosts: false
  use-system-hosts: false
  nameserver:
    - https://223.5.5.5/dns-query
hosts:
  "api.dev.test": 198.51.100.99
  "*.dev.test": 198.51.100.88
proxies: []
rules:
  - DOMAIN-SUFFIX,alpha.test,节点选择
  - DOMAIN-SUFFIX,beta.test,DIRECT
  - MATCH,节点选择
"#;
    std::fs::write(dirs.profile_path("sub-1"), sub_yaml).expect("write profile");

    let port = pick_free_port();
    let settings = AppSettings {
        mixed_port: port,
        active_subscription_id: Some("sub-1".into()),
        subscriptions: vec![SubscriptionMeta {
            id: "sub-1".into(),
            name: "测试订阅".into(),
            kind: SubscriptionKind::LocalFile,
            source_label: "sub-1.yaml".into(),
            has_local_source: false,
            node_count: 0,
            ..SubscriptionMeta::default()
        }],
        ..AppSettings::default()
    };
    save_settings(&dirs, &settings).expect("save initial settings");

    let sysproxy = Arc::new(SystemProxyService::new(
        meowoo_platform::InMemorySystemProxy::new(),
    ));
    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(64);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
    let waker: SharedWaker = Arc::new(Mutex::new(None));
    let shutdown = CancellationToken::new();

    let actor = tokio::spawn(run_backend_with_deps_and_hosts(
        BackendDeps {
            dirs: dirs.clone(),
            settings,
            allow_auto_app_update: false,
            sysproxy: Arc::clone(&sysproxy),
            helper: isolated_helper(),
            keychain: Arc::new(meowoo_platform::InMemoryCredentialStore::default()),
            intervals: BackendIntervals {
                system_hosts_poll: Duration::from_millis(60),
                ..BackendIntervals::PRODUCTION
            },
            on_before_app_update_handoff: None,
            shutdown: shutdown.clone(),
        },
        hosts_path.clone(),
        false,
        None,
        cmd_rx,
        ev_tx,
        waker,
    ));

    // Wait for core Running.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(12);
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
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(running, "backend core did not reach Running");

    // 1. Toggle system proxy ON -> InMemorySystemProxy must merge defaults + api.dev.test,
    //    while settings.system_proxy_bypass stays unpolluted.
    cmd_tx
        .send(UiCommand::ToggleSystemProxy)
        .expect("send ToggleSystemProxy");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut proxy_on = false;
    while tokio::time::Instant::now() < deadline {
        while let Ok(ev) = ev_rx.try_recv() {
            if matches!(ev, BackendEvent::SystemProxy(SystemProxyState::Ours { .. })) {
                proxy_on = true;
            }
        }
        if proxy_on {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(proxy_on, "system proxy did not turn on");
    let applied_initial = sysproxy.backend().bypass_domains();
    assert!(applied_initial.iter().any(|d| d == "127.0.0.1"));
    assert!(
        applied_initial.iter().any(|d| d == "api.dev.test"),
        "expected /etc/hosts domain merged into effective bypass: {applied_initial:?}"
    );
    assert!(!applied_initial.iter().any(|d| d == "ad.blackhole.test"));
    let loaded_settings = crate::load_settings_with_env(&dirs, false, None);
    assert!(
        !loaded_settings
            .system_proxy_bypass
            .iter()
            .any(|d| d == "api.dev.test"),
        "user-editable system_proxy_bypass must not be polluted by /etc/hosts"
    );

    // 2. Reject invalid CLI-flag bypass entry without mutating settings or OS bypass.
    cmd_tx
        .send(UiCommand::SetSystemProxyBypass(vec!["-setwebproxy".into()]))
        .expect("send invalid bypass");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let mut saw_invalid_toast = false;
    while tokio::time::Instant::now() < deadline {
        while let Ok(ev) = ev_rx.try_recv() {
            if matches!(
                ev,
                BackendEvent::Toast(ref t)
                    if t.level == ToastLevel::Error && t.title.contains("绕过列表")
            ) {
                saw_invalid_toast = true;
            }
        }
        if saw_invalid_toast {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        saw_invalid_toast,
        "invalid bypass entry must emit error toast"
    );
    assert_eq!(sysproxy.backend().bypass_domains(), applied_initial);

    // 3. Hot-update custom user bypass -> persisted and merged with /etc/hosts live.
    cmd_tx
        .send(UiCommand::SetSystemProxyBypass(vec![
            "127.0.0.1".into(),
            "corp.local".into(),
        ]))
        .expect("send valid custom bypass");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        if sysproxy.backend().bypass_domains() == vec!["127.0.0.1", "corp.local", "api.dev.test"] {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        sysproxy.backend().bypass_domains(),
        vec!["127.0.0.1", "corp.local", "api.dev.test"]
    );
    let saved_custom = crate::load_settings_with_env(&dirs, false, None);
    assert_eq!(
        saved_custom.system_proxy_bypass,
        vec!["127.0.0.1", "corp.local"]
    );

    let revision = make_core_client(&dirs, ensure_secret_file(&dirs).unwrap())
        .rules()
        .await
        .unwrap()
        .edit_revision(Some("sub-1"));
    // 4. Toggle & Reorder a user rule with /etc/hosts prefix present (index 0 is api.dev.test,
    //    index 1 is alpha.test, index 2 is beta.test, index 3 is MATCH).
    cmd_tx
        .send(UiCommand::ToggleRule {
            revision,
            index: 1,
            disabled: true,
        })
        .expect("toggle alpha.test");
    let revision = wait_edited_revision(&ev_rx, Some("sub-1"), |rules| {
        rules.get(1).is_some_and(|r| r.extra.disabled)
    })
    .await;
    cmd_tx
        .send(UiCommand::ReorderRule {
            revision,
            from: 2,
            to: 1,
        })
        .expect("move beta.test above alpha.test");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        let on_disk = crate::load_settings_with_env(&dirs, false, None);
        if on_disk
            .active_rule_overlay()
            .is_some_and(|ov| !ov.disabled_rules.is_empty() && !ov.moves.is_empty())
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let overlay_saved = crate::load_settings_with_env(&dirs, false, None);
    let ov = overlay_saved
        .active_rule_overlay()
        .expect("overlay persisted");
    assert_eq!(
        ov.disabled_rules,
        vec![meowoo_model::RuleRef::new(
            "DOMAIN-SUFFIX,alpha.test,节点选择",
            0
        )]
    );

    // 5. Modify hosts file on disk (changing len + mtime) -> auto-sync updates config.yaml,
    //    live /rules (keeping alpha.test disabled at shifted index!), and sysproxy bypass!
    std::fs::write(
        &hosts_path,
        "127.0.0.1 localhost\n127.0.0.1 api.dev.test\n10.0.0.7 db.dev.test\n",
    )
    .expect("update hosts file");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    while tokio::time::Instant::now() < deadline {
        if sysproxy.backend().bypass_domains()
            == vec!["127.0.0.1", "corp.local", "api.dev.test", "db.dev.test"]
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert_eq!(
        sysproxy.backend().bypass_domains(),
        vec!["127.0.0.1", "corp.local", "api.dev.test", "db.dev.test"],
        "periodic /etc/hosts watcher must sync effective bypass automatically"
    );
    let runtime_yaml = std::fs::read_to_string(&dirs.config_yaml).expect("read config.yaml");
    assert!(
        runtime_yaml.contains("DOMAIN,db.dev.test,DIRECT"),
        "updated /etc/hosts domain must be injected into runtime config.yaml:\n{runtime_yaml}"
    );
    let secret = ensure_secret_file(&dirs).expect("secret");
    let client = make_core_client(&dirs, secret);
    let live_rules = client.rules().await.expect("live rules after hosts sync");
    assert_eq!(live_rules.rules.len(), 5);
    assert_eq!(live_rules.rules[0].payload, "api.dev.test");
    assert_eq!(live_rules.rules[1].payload, "db.dev.test");
    assert_eq!(live_rules.rules[2].payload, "beta.test");
    assert!(!live_rules.rules[2].extra.disabled);
    assert_eq!(live_rules.rules[3].payload, "alpha.test");
    assert!(
        live_rules.rules[3].extra.disabled,
        "disabled user rule alpha.test must stay disabled at its shifted index after /etc/hosts hot sync"
    );

    // 6. Cleanly clear user bypass -> user list is empty, /etc/hosts domains stay in effective bypass.
    cmd_tx
        .send(UiCommand::SetSystemProxyBypass(Vec::new()))
        .expect("send empty bypass");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        if sysproxy.backend().bypass_domains() == vec!["api.dev.test", "db.dev.test"] {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        sysproxy.backend().bypass_domains(),
        vec!["api.dev.test", "db.dev.test"]
    );
    assert!(
        crate::load_settings_with_env(&dirs, false, None)
            .system_proxy_bypass
            .is_empty()
    );

    cmd_tx.send(UiCommand::Quit).expect("send Quit");
    tokio::time::timeout(Duration::from_secs(10), actor)
        .await
        .expect("backend shutdown timeout")
        .expect("backend join");
}

#[tokio::test]
async fn backend_rules_lock_system_hosts_prefix_against_reorder_and_toggle() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().to_path_buf());
    let store = CoreStore::new(dirs.clone(), None);
    if store.resolve_binary().is_err() {
        eprintln!("skipping system-hosts rule lock live test: no meow binary installed");
        return;
    }
    dirs.ensure_layout().expect("layout");

    let hosts_path = tmp.path().join("etc-hosts");
    std::fs::write(
        &hosts_path,
        "127.0.0.1 localhost\n127.0.0.1 api.dev.test\n10.0.0.9 db.dev.test\n",
    )
    .expect("write hosts");

    let sub_id = "sub-lock-test";
    let profile_yaml = r#"proxies:
  - name: "Mock Direct"
    type: direct
proxy-groups:
  - name: "节点选择"
    type: select
    proxies:
      - Mock Direct
      - DIRECT
rules:
  - DOMAIN-SUFFIX,alpha.test,节点选择
  - DOMAIN-SUFFIX,beta.test,DIRECT
  - MATCH,节点选择
"#;
    std::fs::write(dirs.profile_path(sub_id), profile_yaml).expect("write profile");

    let port = pick_free_port();
    let settings = AppSettings {
        mixed_port: port,
        subscriptions: vec![SubscriptionMeta {
            id: sub_id.into(),
            name: "Lock Test".into(),
            kind: SubscriptionKind::LocalFile,
            source_label: "lock.yaml".into(),
            has_local_source: false,
            node_count: 1,
            ..SubscriptionMeta::default()
        }],
        active_subscription_id: Some(sub_id.into()),
        ..AppSettings::default()
    };
    save_settings(&dirs, &settings).expect("save settings");

    let sysproxy = Arc::new(SystemProxyService::new(
        meowoo_platform::InMemorySystemProxy::new(),
    ));
    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(64);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
    let actor = tokio::spawn(run_backend_with_deps_and_hosts(
        BackendDeps {
            dirs: dirs.clone(),
            settings,
            allow_auto_app_update: false,
            sysproxy,
            helper: isolated_helper(),
            keychain: Arc::new(meowoo_platform::InMemoryCredentialStore::default()),
            intervals: BackendIntervals {
                system_hosts_poll: Duration::from_millis(60),
                ..BackendIntervals::PRODUCTION
            },
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        hosts_path,
        false,
        None,
        cmd_rx,
        ev_tx,
        Arc::new(Mutex::new(None)),
    ));

    // Wait for core running + SystemHostsRuleCount(2).
    let mut saw_hosts_count = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut running = false;
    while tokio::time::Instant::now() < deadline && !(running && saw_hosts_count == Some(2)) {
        for ev in drain_events(&ev_rx) {
            match ev {
                BackendEvent::CoreStatus(CoreStatus::Running { .. }) => running = true,
                BackendEvent::SystemHostsRuleCount(n) => saw_hosts_count = Some(n),
                _ => {}
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(running, "meow core did not reach Running");
    assert_eq!(saw_hosts_count, Some(2));

    let secret = ensure_secret_file(&dirs).expect("secret");
    let client = make_core_client(&dirs, secret);

    let revision = client.rules().await.unwrap().edit_revision(Some(sub_id));
    // 1. Attempting to disable or cross `/etc/hosts` prefix rules must be rejected without
    //    mutating live meow or corrupting RuleOverlay.
    cmd_tx
        .send(UiCommand::ToggleRule {
            revision,
            index: 0,
            disabled: true,
        })
        .unwrap();
    cmd_tx
        .send(UiCommand::ReorderRule {
            revision,
            from: 2,
            to: 1,
        })
        .unwrap();
    cmd_tx
        .send(UiCommand::ReorderRule {
            revision,
            from: 0,
            to: 1,
        })
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut info_toasts = 0usize;
    while tokio::time::Instant::now() < deadline && info_toasts < 3 {
        for ev in drain_events(&ev_rx) {
            if matches!(ev, BackendEvent::Toast(ref t) if t.level == ToastLevel::Info && t.title.contains("/etc/hosts"))
            {
                info_toasts += 1;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        info_toasts, 3,
        "all 3 prefix-touching operations must be rejected with Info toast"
    );

    let live_after_reject = client.rules().await.expect("live rules");
    let payloads: Vec<&str> = live_after_reject
        .rules
        .iter()
        .map(|r| r.payload.as_str())
        .collect();
    assert_eq!(
        payloads,
        vec!["api.dev.test", "db.dev.test", "alpha.test", "beta.test", ""],
        "live rules must remain untouched after rejecting prefix mutations"
    );
    assert!(
        !live_after_reject.rules[0].extra.disabled,
        "/etc/hosts prefix rule must remain enabled in live meow"
    );
    assert!(
        crate::load_settings_with_env(&dirs, false, None)
            .active_rule_overlay()
            .is_none(),
        "rejected prefix mutations must not write RuleOverlay"
    );

    // 2. Valid managed-rule reorder (beta 3 -> 2) and disable (beta at 2) stay consistent across
    //    live meow, RuleOverlay, and config.yaml.
    cmd_tx
        .send(UiCommand::ReorderRule {
            revision,
            from: 3,
            to: 2,
        })
        .unwrap();
    let revision = wait_edited_revision(&ev_rx, Some(sub_id), |rules| {
        rules.get(2).is_some_and(|r| r.payload == "beta.test")
    })
    .await;
    cmd_tx
        .send(UiCommand::ToggleRule {
            revision,
            index: 2,
            disabled: true,
        })
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        let on_disk = crate::load_settings_with_env(&dirs, false, None);
        if on_disk
            .active_rule_overlay()
            .is_some_and(|ov| !ov.moves.is_empty() && !ov.disabled_rules.is_empty())
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let live_after_valid = client.rules().await.expect("live rules after valid ops");
    let payloads_after: Vec<(&str, bool)> = live_after_valid
        .rules
        .iter()
        .map(|r| (r.payload.as_str(), r.extra.disabled))
        .collect();
    assert_eq!(
        payloads_after,
        vec![
            ("api.dev.test", false),
            ("db.dev.test", false),
            ("beta.test", true),
            ("alpha.test", false),
            ("", false),
        ]
    );
    let saved_settings = crate::load_settings_with_env(&dirs, false, None);
    let resolved = resolve_runtime_rules_with_system_hosts(
        Some(profile_yaml),
        saved_settings.active_rule_overlay(),
        &meowoo_model::parse_system_hosts(
            "127.0.0.1 localhost\n127.0.0.1 api.dev.test\n10.0.0.9 db.dev.test\n",
        ),
    )
    .expect("resolve rules");
    assert_eq!(
        resolved.raw_rules(),
        vec![
            "DOMAIN,api.dev.test,DIRECT",
            "DOMAIN,db.dev.test,DIRECT",
            "DOMAIN-SUFFIX,beta.test,DIRECT",
            "DOMAIN-SUFFIX,alpha.test,节点选择",
            "MATCH,节点选择",
        ],
        "persisted RuleOverlay must match live meow order identically"
    );

    cmd_tx.send(UiCommand::Quit).expect("send Quit");
    tokio::time::timeout(Duration::from_secs(10), actor)
        .await
        .expect("shutdown timeout")
        .expect("actor join");
}

#[tokio::test]
async fn sysproxy_coordinator_bypass_retry_blocked_enable_port_change_and_origin_preservation() {
    struct ConfigurableMockSysproxy {
        state: Mutex<OsProxySnapshot>,
        bypass: Mutex<Vec<String>>,
        fail_bypass: AtomicBool,
        fail_enable: AtomicBool,
        delay: Duration,
    }

    impl ConfigurableMockSysproxy {
        fn new(snap: OsProxySnapshot, delay: Duration) -> Self {
            Self {
                state: Mutex::new(snap),
                bypass: Mutex::new(Vec::new()),
                fail_bypass: AtomicBool::new(false),
                fail_enable: AtomicBool::new(false),
                delay,
            }
        }
    }

    impl SystemProxyBackend for ConfigurableMockSysproxy {
        fn current(&self) -> Result<OsProxySnapshot, SystemProxyError> {
            Ok(self.state.lock().unwrap().clone())
        }

        fn is_loopback_endpoint_alive(&self, _host: &str, _port: u16) -> bool {
            true
        }

        fn set(&self, host: &str, port: u16, bypass: &[&str]) -> Result<(), SystemProxyError> {
            if !self.delay.is_zero() {
                std::thread::sleep(self.delay);
            }
            if self.fail_enable.load(Ordering::SeqCst) {
                return Err(SystemProxyError::Command("simulated enable failure".into()));
            }
            let mut snap = self.state.lock().unwrap();
            let ep = ProxyEndpoint {
                enabled: true,
                host: host.into(),
                port,
            };
            snap.http = ep.clone();
            snap.https = ep.clone();
            snap.socks = ep;
            snap.auto_config = false;
            *self.bypass.lock().unwrap() = bypass.iter().map(|s| (*s).to_string()).collect();
            Ok(())
        }

        fn clear(&self, _our_port: u16) -> Result<(), SystemProxyError> {
            *self.state.lock().unwrap() = OsProxySnapshot::default();
            self.bypass.lock().unwrap().clear();
            Ok(())
        }

        fn update_owned(
            &self,
            old_port: u16,
            new_port: Option<u16>,
            new_bypass: Option<&[&str]>,
        ) -> Result<SystemProxyState, SystemProxyError> {
            if !self.delay.is_zero() {
                std::thread::sleep(self.delay);
            }
            if new_port == Some(old_port)
                && new_bypass.is_some()
                && self.fail_bypass.load(Ordering::SeqCst)
            {
                return Err(SystemProxyError::Command("simulated bypass failure".into()));
            }
            let mut snap = self.state.lock().unwrap();
            let target_port = new_port.unwrap_or(old_port);
            if snap.http.enabled && snap.http.port == old_port {
                snap.http.port = target_port;
                snap.https.port = target_port;
                snap.socks.port = target_port;
                if let Some(b) = new_bypass {
                    *self.bypass.lock().unwrap() = b.iter().map(|s| (*s).to_string()).collect();
                }
                return Ok(SystemProxyState::Ours { port: target_port });
            }
            Ok(SystemProxyState::Off)
        }
    }

    // 1. Failed UpdateBypass must NOT poison applied_bypass; retrying identical bypass must dispatch
    //    to OS and succeed once recovered; duplicate call after success short-circuits cleanly.
    let (emit, ev_rx) = test_emitter();
    let mock = ConfigurableMockSysproxy::new(OsProxySnapshot::default(), Duration::ZERO);
    let svc = Arc::new(SystemProxyService::new(mock));
    let mut coord = SysproxyCoordinator::new(Arc::clone(&svc), SystemProxyState::Off)
        .with_effective_bypass(vec!["127.0.0.1".into()]);
    coord.request_toggle(17890);
    drive_coord_until_idle(&mut coord, &emit).await;
    let _ = drain_events(&ev_rx);
    assert_eq!(
        svc.backend().bypass.lock().unwrap().as_slice(),
        ["127.0.0.1"]
    );

    svc.backend().fail_bypass.store(true, Ordering::SeqCst);
    assert!(coord.update_effective_bypass(
        vec!["127.0.0.1".into(), "corp.local".into()],
        17890,
        UpdateBypassOrigin::User,
    ));
    drive_coord_until_idle(&mut coord, &emit).await;
    let events = drain_events(&ev_rx);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, BackendEvent::Toast(t) if t.level == ToastLevel::Error))
    );
    assert_eq!(
        svc.backend().bypass.lock().unwrap().as_slice(),
        ["127.0.0.1"]
    );

    // Retry the exact same bypass after OS recovers -> MUST return true and apply!
    svc.backend().fail_bypass.store(false, Ordering::SeqCst);
    assert!(
        coord.update_effective_bypass(
            vec!["127.0.0.1".into(), "corp.local".into()],
            17890,
            UpdateBypassOrigin::User,
        ),
        "retrying same bypass after failed OS write must NOT short-circuit"
    );
    drive_coord_until_idle(&mut coord, &emit).await;
    let events = drain_events(&ev_rx);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, BackendEvent::Toast(t) if t.level == ToastLevel::Success))
    );
    assert_eq!(
        svc.backend().bypass.lock().unwrap().as_slice(),
        ["127.0.0.1", "corp.local"]
    );
    // Now that OS confirmed it, identical update cleanly returns false.
    assert!(!coord.update_effective_bypass(
        vec!["127.0.0.1".into(), "corp.local".into()],
        17890,
        UpdateBypassOrigin::User,
    ));

    // 2. blocked_enable_with_pending_bypass settles AutoRestore failure AND User Conflict persistence.
    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().to_path_buf());
    dirs.ensure_layout().expect("layout");
    let mut settings = AppSettings {
        last_session_sysproxy_enabled: Some(true),
        ..AppSettings::default()
    };
    save_settings(&dirs, &settings).expect("save");

    // 2a. AutoRestore fails while UpdateBypass is pending -> auto_restore_failed must be true.
    let mock_ar =
        ConfigurableMockSysproxy::new(OsProxySnapshot::default(), Duration::from_millis(40));
    mock_ar.fail_enable.store(true, Ordering::SeqCst);
    let svc_ar = Arc::new(SystemProxyService::new(mock_ar));
    let mut coord_ar = SysproxyCoordinator::new(svc_ar, SystemProxyState::Off);
    coord_ar.restore_when_ready = true;
    coord_ar
        .reconcile_core(
            &CoreStatus::Running {
                pid: Some(1),
                version: "0.30.0".into(),
                started_at_unix: 1,
                under_helper: false,
            },
            17890,
            &emit,
        )
        .await;
    assert!(coord_ar.update_effective_bypass(
        vec!["new.dev.test".into()],
        17890,
        UpdateBypassOrigin::SystemHostsSync,
    ));
    let done = coord_ar.done_rx.recv().await.expect("auto-restore done");
    coord_ar.finish_task(done, &mut settings, &dirs, &emit);
    assert!(
        coord_ar.desired_enabled_for_persistence(),
        "AutoRestore failure with cancelled pending UpdateBypass must preserve desired_enabled_for_persistence"
    );
    assert_eq!(
        crate::load_settings_with_env(&dirs, false, None).last_session_sysproxy_enabled,
        Some(true)
    );

    // 2b. User Enable hits Conflict while UpdateBypass is pending -> disk persists Some(false).
    let conflict_snap = OsProxySnapshot {
        http: ProxyEndpoint {
            enabled: true,
            host: "127.0.0.1".into(),
            port: 7897,
        },
        ..OsProxySnapshot::default()
    };
    let mock_conflict = ConfigurableMockSysproxy::new(conflict_snap, Duration::from_millis(40));
    let svc_conflict = Arc::new(SystemProxyService::new(mock_conflict));
    let mut coord_conflict = SysproxyCoordinator::new(
        svc_conflict,
        SystemProxyState::OtherApp {
            endpoint: "127.0.0.1:7897".into(),
        },
    );
    coord_conflict.request_toggle(17890);
    assert!(coord_conflict.update_effective_bypass(
        vec!["new.dev.test".into()],
        17890,
        UpdateBypassOrigin::SystemHostsSync,
    ));
    let done = coord_conflict.done_rx.recv().await.expect("conflict done");
    coord_conflict.finish_task(done, &mut settings, &dirs, &emit);
    assert_eq!(
        crate::load_settings_with_env(&dirs, false, None).last_session_sysproxy_enabled,
        Some(false),
        "User Enable Conflict with cancelled pending UpdateBypass must persist Some(false) to disk"
    );

    // 3. settle_for_port_change applies latest effective_bypass even when known_state.is_ours()
    //    and pending was Enable.
    let mock_port =
        ConfigurableMockSysproxy::new(OsProxySnapshot::default(), Duration::from_millis(40));
    let svc_port = Arc::new(SystemProxyService::new(mock_port));
    let mut coord_port = SysproxyCoordinator::new(Arc::clone(&svc_port), SystemProxyState::Off)
        .with_effective_bypass(vec!["old.test".into()]);
    coord_port.request_toggle(17890);
    // Double toggle while Enable(old.test) is in-flight so pending becomes Enable.
    coord_port.request_toggle(17890);
    coord_port.request_toggle(17890);
    assert!(coord_port.update_effective_bypass(
        vec!["new.test".into()],
        17890,
        UpdateBypassOrigin::User,
    ));
    assert!(coord_port.settle_for_port_change(17890, 17891, &emit).await);
    assert_eq!(
        svc_port.backend().bypass.lock().unwrap().as_slice(),
        ["new.test"],
        "settle_for_port_change must not drop pending Enable bypass when already Ours"
    );

    // 4. SystemHostsSync superseding an in-flight UpdateBypass(User) must preserve User toast.
    let (emit2, ev_rx2) = test_emitter();
    let mock_origin =
        ConfigurableMockSysproxy::new(OsProxySnapshot::default(), Duration::from_millis(40));
    let svc_origin = Arc::new(SystemProxyService::new(mock_origin));
    let mut coord_origin = SysproxyCoordinator::new(Arc::clone(&svc_origin), SystemProxyState::Off)
        .with_effective_bypass(vec!["127.0.0.1".into()]);
    coord_origin.request_toggle(17890);
    drive_coord_until_idle(&mut coord_origin, &emit2).await;
    let _ = drain_events(&ev_rx2);

    svc_origin
        .backend()
        .fail_bypass
        .store(true, Ordering::SeqCst);
    assert!(coord_origin.update_effective_bypass(
        vec!["127.0.0.1".into(), "user.test".into()],
        17890,
        UpdateBypassOrigin::User,
    ));
    // Background /etc/hosts sync arrives while User UpdateBypass is in-flight.
    assert!(coord_origin.update_effective_bypass(
        vec!["127.0.0.1".into(), "user.test".into(), "hosts.test".into()],
        17890,
        UpdateBypassOrigin::SystemHostsSync,
    ));
    drive_coord_until_idle(&mut coord_origin, &emit2).await;
    let events2 = drain_events(&ev_rx2);
    assert!(
        events2
            .iter()
            .any(|e| matches!(e, BackendEvent::Toast(t) if t.level == ToastLevel::Error)),
        "SystemHostsSync superseding in-flight User UpdateBypass must still emit User error toast: {events2:?}"
    );
}

#[tokio::test]
async fn backend_system_hosts_sync_retries_after_transient_failure_and_reload_failure_does_not_split_sysproxy()
 {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().to_path_buf());
    let store = CoreStore::new(dirs.clone(), None);
    if store.resolve_binary().is_err() {
        eprintln!("skipping system-hosts recovery live test: no meow binary installed");
        return;
    }
    dirs.ensure_layout().expect("layout");

    let hosts_path = tmp.path().join("etc-hosts");
    std::fs::write(&hosts_path, "127.0.0.1 initial.dev.test\n").expect("write hosts");

    let sub_id = "sub-hosts-recovery";
    let local_source = tmp.path().join("source.yaml");
    let valid_yaml = r#"proxies:
  - name: "Mock Direct"
    type: direct
proxy-groups:
  - name: "节点选择"
    type: select
    proxies:
      - Mock Direct
      - DIRECT
rules:
  - MATCH,节点选择
"#;
    std::fs::write(&local_source, valid_yaml).expect("write source");
    std::fs::write(dirs.profile_path(sub_id), valid_yaml).expect("write profile");
    write_local_profile_source(&dirs, sub_id, &local_source).expect("link local source");

    let port = pick_free_port();
    let sub = SubscriptionMeta {
        id: sub_id.into(),
        name: "Recovery Local".into(),
        kind: SubscriptionKind::LocalFile,
        source_label: "source.yaml".into(),
        has_local_source: true,
        node_count: 1,
        ..SubscriptionMeta::default()
    };
    let settings = AppSettings {
        mixed_port: port,
        system_proxy_bypass: vec!["127.0.0.1".into()],
        subscriptions: vec![sub],
        active_subscription_id: Some(sub_id.into()),
        ..AppSettings::default()
    };
    save_settings(&dirs, &settings).expect("save settings");

    let sysproxy = Arc::new(SystemProxyService::new(
        meowoo_platform::InMemorySystemProxy::new(),
    ));
    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(64);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
    let actor = tokio::spawn(run_backend_with_deps_and_hosts(
        BackendDeps {
            dirs: dirs.clone(),
            settings,
            allow_auto_app_update: false,
            sysproxy: Arc::clone(&sysproxy),
            helper: isolated_helper(),
            keychain: Arc::new(meowoo_platform::InMemoryCredentialStore::default()),
            intervals: BackendIntervals {
                system_hosts_poll: Duration::from_millis(60),
                ..BackendIntervals::PRODUCTION
            },
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        hosts_path.clone(),
        false,
        None,
        cmd_rx,
        ev_tx,
        Arc::new(Mutex::new(None)),
    ));

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut running = false;
    while tokio::time::Instant::now() < deadline && !running {
        for ev in drain_events(&ev_rx) {
            if matches!(ev, BackendEvent::CoreStatus(CoreStatus::Running { .. })) {
                running = true;
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(running, "meow core did not reach Running");

    cmd_tx.send(UiCommand::ToggleSystemProxy).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        if sysproxy.backend().bypass_domains() == vec!["127.0.0.1", "initial.dev.test"] {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        sysproxy.backend().bypass_domains(),
        vec!["127.0.0.1", "initial.dev.test"]
    );

    // 1. Break local source file, update /etc/hosts, and trigger ReloadConfig:
    //    ReloadConfig must fail cleanly, roll back system_hosts + fingerprint, and NOT split
    //    sysproxy bypass ahead of meow core!
    std::fs::remove_file(&local_source).expect("remove source");
    // Corrupt stored profile briefly too so the periodic poll also hits a transient failure.
    std::fs::write(dirs.profile_path(sub_id), "not: [valid: yaml").expect("corrupt profile");
    std::fs::write(
        &hosts_path,
        "127.0.0.1 initial.dev.test\n10.0.0.55 retry.dev.test\n",
    )
    .expect("update hosts");
    cmd_tx.send(UiCommand::ReloadConfig).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut saw_reload_err = false;
    while tokio::time::Instant::now() < deadline && !saw_reload_err {
        for ev in drain_events(&ev_rx) {
            if matches!(ev, BackendEvent::Toast(t) if t.level == ToastLevel::Error) {
                saw_reload_err = true;
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        saw_reload_err,
        "ReloadConfig with missing source must emit Error toast"
    );
    // Allow at least 2 FAST_TEST system-hosts poll ticks (200ms each) while profile is broken.
    tokio::time::sleep(Duration::from_millis(450)).await;
    assert_eq!(
        sysproxy.backend().bypass_domains(),
        vec!["127.0.0.1", "initial.dev.test"],
        "failed ReloadConfig and failed hosts hot-apply must NOT split sysproxy bypass from core"
    );

    // 2. Restore profile WITHOUT modifying /etc/hosts again: because fingerprint was NOT poisoned
    //    on transient failure, the periodic watcher must retry and apply `retry.dev.test`!
    std::fs::write(dirs.profile_path(sub_id), valid_yaml).expect("restore profile");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    while tokio::time::Instant::now() < deadline {
        if sysproxy.backend().bypass_domains()
            == vec!["127.0.0.1", "initial.dev.test", "retry.dev.test"]
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert_eq!(
        sysproxy.backend().bypass_domains(),
        vec!["127.0.0.1", "initial.dev.test", "retry.dev.test"],
        "system_hosts watcher must retry after transient failure without touching /etc/hosts again"
    );
    let runtime_yaml = std::fs::read_to_string(&dirs.config_yaml).expect("read config.yaml");
    assert!(
        runtime_yaml.contains("DOMAIN,retry.dev.test,DIRECT"),
        "retried /etc/hosts domain must land in config.yaml:\n{runtime_yaml}"
    );

    cmd_tx.send(UiCommand::Quit).expect("send Quit");
    tokio::time::timeout(Duration::from_secs(10), actor)
        .await
        .expect("shutdown timeout")
        .expect("actor join");
}

#[cfg(unix)]
#[tokio::test]
async fn core_upgrade_and_cold_start_reconcile_alpha_version_and_sync_up_to_date_status() {
    use meowoo_helper_proto::{
        HelperRequest, HelperResponse, HelperStatus, PROTOCOL_VERSION, decode_request,
        encode_response,
    };
    use meowoo_model::{CompatibilityStatus, CoreUpdateInfo};
    use std::os::unix::fs::PermissionsExt as _;
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};

    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().join("app"));
    dirs.ensure_layout().expect("layout");
    let store = CoreStore::new(dirs.clone(), None);

    let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind dummy mixed port");
    let mixed_port = Port::try_new(proxy_listener.local_addr().unwrap().port()).unwrap();

    // Mimic meow-rs Alpha where GET /version omits `-alpha+d0ab7e4`.
    let ctrl_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock control server");
    let ctrl_addr = ctrl_listener.local_addr().unwrap();
    let srv_port = mixed_port.get();
    let ctrl_server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = ctrl_listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let Ok(n) = stream.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let body = if first_line.starts_with("GET /version") {
                    r#"{"version":"v0.31.3","meta":true}"#.to_string()
                } else if first_line.starts_with("GET /configs") {
                    format!(
                        r#"{{"mixed-port":{srv_port},"allow-lan":false,"mode":"rule","log-level":"info"}}"#
                    )
                } else {
                    "{}".to_string()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

    let alpha_full = "0.31.3-alpha+d0ab7e4";
    let alpha_parsed: CoreVersion = alpha_full.parse().unwrap();
    let alpha_script = format!(
        "#!/bin/sh\nif [ \"$1\" = \"-v\" ]; then echo 'Meow Meta {alpha_full}'; exit 0; fi\nif [ \"$1\" = \"-t\" ]; then exit 0; fi\nexec /bin/sleep 30\n"
    );
    let (archive, alpha_sha) =
        tar_gz_binary(tmp.path(), "Prerelease-Alpha", alpha_script.as_bytes());
    let staged_bin = store
        .stage_verified_archive("Prerelease-Alpha", "meow.tar.gz", &archive, &alpha_sha)
        .expect("stage rolling alpha");

    let (emit, ev_rx) = test_emitter();
    let (internal_tx, mut internal_rx) = async_mpsc::channel(8);
    let settings = AppSettings {
        mixed_port,
        update_channel: UpdateChannel::Alpha,
        ..AppSettings::default()
    };
    let mut machine = CoreMachine::new();
    let _ = step_supervision_running(&mut machine, "0.30.0".into(), Some(100), false);
    let _ = machine.step(CoreEvent::UpgradeRequested {
        target_version: "Prerelease-Alpha".into(),
    });
    let mut rt = BackendRuntime {
        dirs: dirs.clone(),
        store: store.clone(),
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
        settings: settings.clone(),
        active_port: mixed_port,
        mode: OutboundMode::Rule,
        machine,
        managed_core: None,
        pending_under_helper: false,
        pending_core_version: None,
        helper: isolated_helper(),
        client: Some(CoreClient::new(ControlEndpoint::Tcp(ctrl_addr), None)),
        streams: StreamSupervisor::new(),
        accounting: TrafficAccountingRuntime::load(dirs.traffic_ledger_json.clone(), unix_now()),
        delay_test: None,
        backoff_deadline: None,
        internal_tx,
        app_updater: AppUpdateRuntime::new(&dirs, false, false, &emit),
        core_updates: CoreUpdateJobs::default(),
        subscriptions: SubscriptionJobs::default(),
        rule_provider_refresh: None,
        shutdown: CancellationToken::new(),
        emit,
    };

    let mut app = meowoo_model::AppState::default();
    app.apply_event(BackendEvent::Settings(Box::new(settings.clone())));
    app.apply_event(BackendEvent::CoreStatus(rt.machine.status.clone()));
    let _ = drain_events(&ev_rx);

    rt.internal_tx
        .send(CoreEvent::UpgradeStageChanged(UpgradeStage::Validating))
        .await
        .expect("enqueue queued pre-swap stage before upgrade flow");

    rt.run_upgrade_flow(core_update::PreparedCore {
        channel: UpdateChannel::Alpha,
        version: "Prerelease-Alpha".into(),
        actual_version: alpha_parsed.clone(),
        sha: alpha_sha.clone(),
        binary: staged_bin.clone(),
    })
    .await;

    let mut saw_validating = false;
    let mut saw_succeeded = false;
    while let Ok(ev) = internal_rx.try_recv() {
        match &ev {
            CoreEvent::UpgradeStageChanged(UpgradeStage::Validating) => saw_validating = true,
            CoreEvent::UpgradeSucceeded {
                version,
                under_helper: false,
                ..
            } if version == alpha_full => saw_succeeded = true,
            _ => {}
        }
        rt.handle_core_event(ev).await;
    }
    assert!(saw_validating, "expected queued Validating stage event");
    assert!(saw_succeeded, "expected reconciled UpgradeSucceeded event");

    let ui_events = drain_events(&ev_rx);
    let mut saw_success_toast = false;
    let mut last_stage = UpgradeStage::Downloading;
    for ev in ui_events {
        if let BackendEvent::CoreUpgradeStage(stage)
        | BackendEvent::CoreStatus(CoreStatus::Upgrading { stage, .. }) = &ev
        {
            assert!(
                *stage >= last_stage,
                "late progress after {last_stage:?}: {stage:?}"
            );
            last_stage = *stage;
        }
        if let BackendEvent::Toast(t) = &ev
            && t.level == ToastLevel::Success
            && t.title.contains(alpha_full)
        {
            saw_success_toast = true;
        }
        app.apply_event(ev);
    }
    assert!(
        saw_success_toast,
        "success toast must include reconciled version"
    );
    assert_eq!(app.core_version_display(), alpha_full);
    assert_eq!(
        app.core_update,
        Some(CoreUpdateInfo {
            latest_version: alpha_full.to_string(),
            channel: UpdateChannel::Alpha,
            compatibility: CompatibilityStatus::UnverifiedHigher,
            is_newer: false,
        }),
        "queued UpgradeStageChanged(Validating) must not wipe post-upgrade CoreUpdateChecked in AppState"
    );

    assert_eq!(
        core_update::resolve_active_core_sha256(&store, alpha_full, true).await,
        Some(alpha_sha.clone())
    );
    assert_eq!(
        core_update::resolve_active_core_sha256_with_env_override(
            &store,
            alpha_full,
            false,
            Some(Path::new("/override/meow"))
        )
        .await,
        None
    );
    assert_eq!(
        core_update::resolve_active_core_sha256_with_env_override(&store, alpha_full, false, None)
            .await,
        Some(alpha_sha.clone())
    );
    assert_eq!(
        core_update::resolve_active_core_sha256_with_env_override(
            &store,
            alpha_full,
            true,
            Some(Path::new("/override/meow"))
        )
        .await,
        Some(alpha_sha.clone())
    );
    assert_eq!(
        core_update::resolve_active_core_sha256(&store, "0.31.3", true).await,
        None
    );
    assert_eq!(
        core_update::resolve_active_core_sha256(&store, "0.31.3-alpha+fffffff", true).await,
        None
    );

    assert_eq!(
        supervisor::reconcile_helper_status_version(&store, Some("v0.31.3"), "0.30.0").await,
        alpha_full
    );
    assert_eq!(
        supervisor::reconcile_helper_status_version(&store, Some("v0.30.0"), "0.30.0").await,
        "v0.30.0"
    );

    let spawn_meta = rt
        .prepare_and_spawn_core(&settings)
        .await
        .expect("user-mode prepare_and_spawn_core");
    assert_eq!(
        spawn_meta,
        supervisor::SpawnedCoreMeta {
            under_helper: false,
            binary_version: Some(alpha_parsed.clone()),
        }
    );
    rt.pending_under_helper = spawn_meta.under_helper;
    rt.pending_core_version = spawn_meta.binary_version;
    rt.client = Some(CoreClient::new(ControlEndpoint::Tcp(ctrl_addr), None));
    rt.execute_effects(vec![CoreEffect::StartHealthCheck]).await;
    let hc_ev = tokio::time::timeout(Duration::from_secs(3), internal_rx.recv())
        .await
        .expect("health check timeout")
        .expect("health check event");
    assert!(
        matches!(
            &hc_ev,
            CoreEvent::HealthCheckPassed { version, .. } if version == alpha_full
        ),
        "cold start health check must reconcile to {alpha_full}, got {hc_ev:?}"
    );

    let helper_sock = tmp.path().join("alpha-sync-helper.sock");
    let helper_listener = tokio::net::UnixListener::bind(&helper_sock).expect("bind mock helper");
    let helper_api_sock = tmp.path().join("alpha-sync-api.sock");
    let helper_api_listener =
        tokio::net::UnixListener::bind(&helper_api_sock).expect("bind mock helper api sock");
    let helper_api_server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = helper_api_listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let Ok(n) = stream.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let body = if buf[..n].starts_with(b"GET /configs") {
                    format!(r#"{{"mixed-port":{srv_port},"mode":"rule","log-level":"info"}}"#)
                } else {
                    r#"{"version":"v0.31.3","meta":true}"#.to_owned()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });
    let helper_server = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = helper_listener.accept().await else {
                break;
            };
            let api_str = helper_api_sock.to_string_lossy().into_owned();
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                let mut reader = BufReader::new(r);
                let mut line = String::new();
                while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                    let resp = match decode_request(line.as_bytes()) {
                        Ok(
                            HelperRequest::Ping
                            | HelperRequest::Status
                            | HelperRequest::RollbackCore,
                        ) => HelperResponse::Ok {
                            status: HelperStatus {
                                protocol_version: PROTOCOL_VERSION,
                                core_running: true,
                                core_version: Some("v0.31.3".into()),
                                core_pid: Some(5151),
                                tun_enabled: false,
                                restart_count: 0,
                                gave_up: false,
                                control_socket_path: Some(api_str.clone()),
                            },
                        },
                        Ok(HelperRequest::ApplyCore { tun_enabled, .. }) => HelperResponse::Ok {
                            status: HelperStatus {
                                protocol_version: PROTOCOL_VERSION,
                                core_running: true,
                                core_version: Some(alpha_full.into()),
                                core_pid: Some(5151),
                                tun_enabled,
                                restart_count: 0,
                                gave_up: false,
                                control_socket_path: Some(api_str.clone()),
                            },
                        },
                        _ => HelperResponse::Error {
                            code: "unsupported".into(),
                            message: "unsupported".into(),
                        },
                    };
                    let bytes = encode_response(&resp).unwrap();
                    let _ = w.write_all(&bytes).await;
                    line.clear();
                }
            });
        }
    });

    struct NoopHelperInstaller;
    impl HelperServiceInstaller for NoopHelperInstaller {
        fn install(&self, _req: &HelperInstallRequest) -> Result<(), HelperInstallError> {
            Ok(())
        }
        fn uninstall(&self, _log_file: Option<&Path>) -> Result<(), HelperInstallError> {
            Ok(())
        }
    }

    let helper_bin = tmp.path().join("meowoo-helper");
    std::fs::write(&helper_bin, b"stub").unwrap();
    std::fs::set_permissions(&helper_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut helper_rt = BackendRuntime {
        dirs: dirs.clone(),
        store: store.clone(),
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
        settings: settings.clone(),
        active_port: mixed_port,
        mode: OutboundMode::Rule,
        machine: CoreMachine::new(),
        managed_core: None,
        pending_under_helper: false,
        pending_core_version: None,
        helper: {
            let mut h = HelperBridge::new(
                HelperEndpointPolicy::IsolatedOverride(helper_sock.clone()),
                Arc::new(NoopHelperInstaller),
                true,
            );
            h.service_state = HelperServiceState::Installed;
            h
        },
        client: Some(CoreClient::new(ControlEndpoint::Tcp(ctrl_addr), None)),
        streams: StreamSupervisor::new(),
        accounting: TrafficAccountingRuntime::load(dirs.traffic_ledger_json.clone(), unix_now()),
        delay_test: None,
        backoff_deadline: None,
        internal_tx: rt.internal_tx.clone(),
        app_updater: AppUpdateRuntime::new(&dirs, false, false, &rt.emit),
        core_updates: CoreUpdateJobs::default(),
        subscriptions: SubscriptionJobs::default(),
        rule_provider_refresh: None,
        shutdown: CancellationToken::new(),
        emit: Arc::clone(&rt.emit),
    };
    let _ = step_supervision_running(&mut helper_rt.machine, "0.30.0".into(), Some(100), true);
    let _ = helper_rt.machine.step(CoreEvent::UpgradeRequested {
        target_version: "Prerelease-Alpha".into(),
    });
    let mut helper_app = meowoo_model::AppState::default();
    helper_app.apply_event(BackendEvent::Settings(Box::new(settings.clone())));
    helper_app.apply_event(BackendEvent::CoreStatus(helper_rt.machine.status.clone()));
    let _ = drain_events(&ev_rx);

    helper_rt
        .internal_tx
        .send(CoreEvent::UpgradeStageChanged(UpgradeStage::Validating))
        .await
        .expect("enqueue queued pre-swap stage before helper sync");

    helper_rt
        .sync_verified_core_to_helper(
            &settings,
            HelperCoreSyncRequest {
                channel: UpdateChannel::Alpha,
                version: "Prerelease-Alpha".into(),
                actual_version: alpha_parsed.clone(),
                expected_sha: alpha_sha.clone(),
                staged_bin: staged_bin.clone(),
                runtime_yaml: meowoo_core_manager::build_runtime_config(
                    &settings,
                    helper_rt.mode,
                    helper_rt.helper.tun_desired,
                    None,
                )
                .unwrap(),
                profile: None,
                source_helper_binary: helper_bin,
                socket_path: helper_sock,
                allow_uid: 501,
            },
        )
        .await;

    let mut saw_helper_validating = false;
    let mut saw_helper_succeeded = false;
    while let Ok(ev) = internal_rx.try_recv() {
        match &ev {
            CoreEvent::UpgradeStageChanged(UpgradeStage::Validating) => {
                saw_helper_validating = true
            }
            CoreEvent::UpgradeSucceeded {
                version,
                pid: Some(5151),
                under_helper: true,
                ..
            } if version == alpha_full => saw_helper_succeeded = true,
            _ => {}
        }
        helper_rt.handle_core_event(ev).await;
    }
    assert!(
        saw_helper_validating,
        "expected queued Validating stage event for helper upgrade"
    );
    assert!(
        saw_helper_succeeded,
        "helper-mode upgrade must reconcile stripped v0.31.3 to {alpha_full}"
    );
    for ev in drain_events(&ev_rx) {
        helper_app.apply_event(ev);
    }
    assert_eq!(helper_app.core_version_display(), alpha_full);
    assert_eq!(
        helper_app.core_update,
        Some(CoreUpdateInfo {
            latest_version: alpha_full.to_string(),
            channel: UpdateChannel::Alpha,
            compatibility: CompatibilityStatus::UnverifiedHigher,
            is_newer: false,
        }),
        "queued UpgradeStageChanged(Validating) must not wipe helper post-upgrade CoreUpdateChecked in AppState"
    );

    helper_rt
        .execute_effects(vec![CoreEffect::SpawnPreviousCore])
        .await;
    let rb_ev = tokio::time::timeout(Duration::from_secs(3), internal_rx.recv())
        .await
        .expect("rollback timeout")
        .expect("rollback event");
    assert!(
        matches!(
            &rb_ev,
            CoreEvent::RollbackSucceeded {
                version,
                under_helper: true,
                ..
            } if version == alpha_full
        ),
        "rollback must reconcile stripped v0.31.3 to {alpha_full}, got {rb_ev:?}"
    );

    let _ = rt.machine.step(CoreEvent::UpgradeRequested {
        target_version: "Prerelease-Alpha".into(),
    });
    rt.core_updates.pending_upgrade_channel = Some(UpdateChannel::Alpha);
    rt.settings.update_channel = UpdateChannel::Stable;
    let _ = drain_events(&ev_rx);
    rt.handle_core_event(CoreEvent::UpgradeSucceeded {
        version: alpha_full.into(),
        pid: Some(6161),
        started_at_unix: unix_now(),
        under_helper: false,
    })
    .await;
    let switched_events = drain_events(&ev_rx);
    assert!(
        !switched_events
            .iter()
            .any(|e| matches!(e, BackendEvent::CoreUpdateChecked(_))),
        "switching update channel before UpgradeSucceeded must not emit stale Alpha CoreUpdateChecked: {switched_events:?}"
    );
    assert_eq!(rt.core_updates.pending_upgrade_channel, None);

    rt.core_updates.pending_upgrade_channel = Some(UpdateChannel::Stable);
    rt.handle_command(UiCommand::SetUpdateChannel(UpdateChannel::Alpha))
        .await;
    assert_eq!(rt.core_updates.pending_upgrade_channel, None);

    rt.shutdown.cancel();
    helper_rt.shutdown.cancel();
    if let Some(mut core) = rt.managed_core.take() {
        core.stop_gracefully().await;
    }
    helper_api_server.abort();
    helper_server.abort();
    ctrl_server.abort();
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
    let (tx, cmds) = mpsc::sync_channel(16);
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
        tx.send(UiCommand::SetDialerProxy {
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
    tx.send(update(Some("Transit"))).unwrap();
    wait_for_front(&rx, "Transit").await;
    let saved = || {
        serde_json::from_slice::<AppSettings>(&std::fs::read(&dirs.settings_json).unwrap()).unwrap()
    };
    assert_eq!(saved().dialer_overrides["demo"]["Exit"], "Transit");
    assert_eq!(
        std::fs::read_to_string(dirs.profile_path("demo")).unwrap(),
        profile
    );
    tx.send(UiCommand::TestChainDelay {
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
    tx.send(update(None)).unwrap();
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
    assert!(saved().dialer_overrides.is_empty());
    tx.send(UiCommand::Quit).unwrap();
    tokio::time::timeout(Duration::from_secs(6), actor)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn failed_privacy_write_keeps_resident_private_until_explicit_exit() {
    let tmp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(tmp.path().into());
    dirs.ensure_layout().unwrap();
    std::fs::create_dir_all(&dirs.settings_json).unwrap();
    let (emit, events) = test_emitter();
    let mut rt = isolated_runtime(&dirs, &AppSettings::default(), &Default::default(), &emit);
    rt.handle_command(UiCommand::SetPrivacyMode(true)).await;
    assert!(drain_events(&events).iter().any(|ev| matches!(
        ev,
        BackendEvent::PrivacyMode {
            enabled: true,
            persisted: false
        }
    )));
    rt.handle_command(UiCommand::SaveSettings(AppSettings::default()))
        .await;
    assert!(rt.settings.privacy_mode);
    std::fs::remove_dir(&dirs.settings_json).unwrap();
    rt.handle_command(UiCommand::SetPrivacyMode(false)).await;
    assert!(!rt.settings.privacy_mode);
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
