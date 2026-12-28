use super::*;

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
    let (cmd_tx, cmd_rx) = async_mpsc::channel::<UiCommand>(64);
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
        .try_send(UiCommand::AddLocalProfile {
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

    cmd_tx
        .try_send(UiCommand::SetIpv6(true))
        .expect("SetIpv6 true");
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
        .try_send(UiCommand::SetDnsStrategy(DnsConfigStrategy::Override))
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
        .try_send(UiCommand::SetDnsStrategy(DnsConfigStrategy::Subscription))
        .expect("send failing SetDnsStrategy");
    cmd_tx
        .try_send(UiCommand::SetIpv6(false))
        .expect("send failing SetIpv6");
    cmd_tx
        .try_send(UiCommand::SetDnsMode(meowoo_model::DnsMode::RedirHost))
        .expect("send failing SetDnsMode");
    cmd_tx
        .try_send(UiCommand::SetDnsUpstream(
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
        .try_send(UiCommand::SetLogLevel(LogLevel::Warning))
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

    cmd_tx.try_send(UiCommand::Quit).expect("quit");
    tokio::time::timeout(Duration::from_secs(6), actor)
        .await
        .expect("shutdown timeout")
        .expect("actor panic");
}
