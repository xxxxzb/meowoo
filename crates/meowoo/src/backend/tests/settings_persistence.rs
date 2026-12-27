use super::*;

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

#[test]
fn settings_json_session_expectations_roundtrip_migrate_and_stay_omitted_by_default() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().to_path_buf());
    dirs.ensure_layout().expect("layout");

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
    *settings.usage_estimate_mut(Some("sub-1")) = StatsUsageConfig {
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
    };

    let serialized = serde_json::to_string_pretty(&settings).expect("serialize AppSettings");
    let roundtripped: AppSettings =
        serde_json::from_str(&serialized).expect("deserialize AppSettings");
    assert_eq!(roundtripped, settings);
    assert_eq!(roundtripped.dns_upstream, "https://1.1.1.1/dns-query");
    assert_eq!(
        roundtripped
            .usage_estimate("sub-1")
            .and_then(|c| c.quota_bytes),
        Some(200 * 1024 * 1024 * 1024)
    );
    assert_eq!(
        roundtripped.usage_estimate("sub-1").map(|c| c.reset_day),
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
    assert_eq!(migrated.subscription_states, settings.subscription_states);
    assert_eq!(migrated.theme, settings.theme);
    assert_eq!(
        migrated.auto_check_app_update,
        settings.auto_check_app_update
    );
    assert_eq!(migrated.update_channel, settings.update_channel);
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
    rt.handle_command(UiCommand::SetTheme(meowoo_model::ThemePreference::Light))
        .await;
    assert!(rt.settings.privacy_mode);
    std::fs::remove_dir(&dirs.settings_json).unwrap();
    rt.handle_command(UiCommand::SetPrivacyMode(false)).await;
    assert!(!rt.settings.privacy_mode);
}
