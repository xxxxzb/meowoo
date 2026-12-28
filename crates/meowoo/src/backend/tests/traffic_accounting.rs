use super::*;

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
            .sample_interval(&client, rt.mode, &rt.settings, now, ACCOUNTING_RPC_TIMEOUT)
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
                .sample_interval(&client, rt.mode, &rt.settings, now, ACCOUNTING_RPC_TIMEOUT)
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
            .sample_interval(&client, rt.mode, &rt.settings, now, ACCOUNTING_RPC_TIMEOUT)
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
        rt.settings
            .usage_estimate("local")
            .unwrap()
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
        rt.settings
            .usage_estimate("local")
            .unwrap()
            .fired_alerts_by_cycle[&cycle],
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
        (
            usage_save("backup", &window.usage_estimate_for(Some("backup"))),
            None,
        ),
        (calibrate(184), Some((ToastLevel::Warning, "90%"))),
        (
            usage_save("backup", &window.usage_estimate_for(Some("backup"))),
            None,
        ),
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
    assert!(settings.usage_estimate("primary").is_none());
    let backup = settings.usage_estimate("backup").unwrap();
    assert!(backup.system_notifications_enabled);
    assert_eq!(backup.fired_alerts_by_cycle[&cycle], [80, 90, 100]);
}

#[test]
fn legacy_usage_alerts_require_explicit_opt_in_for_system_notifications() {
    let settings: AppSettings = serde_json::from_str(
        r#"{"usage_estimates":{"sub-1":{"alerts_enabled":true,"alert_thresholds_pct":[75,95],"fired_alerts_by_cycle":{"2026-12-01":[75]}}}}"#,
    )
    .unwrap();
    let cfg = settings.usage_estimate("sub-1").unwrap();
    assert!(cfg.alerts_enabled);
    assert!(!cfg.system_notifications_enabled);
    assert_eq!(cfg.alert_thresholds_pct, [75, 95]);
    assert_eq!(cfg.fired_alerts_by_cycle["2026-12-01"], [75]);
}

#[tokio::test]
async fn usage_save_acknowledges_both_files_and_keeps_old_config_on_failure() {
    for failure in ["ledger", "settings", "none", "deleted"] {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = AppDirs::from_root(tmp.path().into());
        dirs.ensure_layout().unwrap();
        let (emit, events) = test_emitter();
        let mut settings = AppSettings {
            subscriptions: vec![SubscriptionMeta {
                id: "a".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        settings.usage_estimate_mut(Some("a")).quota_bytes = Some(77);
        if failure == "settings" {
            std::fs::create_dir_all(&dirs.settings_json).unwrap();
        } else {
            save_settings(&dirs, &settings).unwrap();
        }
        if failure == "ledger" {
            std::fs::create_dir_all(&dirs.traffic_ledger_json).unwrap();
        }
        let mut rt = isolated_runtime(&dirs, &settings, &Default::default(), &emit);
        let scope = if failure == "deleted" { "missing" } else { "a" };
        rt.handle_command(usage_save(
            scope,
            &meowoo_model::StatsUsageConfig {
                quota_bytes: Some(456),
                ..Default::default()
            },
        ))
        .await;
        let events = drain_events(&events);
        let success = failure == "none";
        assert!(
            matches!(events.last(),Some(BackendEvent::UsagePreferencesSaved { request_id: 42,subscription_id,result }) if subscription_id == scope && result.is_ok()==success),
            "{failure}: {events:?}"
        );
        if success {
            assert!(
                events
                    .iter()
                    .any(|e| matches!(e, BackendEvent::Settings(_)))
            );
            let ledger: meowoo_model::TrafficLedger =
                serde_json::from_slice(&std::fs::read(&dirs.traffic_ledger_json).unwrap()).unwrap();
            assert_eq!(ledger.subscription_usage["a"].config.quota_bytes, Some(456));
            assert_eq!(
                rt.settings.usage_estimate_for(Some("a")).quota_bytes,
                Some(456)
            );
        } else {
            assert_eq!(rt.settings, settings);
            assert!(
                !events
                    .iter()
                    .any(|e| matches!(e, BackendEvent::Settings(_)))
            );
            if failure == "settings" {
                let ledger: meowoo_model::TrafficLedger =
                    serde_json::from_slice(&std::fs::read(&dirs.traffic_ledger_json).unwrap())
                        .unwrap();
                assert!(ledger.subscription_usage.is_empty());
            }
        }
        if failure != "settings" {
            let saved: AppSettings =
                serde_json::from_slice(&std::fs::read(&dirs.settings_json).unwrap()).unwrap();
            assert_eq!(rt.settings, saved);
        }
    }
}

#[tokio::test]
async fn offline_usage_drain_and_scope_checks_preserve_manual_calibration_and_sync_receipts() {
    let tmp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(tmp.path().into());
    dirs.ensure_layout().unwrap();
    let (emit, events) = test_emitter();
    let settings = AppSettings {
        subscriptions: vec![SubscriptionMeta {
            id: "local".into(),
            kind: SubscriptionKind::LocalFile,
            ..Default::default()
        }],
        ..Default::default()
    };
    let mut rt = isolated_runtime(&dirs, &settings, &Default::default(), &emit);
    assert!(rt.drain_live_usage(Duration::ZERO).await);
    for (raw, message) in [
        ("  ", "无效的订阅标识"),
        ("unknown", "未找到对应订阅"),
        (" local ", "本地配置不支持远端流量同步"),
    ] {
        rt.sync_usage(23, raw.to_owned()).await;
        let events: Vec<_> = events.try_iter().collect();
        assert!(
            matches!(events.as_slice(),
                [BackendEvent::Toast(t),BackendEvent::SubscriptionUsageSyncFinished{request_id:23,subscription_id}]
                if t.level==ToastLevel::Error && t.title==message && subscription_id==raw
            ),
            "{events:?}"
        );
    }
    rt.calibrate_usage(" local ".into(), 42).await;
    assert!(
        !events
            .try_iter()
            .any(|e| matches!(e,BackendEvent::Toast(t) if t.level==ToastLevel::Error))
    );
}

#[tokio::test]
async fn usage_sync_errors_always_finish_the_request_once() {
    let tmp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(tmp.path().into());
    let (emit, events) = test_emitter();
    let mut rt = isolated_runtime(&dirs, &AppSettings::default(), &Default::default(), &emit);
    rt.handle_command(UiCommand::SyncSubscriptionUsage {
        request_id: 71,
        subscription_id: "missing".into(),
    })
    .await;
    assert_eq!(events.try_iter().filter(|e| matches!(e,BackendEvent::SubscriptionUsageSyncFinished {request_id:71, subscription_id} if subscription_id == "missing")).count(),1);
}

#[tokio::test]
async fn clear_commits_the_removal_of_an_explicit_default_after_sync_fallback() {
    let temp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(temp.path().into());
    dirs.ensure_layout().unwrap();
    let (emit, events) = test_emitter();
    let settings = AppSettings {
        subscriptions: vec![SubscriptionMeta {
            id: "a".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    save_settings(&dirs, &settings).unwrap();
    let mut rt = isolated_runtime(&dirs, &settings, &Default::default(), &emit);
    rt.handle_command(UiCommand::SyncSubscriptionUsage {
        request_id: 6,
        subscription_id: "a".into(),
    })
    .await;
    let load = || crate::load_settings_with_env(&dirs, false, None);
    assert_eq!(load().usage_estimate("a"), Some(&Default::default()));
    rt.handle_command(UiCommand::SaveUsagePreferences {
        request_id: 7,
        subscription_id: "a".into(),
        preferences: None,
    })
    .await;
    assert!(events.try_iter().any(|event| matches!(
        event,
        BackendEvent::UsagePreferencesSaved {
            request_id: 7,
            result: Ok(()),
            ..
        }
    )));
    assert!(rt.settings.usage_estimate("a").is_none());
    assert!(load().usage_estimate("a").is_none());
}
