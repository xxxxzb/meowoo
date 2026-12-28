use super::*;
use meowoo_model::{SubscriptionPreview, SubscriptionSourceInputKind as Kind};
use meowoo_platform::{InMemoryCredentialStore, InMemorySystemProxy};
use std::os::unix::fs::PermissionsExt;

type Runtime = BackendRuntime<InMemorySystemProxy, MacHelperInstaller, InMemoryCredentialStore>;

use super::validated_runtime as fixture;

async fn preview(
    rt: &mut Runtime,
    events: &mpsc::Receiver<BackendEvent>,
    request_id: u64,
    source: &str,
) -> Result<SubscriptionPreview, String> {
    rt.handle_command(UiCommand::PreviewSubscription {
        request_id,
        source: source.into(),
    })
    .await;
    while let Some(result) = rt.subscriptions.tasks.join_next_with_id().await {
        if let Some(download) = rt.subscriptions.complete(result, &rt.emit) {
            rt.finish_subscription(download).await;
        }
    }
    drain_events(events)
        .into_iter()
        .find_map(|event| match event {
            BackendEvent::SubscriptionPreview {
                request_id: id,
                result,
            } if id == request_id => Some(result),
            _ => None,
        })
        .expect("preview result")
}

async fn confirm(
    rt: &mut Runtime,
    events: &mpsc::Receiver<BackendEvent>,
    request_id: u64,
    activate: bool,
) -> Result<String, String> {
    rt.handle_command(UiCommand::ConfirmSubscription {
        request_id,
        name: String::new(),
        activate,
    })
    .await;
    drain_events(events)
        .into_iter()
        .find_map(|event| match event {
            BackendEvent::SubscriptionImportResult {
                request_id: id,
                result,
            } if id == request_id => Some(result),
            _ => None,
        })
        .expect("import result")
}

const NODE: &str = "trojan://demo-password@node.invalid:443#Tokyo%2001";
const YAML: &str =
    "proxies:\n  - {name: Tokyo 01, type: socks5, server: node.invalid, port: 1234}\n";

fn remote_profile(received_at_unix: u64) -> meowoo_core_manager::config_gen::SubscriptionDownload {
    meowoo_core_manager::config_gen::SubscriptionDownload {
        body: YAML.into(),
        userinfo: meowoo_core_manager::config_gen::SubscriptionUserInfo {
            used_bytes: Some(920),
            total_bytes: Some(1000),
            received_at_unix,
            ..Default::default()
        },
    }
}

fn utc_month_start(now: u64) -> u64 {
    let mut date = meowoo_model::CivilDate::from_unix_secs(now as i64, 0);
    date.day = 1;
    date.start_local_secs() as u64
}

async fn finish_download_at(rt: &mut Runtime, downloaded_at_unix: u64) {
    let mut result = rt.subscriptions.tasks.join_next_with_id().await.unwrap();
    let (_, (_, received)) = result.as_mut().unwrap();
    *received = downloaded_at_unix;
    let download = rt.subscriptions.complete(result, &rt.emit).unwrap();
    rt.finish_subscription(download).await;
}

#[tokio::test]
async fn usage_alerts_confirm_preview_uses_header_cycle_and_claims_current_usage_once() {
    use meowoo_model::{TrafficLedger, billing_cycle_key_utc};

    let now = unix_now();
    let reset = utc_month_start(now);
    for (received, downloaded, activate) in [
        (reset - 1, reset + 1, true),
        (reset - 2, reset - 1, false),
        (now, now, false),
        (now, now, true),
    ] {
        let (_temp, mut rt, events) = fixture();
        rt.subscriptions
            .start(SubscriptionRequest::Import(Some(31)), async move {
                Download::Profile {
                    name: String::new(),
                    url: "https://example.invalid/sub".into(),
                    result: Ok(remote_profile(received)),
                }
            });
        finish_download_at(&mut rt, downloaded).await;
        assert!(matches!(
            events.try_recv(),
            Ok(BackendEvent::SubscriptionPreview { result: Ok(_), .. })
        ));
        assert!(!rt.dirs.settings_json.exists());
        rt.handle_command(UiCommand::ConfirmSubscription {
            request_id: 31,
            name: "Remote".into(),
            activate,
        })
        .await;
        let saved = crate::load_settings_with_env(&rt.dirs, false, None);
        let sub = &saved.subscriptions[0];
        assert_eq!(sub.userinfo_synced_at_unix, Some(received));
        assert_eq!(sub.updated_at_unix, Some(downloaded));
        let ledger: TrafficLedger =
            serde_json::from_slice(&std::fs::read(&rt.dirs.traffic_ledger_json).unwrap()).unwrap();
        let summary = ledger.summarize_with_settings(now, &saved);
        let usage = &summary.subscription_usages[&sub.id];
        let current = received >= reset;
        assert_eq!(usage.calibration.calibrated_at_unix, received);
        assert_eq!(usage.calibration_in_current_cycle, current);
        assert_eq!(usage.estimated_used_bytes, if current { 920 } else { 0 });
        let fired = saved
            .usage_estimate_for(Some(&sub.id))
            .fired_alerts_by_cycle;
        if current {
            assert_eq!(fired[&billing_cycle_key_utc(now, 1)], [80, 90]);
        } else {
            assert!(fired.is_empty());
        }
        rt.refresh_usage(UsageRefresh::Snapshot);
        let alerts = events
            .try_iter()
            .filter(|e| matches!(e, BackendEvent::Toast(t) if t.title.contains("流量提醒")))
            .collect::<Vec<_>>();
        assert_eq!(alerts.len(), usize::from(current));
        assert!(
            alerts
                .iter()
                .all(|e| matches!(e, BackendEvent::Toast(t) if t.title.contains("90%")))
        );
    }
}

#[tokio::test]
async fn refreshing_and_syncing_preserve_their_quota_fallback_rules() {
    for sync_only in [false, true] {
        for total in [None, Some(0), Some(3333)] {
            let (_temp, mut rt, _events) = fixture();
            rt.settings.subscriptions.push(SubscriptionMeta {
                id: "remote".into(),
                name: "Provider".into(),
                kind: SubscriptionKind::Remote,
                total_bytes: Some(2222),
                expire_date: Some("2030-03-01".into()),
                usage_sync_error: Some("old error".into()),
                ..Default::default()
            });
            let at = unix_now() - 10;
            let mut doc = remote_profile(at);
            doc.userinfo.total_bytes = total;
            let (request, response) = if sync_only {
                (usage_request("remote"), Download::Usage(Ok(doc.userinfo)))
            } else {
                (
                    SubscriptionRequest::Refresh("remote".into()),
                    Download::Profile {
                        name: String::new(),
                        url: String::new(),
                        result: Ok(doc),
                    },
                )
            };
            rt.subscriptions.start(request, async move { response });
            finish_download_at(&mut rt, at + 5).await;
            let saved = crate::load_settings_with_env(&rt.dirs, false, None);
            let sub = saved.subscription("remote").unwrap();
            let expected = total.filter(|&t| !sync_only || t != 0).unwrap_or(2222);
            assert_eq!(
                sub.total_bytes,
                Some(expected),
                "sync {sync_only} / {total:?}"
            );
            assert_eq!(sub.used_bytes, Some(920));
            assert_eq!(sub.userinfo_synced_at_unix, Some(at));
            assert_eq!(sub.expire_date.as_deref(), Some("2030-03-01"));
            assert_eq!(sub.usage_sync_error, None);
        }
    }
}

#[tokio::test]
async fn usage_sync_clears_expiry_only_when_the_provider_explicitly_returns_zero() {
    use meowoo_core_manager::config_gen::parse_subscription_userinfo;

    for sync_only in [true, false] {
        let (_temp, mut rt, events) = fixture();
        rt.settings.subscriptions.push(SubscriptionMeta {
            id: "remote".into(),
            kind: SubscriptionKind::Remote,
            ..Default::default()
        });
        for (header, expected) in [
            (
                "download=1; total=100; expire=1800000000",
                Some("2027-01-15"),
            ),
            ("download=2; total=100", Some("2027-01-15")),
            ("download=2; total=100; expire=invalid", Some("2027-01-15")),
            (
                "download=3; total=100; expire=253402300800",
                Some("2027-01-15"),
            ),
            ("download=4; total=100; expire=0", None),
            ("total=100; expire=1800000000", Some("2027-01-15")),
            ("total=100; expire=invalid", Some("2027-01-15")),
            ("total=100; expire=0", None),
        ] {
            let mut info = parse_subscription_userinfo(header);
            info.received_at_unix = unix_now();
            let id = "remote".to_owned();
            let (request, response) = if sync_only {
                (usage_request(&id), Download::Usage(Ok(info)))
            } else {
                let mut profile = remote_profile(info.received_at_unix);
                profile.userinfo = info;
                (
                    SubscriptionRequest::Refresh(id.clone()),
                    Download::Profile {
                        name: String::new(),
                        url: String::new(),
                        result: Ok(profile),
                    },
                )
            };
            rt.subscriptions.start(request, async move { response });
            finish_download_at(&mut rt, unix_now()).await;

            let saved = crate::load_settings_with_env(&rt.dirs, false, None);
            assert_eq!(
                saved.subscriptions[0].expire_date.as_deref(),
                expected,
                "{header}"
            );
            assert!(
                drain_events(&events).iter().any(|event| matches!(
                    event,
                    BackendEvent::Subscriptions(subs, _) if subs[0].expire_date.as_deref() == expected
                )),
                "{header}"
            );
        }
    }
}

#[tokio::test]
async fn remote_edit_discards_late_refresh_and_usage_only_after_source_change_commits() {
    const OLD: &str = "https://example.invalid/old";
    const NEW: &str = "https://example.invalid/new";
    for (url, fail_save) in [(NEW, false), (NEW, true), (OLD, false)] {
        let (_temp, mut rt, events) = fixture();
        rt.settings.subscriptions.push(SubscriptionMeta {
            id: "remote".into(),
            name: "Original".into(),
            kind: SubscriptionKind::Remote,
            source_label: redact_subscription_url(OLD),
            ..Default::default()
        });
        rt.settings.active_subscription_id = Some("remote".into());
        rt.keychain.store("subscription:remote", OLD).unwrap();
        let now = unix_now();
        rt.subscriptions
            .start(SubscriptionRequest::Edit("remote".into()), async move {
                Download::Profile {
                    name: "Updated".into(),
                    url: url.into(),
                    result: Ok(remote_profile(now)),
                }
            });
        let edit = rt.subscriptions.tasks.join_next_with_id().await.unwrap();

        // Queue both requests before the backend handles the edit response.
        rt.subscriptions.start(usage_request("remote"), async move {
            let mut info = remote_profile(now).userinfo;
            info.used_bytes = Some(42);
            Download::Usage(Ok(info))
        });
        let old_body = YAML.replace("Tokyo 01", "Old node");
        let mut refresh = remote_profile(now);
        refresh.body = old_body.clone();
        rt.subscriptions
            .start(SubscriptionRequest::Refresh("remote".into()), async move {
                Download::Profile {
                    name: String::new(),
                    url: String::new(),
                    result: Ok(refresh),
                }
            });

        if fail_save {
            std::fs::create_dir(&rt.dirs.settings_json).unwrap();
        }
        let download = rt.subscriptions.complete(edit, &rt.emit).unwrap();
        rt.finish_subscription(download).await;
        let sequence: Vec<_> = events.try_iter().collect();
        if fail_save {
            assert!(
                matches!(sequence.as_slice(),[..,BackendEvent::Settings(settings),BackendEvent::Subscriptions(subs,_),BackendEvent::SubscriptionEditFinished{ok:false,..}]
                if settings.subscriptions[0].name=="Original" && subs[0].name=="Original"),
                "{sequence:?}"
            );
            assert_eq!(
                rt.keychain.load("subscription:remote").unwrap().as_deref(),
                Some(OLD)
            );
            assert!(!rt.dirs.profile_path("remote").exists());
        }
        let edit_ok = sequence.into_iter().find_map(|event| match event {
            BackendEvent::SubscriptionEditFinished { ok, .. } => Some(ok),
            _ => None,
        });
        assert_eq!(edit_ok, Some(!fail_save));
        if fail_save {
            std::fs::remove_dir(&rt.dirs.settings_json).unwrap();
        }
        while let Some(result) = rt.subscriptions.tasks.join_next_with_id().await {
            if let Some(download) = rt.subscriptions.complete(result, &rt.emit) {
                rt.finish_subscription(download).await;
            }
        }

        let changed = url == NEW && !fail_save;
        assert_eq!(
            rt.keychain.load("subscription:remote").unwrap().as_deref(),
            Some(if changed { NEW } else { OLD })
        );
        assert_eq!(
            std::fs::read_to_string(rt.dirs.profile_path("remote")).unwrap(),
            if changed { YAML } else { old_body.as_str() }
        );
        let saved = crate::load_settings_with_env(&rt.dirs, false, None);
        assert_eq!(
            saved.subscriptions[0].used_bytes,
            Some(if changed { 920 } else { 42 })
        );
    }
}

#[tokio::test]
async fn sync_refresh_and_edit_keep_the_header_cycle_across_month_rollover() {
    let now = unix_now();
    let reset = utc_month_start(now);
    let (received, downloaded) = (reset - 1, reset + 1);
    for (request, response) in [
        (
            usage_request("remote"),
            Download::Usage(Ok(remote_profile(received).userinfo)),
        ),
        (
            SubscriptionRequest::Refresh("remote".into()),
            Download::Profile {
                name: String::new(),
                url: String::new(),
                result: Ok(remote_profile(received)),
            },
        ),
        (
            SubscriptionRequest::Edit("remote".into()),
            Download::Profile {
                name: "Updated".into(),
                url: "https://example.invalid/updated".into(),
                result: Ok(remote_profile(received)),
            },
        ),
    ] {
        let (_temp, mut rt, events) = fixture();
        rt.settings.subscriptions.push(SubscriptionMeta {
            id: "remote".into(),
            kind: SubscriptionKind::Remote,
            ..Default::default()
        });
        rt.settings.active_subscription_id = Some("remote".into());
        rt.subscriptions.start(request, async move { response });
        finish_download_at(&mut rt, downloaded).await;

        let saved = crate::load_settings_with_env(&rt.dirs, false, None);
        let sub = &saved.subscriptions[0];
        assert_eq!(sub.used_bytes, Some(920));
        assert_eq!(sub.userinfo_synced_at_unix, Some(received));
        assert_eq!(sub.updated_at_unix, Some(downloaded));
        let ledger: meowoo_model::TrafficLedger =
            serde_json::from_slice(&std::fs::read(&rt.dirs.traffic_ledger_json).unwrap()).unwrap();
        let anchor = &ledger.subscription_usage[&sub.id].calibration;
        assert_eq!(anchor.calibrated_at_unix, received);
        assert_eq!(anchor.baseline_used_bytes, 920);
        let summary = ledger.summarize_with_settings(now, &saved);
        let usage = &summary.subscription_usages["remote"];
        assert_eq!(usage.calibration.calibrated_at_unix, received);
        assert!(!usage.calibration_in_current_cycle);
        assert_eq!(usage.estimated_used_bytes, 0);
        assert!(
            saved
                .usage_estimate_for(Some("remote"))
                .fired_alerts_by_cycle
                .is_empty()
        );
        assert!(
            !events
                .try_iter()
                .any(|e| matches!(e, BackendEvent::Toast(t) if t.title.contains("流量提醒")))
        );
    }
}

#[tokio::test]
async fn usage_alerts_sync_and_threshold_changes_report_each_crossing_once() {
    let (_temp, mut rt, events) = fixture();
    rt.settings.subscriptions.push(SubscriptionMeta {
        id: "remote".into(),
        kind: SubscriptionKind::Remote,
        ..Default::default()
    });
    rt.settings.active_subscription_id = Some("remote".into());
    let titles = || {
        events
            .try_iter()
            .filter_map(|event| match event {
                BackendEvent::Toast(t) => Some(t.title),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    for first in [true, false] {
        rt.subscriptions.start(usage_request("remote"), async {
            Download::Usage(Ok(remote_profile(unix_now()).userinfo))
        });
        let result = rt.subscriptions.tasks.join_next_with_id().await.unwrap();
        let download = rt.subscriptions.complete(result, &rt.emit).unwrap();
        rt.finish_subscription(download).await;
        let toasts = titles();
        assert_eq!(
            toasts.iter().filter(|t| t.contains("流量提醒")).count(),
            usize::from(first)
        );
        if first {
            assert!(toasts.last().unwrap().contains("90%"));
        }
    }

    let mut window = rt.settings.clone();
    window
        .usage_estimate_mut(Some("remote"))
        .alert_thresholds_pct = vec![91];
    rt.handle_command(usage_save(
        "remote",
        &window.usage_estimate_for(Some("remote")),
    ))
    .await;
    let toasts = titles();
    assert_eq!(toasts.len(), 1);
    assert!(toasts[0].contains("91%"));
    rt.handle_command(usage_save(
        "remote",
        &window.usage_estimate_for(Some("remote")),
    ))
    .await;
    assert!(titles().is_empty());
}

#[tokio::test]
async fn usage_alerts_hidden_close_switch_and_calibration_claim_the_right_intervals() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (_temp, mut rt, events) = fixture();
    for id in ["first", "second"] {
        rt.settings.subscriptions.push(SubscriptionMeta {
            id: id.into(),
            kind: SubscriptionKind::LocalFile,
            ..Default::default()
        });
        rt.settings.usage_estimate_mut(Some(id)).quota_bytes = Some(1000);
        std::fs::write(rt.dirs.profile_path(id), YAML).unwrap();
    }
    rt.settings.active_subscription_id = Some("first".into());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    rt.client = Some(CoreClient::new(
        ControlEndpoint::Tcp(listener.local_addr().unwrap()),
        None,
    ));
    let server = tokio::spawn(async move {
        let mut totals = [810, 920].into_iter();
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut input = [0; 8192];
            let len = socket.read(&mut input).await.unwrap();
            let request = String::from_utf8_lossy(&input[..len]);
            let body = if request.starts_with("GET /connections ") {
                let total = totals.next().unwrap();
                format!(
                    r#"{{"downloadTotal":{total},"connections":[{{"id":"a","chains":["proxy"],"download":{total}}}]}}"#
                )
            } else {
                "{}".into()
            };
            let status = if request.starts_with("GET /proxies ") {
                "503 Unavailable"
            } else {
                "200 OK"
            };
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        }
    });
    let (tx, tray) = mpsc::channel();
    rt.accounting.tray_usage = Some(Box::new(move |summary| {
        let usage = summary.active_subscription_usage.as_ref().unwrap();
        tx.send((usage.subscription_id.clone(), usage.estimated_used_bytes))
            .unwrap();
    }));
    let visibility = |main_visible| UiCommand::SetUiVisibility {
        main_visible,
        popover_visible: false,
    };
    let cycle = meowoo_model::billing_cycle_key_utc(unix_now(), 1);
    *rt.emit.waker.as_ref().unwrap().lock().unwrap() =
        Some(Box::new(|| panic!("background telemetry woke the UI")));
    rt.handle_command(visibility(false)).await;
    assert!(events.try_recv().is_err());
    assert_eq!(tray.try_recv().unwrap(), ("first".into(), 810));
    assert_eq!(
        rt.settings
            .usage_estimate("first")
            .unwrap()
            .fired_alerts_by_cycle[&cycle],
        [80]
    );
    *rt.emit.waker.as_ref().unwrap().lock().unwrap() = None;

    let mut state =
        meowoo_model::AppState::demo_fixture(meowoo_model::ThemePreference::Dark, false);
    state.settings = rt.settings.clone();
    assert!(state.proxies.leaf_node_count() > 0);
    rt.handle_command(UiCommand::SwitchSubscription("second".into()))
        .await;
    server.abort();
    rt.client = None;
    let saved = crate::load_settings_with_env(&rt.dirs, false, None);
    assert_eq!(saved.active_subscription_id.as_deref(), Some("second"));
    assert_eq!(
        saved.usage_estimate("first").unwrap().fired_alerts_by_cycle[&cycle],
        [80, 90]
    );
    assert!(
        saved
            .usage_estimate("second")
            .unwrap()
            .fired_alerts_by_cycle
            .is_empty()
    );
    assert_eq!(tray.try_recv().unwrap(), ("first".into(), 920));
    assert_eq!(tray.try_recv().unwrap(), ("second".into(), 0));
    for event in events.try_iter() {
        assert!(!matches!(
            event,
            BackendEvent::TrafficAccounting(_) | BackendEvent::Proxies(_)
        ));
        state.apply_event(event);
    }
    assert_eq!(
        state.settings.active_subscription_id.as_deref(),
        Some("second")
    );
    assert!(state.proxies.proxies.is_empty());
    assert!(state.quick_switch_nodes().is_empty());
    *rt.emit.waker.as_ref().unwrap().lock().unwrap() =
        Some(Box::new(|| panic!("hidden snapshot woke the UI")));
    rt.handle_command(UiCommand::CalibrateSubscriptionUsage {
        subscription_id: "second".into(),
        used_bytes: 830,
    })
    .await;
    assert_eq!(tray.try_recv().unwrap(), ("second".into(), 830));
    assert_eq!(
        rt.settings
            .usage_estimate("second")
            .unwrap()
            .fired_alerts_by_cycle[&cycle],
        [80]
    );
    assert!(events.try_recv().is_err());
    *rt.emit.waker.as_ref().unwrap().lock().unwrap() = None;
    rt.handle_command(visibility(true)).await;
    let reopened = drain_events(&events);
    assert!(!reopened.iter().any(|e| matches!(e, BackendEvent::Toast(_))));
    assert!(
        reopened
            .iter()
            .any(|e| matches!(e, BackendEvent::Settings(s) if **s == rt.settings))
    );
    assert!(reopened.iter().any(|e| matches!(
        e,
        BackendEvent::TrafficAccounting(s) if s.subscription_usages["second"].estimated_used_bytes == 830
    )));

    rt.accounting
        .calibrate_subscription("second", 920, unix_now());
    rt.handle_command(UiCommand::SwitchSubscription("first".into()))
        .await;
    assert_eq!(rt.settings.active_subscription_id.as_deref(), Some("first"));
    let toasts: Vec<_> = events
        .try_iter()
        .filter_map(|e| match e {
            BackendEvent::Toast(t) => Some(t),
            _ => None,
        })
        .collect();
    assert_eq!(toasts.len(), 1);
    assert!(toasts[0].title.contains("90%"));
    assert_eq!(
        rt.settings
            .usage_estimate("second")
            .unwrap()
            .fired_alerts_by_cycle[&cycle],
        [80, 90]
    );
}

#[tokio::test]
async fn linked_import_and_failed_refresh_preserve_raw_yaml_and_cancel_old_probes() {
    let (tmp, mut rt, events) = fixture();
    let path = tmp.path().join("original.yaml");
    let original = format!("# private comment\n{YAML}\n");
    std::fs::write(&path, &original).unwrap();
    preview(&mut rt, &events, 70, path.to_str().unwrap())
        .await
        .unwrap();
    let updated = original.replace("1234", "4321");
    std::fs::write(&path, &updated).unwrap();
    let id = confirm(&mut rt, &events, 70, true).await.unwrap();
    let profile = rt.dirs.profile_path(&id);
    assert_eq!(std::fs::read_to_string(&profile).unwrap(), original);
    let config = std::fs::read(&rt.dirs.config_yaml).unwrap();
    let before = rt.settings.clone();
    let exit = rt.streams.begin_exit_probe();
    let site = rt.streams.begin_site_probe();
    std::fs::rename(&rt.dirs.settings_json, tmp.path().join("saved.json")).unwrap();
    std::fs::create_dir(&rt.dirs.settings_json).unwrap();
    rt.handle_command(UiCommand::RefreshSubscription(id.clone()))
        .await;
    assert!(exit.is_cancelled() && site.is_cancelled());
    assert_eq!(rt.settings, before);
    assert_eq!(std::fs::read(&rt.dirs.config_yaml).unwrap(), config);
    assert_eq!(std::fs::read_to_string(profile).unwrap(), original);
    assert_eq!(read_local_profile_source(&rt.dirs, &id), Some(path));
    let notices: Vec<_> = events
        .try_iter()
        .filter_map(|ev| match ev {
            BackendEvent::Toast(t) => Some(t),
            _ => None,
        })
        .collect();
    assert!(
        notices
            .iter()
            .any(|t| t.title == "保存设置失败，已撤销变更")
    );
    assert!(!notices.iter().any(|t| t.level == ToastLevel::Success));
}

#[tokio::test]
async fn preview_cancellation_retry_and_import_only_leave_current_profile_intact() {
    let (_temp, mut rt, events) = fixture();
    let summary = preview(&mut rt, &events, 1, NODE).await.unwrap();
    assert_eq!(summary.kind, Kind::ProxyLinks);
    assert_eq!(summary.node_count, 1);
    assert_eq!(summary.suggested_name, "Tokyo 01");
    assert!(
        !serde_json::to_string(&summary)
            .unwrap()
            .contains("demo-password")
    );
    assert!(rt.settings.subscriptions.is_empty());
    assert!(!rt.dirs.settings_json.exists());
    assert!(!rt.dirs.config_yaml.exists());
    assert_eq!(rt.dirs.profiles_dir.read_dir().unwrap().count(), 0);
    rt.handle_command(UiCommand::DiscardSubscriptionPreview(1))
        .await;
    assert!(confirm(&mut rt, &events, 1, true).await.is_err());
    let yaml = preview(&mut rt, &events, 2, YAML).await.unwrap();
    assert_eq!(yaml.kind, Kind::Yaml);
    assert_eq!(yaml.suggested_name, summary.suggested_name);
    assert!(confirm(&mut rt, &events, 1, true).await.is_err());
    let saved = confirm(&mut rt, &events, 2, false).await.unwrap();
    assert_eq!(rt.settings.active_subscription_id, None);
    assert!(!rt.dirs.config_yaml.exists());
    assert!(rt.dirs.profile_path(&saved).is_file());
    assert!(confirm(&mut rt, &events, 2, false).await.is_err());

    preview(&mut rt, &events, 3, NODE).await.unwrap();
    let active = confirm(&mut rt, &events, 3, true).await.unwrap();
    assert_eq!(rt.settings.subscriptions[1].name, "Tokyo 01 (2)");
    assert_eq!(rt.settings.active_subscription_id.as_ref(), Some(&active));
    let settings = rt.settings.clone();
    let config = std::fs::read(&rt.dirs.config_yaml).unwrap();
    assert!(
        preview(&mut rt, &events, 4, "./missing-test-file.yaml")
            .await
            .is_err()
    );
    assert!(preview(&mut rt, &events, 5, "trojan://").await.is_err());
    assert_eq!(rt.settings, settings);
    preview(&mut rt, &events, 6, NODE).await.unwrap();
    confirm(&mut rt, &events, 6, false).await.unwrap();
    assert_eq!(rt.settings.active_subscription_id.as_ref(), Some(&active));
    assert_eq!(std::fs::read(&rt.dirs.config_yaml).unwrap(), config);
    assert!(
        !std::fs::read_to_string(&rt.dirs.settings_json)
            .unwrap()
            .contains("demo-password")
    );
}

#[tokio::test]
async fn preview_and_blank_name_import_keep_obfs_password_out_of_public_metadata() {
    let link =
        "hysteria2://login-only@node.invalid:443?obfs=salamander&obfs-password=Lab42#Tokyo-Lab42";
    let yaml = "proxies:
  - {name: Tokyo-Lab42, type: hysteria2, server: node.invalid, port: 443, password: login-only, obfs: salamander, obfs-password: Lab42}";
    for (source, expected) in [
        (link, "节点分享链接 · 1 个节点"),
        (yaml, "YAML 配置 · 1 个节点"),
    ] {
        let (_temp, mut rt, events) = fixture();
        let preview = preview(&mut rt, &events, 1, source).await.unwrap();
        let id = confirm(&mut rt, &events, 1, false).await.unwrap();
        let settings = std::fs::read_to_string(&rt.dirs.settings_json).unwrap();
        let saved: AppSettings = serde_json::from_str(&settings).unwrap();
        assert_eq!(preview.suggested_name, expected);
        assert_eq!(saved.subscriptions[0].name, expected);
        for public in [serde_json::to_string(&preview).unwrap(), settings] {
            assert!(!public.contains("Lab42") && !public.contains("login-only"));
        }
        let profile = std::fs::read_to_string(rt.dirs.profile_path(&id)).unwrap();
        let profile: serde_json::Value = serde_saphyr::from_str(&profile).unwrap();
        let node = &profile["proxies"][0];
        assert_eq!(node["name"], "Tokyo-Lab42");
        assert_eq!(node["obfs-password"], "Lab42");
        assert_eq!(node["password"], "login-only");
    }
}

#[tokio::test]
async fn a_credential_repeated_in_a_node_alias_or_pasted_as_a_name_stays_out_of_public_metadata() {
    let (_temp, mut rt, events) = fixture();
    let node = "trojan://demo-password@node.invalid:443#Tokyo-demo-password";
    let info = preview(&mut rt, &events, 7, node).await.unwrap();
    assert!(!info.suggested_name.contains("demo-password"));
    for name in [
        "proxies: [{password: demo-password}]",
        "obfs-password: demo",
        "auth-str: demo",
        "X_API_KEY=demo",
    ] {
        rt.handle_command(UiCommand::ConfirmSubscription {
            request_id: 7,
            name: name.into(),
            activate: false,
        })
        .await;
        assert!(drain_events(&events).iter().any(|ev| matches!(
            ev,
            BackendEvent::SubscriptionImportResult {
                request_id: 7,
                result: Err(_)
            }
        )));
        assert!(rt.settings.subscriptions.is_empty());
    }
    let id = confirm(&mut rt, &events, 7, false).await.unwrap();
    rt.handle_command(UiCommand::EditSubscription {
        id,
        name: node.into(),
        source: None,
    })
    .await;
    assert!(
        drain_events(&events)
            .iter()
            .any(|ev| matches!(ev, BackendEvent::SubscriptionEditFinished { ok: false, .. }))
    );
    assert!(
        !std::fs::read_to_string(&rt.dirs.settings_json)
            .unwrap()
            .contains("demo-password")
    );
}

#[tokio::test]
async fn source_only_edit_preserves_a_legacy_label_without_allowing_a_new_one() {
    let (_temp, mut rt, events) = fixture();
    rt.settings.subscriptions.push(SubscriptionMeta {
        id: "legacy".into(),
        name: "rules: 办公".into(),
        kind: SubscriptionKind::LocalFile,
        display_number: Some(2),
        ..Default::default()
    });
    let edit = |name: &str| UiCommand::EditSubscription {
        id: "legacy".into(),
        name: name.into(),
        source: Some(YAML.into()),
    };
    rt.handle_command(edit("rules: 办公")).await;
    assert!(events.try_iter().any(|event| matches!(
        event,
        BackendEvent::SubscriptionEditFinished { ok: true, .. }
    )));
    let saved = crate::load_settings_with_env(&rt.dirs, false, None);
    assert_eq!(saved.subscriptions[0].name, "rules: 办公");
    assert_eq!(saved.subscriptions[0].display_number, Some(2));
    assert_eq!(
        std::fs::read_to_string(rt.dirs.profile_path("legacy")).unwrap(),
        YAML.trim()
    );

    for name in [
        "rules: 家庭",
        "rules: [MATCH,DIRECT]",
        "password: demo-password",
        "obfs-password: demo",
        NODE,
    ] {
        rt.handle_command(edit(name)).await;
        assert!(events.try_iter().any(|event| matches!(
            event,
            BackendEvent::SubscriptionEditFinished { ok: false, .. }
        )));
    }
    assert_eq!(crate::load_settings_with_env(&rt.dirs, false, None), saved);
}

#[tokio::test]
async fn preview_rejects_untrusted_core_pointer_for_all_sources_without_blaming_yaml() {
    let (temp, mut rt, events) = fixture();
    let file = temp.path().join("Office.yml");
    std::fs::write(&file, YAML).unwrap();
    let pointer = &rt.dirs.current_json;
    std::fs::write(
        pointer,
        r#"{"version":"0.30.0","sha256":"test","previous":null}"#,
    )
    .unwrap();
    std::fs::set_permissions(pointer, std::fs::Permissions::from_mode(0o664)).unwrap();
    for source in [YAML, NODE, file.to_str().unwrap()] {
        let message = preview(&mut rt, &events, 1, source).await.unwrap_err();
        assert!(
            message.contains("内核") && message.contains("权限"),
            "{message}"
        );
        assert!(!message.contains("YAML") && !message.contains("demo-password"));
        assert!(!message.contains(temp.path().to_str().unwrap()));
    }
    rt.subscriptions
        .start(SubscriptionRequest::Import(Some(2)), async {
            Download::Profile {
                name: String::new(),
                url: "https://example.invalid/private-path".into(),
                result: Ok(remote_profile(unix_now())),
            }
        });
    finish_download_at(&mut rt, unix_now()).await;
    let events_received = drain_events(&events);
    assert!(events_received.iter().any(|event| matches!(
        event,
        BackendEvent::SubscriptionPreview { request_id: 2, result: Err(message) }
            if message.contains("内核") && message.contains("权限")
    )));
    assert!(events_received.iter().any(|event| matches!(
        event,
        BackendEvent::Toast(t) if t.summary.as_deref().is_some_and(|s| s.contains("权限"))
    )));
    let rendered = format!("{events_received:?}");
    for private in [
        "private-path",
        "untrusted core store",
        "YAML",
        temp.path().to_str().unwrap(),
    ] {
        assert!(!rendered.contains(private), "{rendered}");
    }
    assert!(confirm(&mut rt, &events, 2, false).await.is_err());
    assert!(!rt.dirs.settings_json.exists());
    assert!(!rt.dirs.root.join("config.candidate.yaml").exists());
    assert_eq!(rt.dirs.profiles_dir.read_dir().unwrap().count(), 0);

    std::fs::set_permissions(
        &rt.dirs.current_json,
        std::fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    assert_eq!(
        preview(&mut rt, &events, 3, YAML).await.unwrap().node_count,
        1
    );

    std::fs::write(&rt.dirs.current_json, "broken-pointer").unwrap();
    let message = preview(&mut rt, &events, 4, YAML).await.unwrap_err();
    assert!(
        message.contains("内核状态") && !message.contains("权限"),
        "{message}"
    );
    assert!(!message.contains("YAML") && !message.contains("broken-pointer"));
    assert!(confirm(&mut rt, &events, 3, false).await.is_err());
}

#[tokio::test]
async fn preview_keeps_a_linked_candidate_untouched_and_reports_a_write_failure() {
    let (temp, mut rt, events) = fixture();
    let original = temp.path().join("original");
    std::fs::write(&original, "unchanged").unwrap();
    let candidate = rt.dirs.root.join("config.candidate.yaml");
    std::os::unix::fs::symlink(&original, &candidate).unwrap();
    let message = preview(&mut rt, &events, 1, YAML).await.unwrap_err();
    assert!(
        message.contains("写入") && message.contains("权限"),
        "{message}"
    );
    assert!(!message.contains("YAML") && !message.contains(temp.path().to_str().unwrap()));
    assert!(candidate.is_symlink());
    assert_eq!(std::fs::read_to_string(original).unwrap(), "unchanged");
    assert!(confirm(&mut rt, &events, 1, false).await.is_err());
}

#[tokio::test]
async fn preview_distinguishes_core_launch_from_invalid_or_rejected_configuration() {
    let (temp, mut rt, events) = fixture();
    let validator = temp.path().join("validate");
    std::fs::set_permissions(&validator, std::fs::Permissions::from_mode(0o600)).unwrap();
    let message = preview(&mut rt, &events, 1, YAML).await.unwrap_err();
    assert!(
        message.contains("内核") && message.contains("启动") && message.contains("权限"),
        "{message}"
    );
    assert!(!message.contains("YAML"));
    assert!(!rt.dirs.root.join("config.candidate.yaml").exists());

    let invalid = "proxies: []\nproxies: [{password: demo-password}]";
    let message = preview(&mut rt, &events, 2, invalid).await.unwrap_err();
    assert!(
        message.contains("YAML") && !message.contains("内核"),
        "{message}"
    );
    assert!(!message.contains("demo-password"));

    std::fs::write(
        &validator,
        "#!/bin/sh\necho \"bad config $6 demo-password\" >&2\nexit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&validator, std::fs::Permissions::from_mode(0o700)).unwrap();
    rt.handle_command(UiCommand::PreviewSubscription {
        request_id: 3,
        source: NODE.into(),
    })
    .await;
    let rejected = drain_events(&events);
    assert!(rejected.iter().any(|event| matches!(
        event,
        BackendEvent::SubscriptionPreview { result: Err(message), .. }
            if message.contains("配置") && !message.contains("启动")
    )));
    let rendered = format!("{rejected:?}");
    assert!(
        !rendered.contains("demo-password") && !rendered.contains(temp.path().to_str().unwrap())
    );
    assert!(!rt.dirs.root.join("config.candidate.yaml").exists());
    assert!(confirm(&mut rt, &events, 3, false).await.is_err());
}

#[tokio::test]
async fn linked_file_uses_previewed_bytes_and_delete_reports_actual_fallback() {
    let (temp, mut rt, events) = fixture();
    let file = temp.path().join("Office Profile.yml");
    std::fs::write(&file, YAML).unwrap();
    let summary = preview(&mut rt, &events, 11, file.to_str().unwrap())
        .await
        .unwrap();
    assert_eq!(summary.kind, Kind::LocalPath);
    assert_eq!(summary.source_label, "Office Profile.yml");
    assert_eq!(summary.suggested_name, "Office Profile");
    std::fs::write(&file, "modified after preview").unwrap();
    let local = confirm(&mut rt, &events, 11, true).await.unwrap();
    assert_eq!(
        std::fs::read_to_string(rt.dirs.profile_path(&local)).unwrap(),
        YAML
    );
    assert_eq!(
        read_local_profile_source(&rt.dirs, &local),
        Some(file.clone())
    );
    assert!(
        !std::fs::read_to_string(&rt.dirs.settings_json)
            .unwrap()
            .contains(temp.path().to_str().unwrap())
    );
    preview(&mut rt, &events, 12, NODE).await.unwrap();
    let backup = confirm(&mut rt, &events, 12, false).await.unwrap();
    rt.handle_command(UiCommand::DeleteSubscription(local.clone()))
        .await;
    assert_eq!(rt.settings.active_subscription_id.as_ref(), Some(&backup));
    assert!(!rt.dirs.profile_path(&local).exists());
    assert!(!rt.dirs.profile_source_path(&local).exists());
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "modified after preview"
    );
    assert!(drain_events(&events).iter().any(|ev| matches!(ev, BackendEvent::Toast(t) if t.summary.as_deref() == Some("正在使用「Tokyo 01」"))));
    rt.handle_command(UiCommand::DeleteSubscription(backup))
        .await;
    assert!(rt.settings.active_subscription_id.is_none());
    assert!(drain_events(&events).iter().any(|ev| matches!(ev, BackendEvent::Toast(t) if t.summary.as_deref() == Some("正在使用「默认配置」"))));
}

#[tokio::test]
async fn one_time_remote_preview_is_redacted_and_survives_failed_save_without_refetching() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (_temp, mut rt, events) = fixture();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut input = [0; 1024];
        assert!(socket.read(&mut input).await.unwrap() > 0);
        socket
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{YAML}",
                    YAML.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
    });
    let url = format!("http://u:pw@{endpoint}/one-time?key=private-value");
    let summary = preview(&mut rt, &events, 20, &url).await.unwrap();
    server.await.unwrap();
    assert_eq!(summary.kind, Kind::RemoteUrl);
    assert_eq!(summary.source_label, format!("http://{endpoint}"));
    assert_eq!(summary.suggested_name, endpoint.to_string());
    assert_eq!(summary.node_count, 1);
    assert!(!rt.dirs.settings_json.exists());
    std::fs::create_dir(&rt.dirs.settings_json).unwrap();
    assert!(confirm(&mut rt, &events, 20, false).await.is_err());
    assert!(rt.settings.subscriptions.is_empty());
    assert_eq!(rt.dirs.profiles_dir.read_dir().unwrap().count(), 0);
    std::fs::remove_dir(&rt.dirs.settings_json).unwrap();
    let saved = confirm(&mut rt, &events, 20, false).await.unwrap();
    assert_eq!(
        rt.keychain.load(&format!("subscription:{saved}")).unwrap(),
        Some(url)
    );
    let settings = std::fs::read_to_string(&rt.dirs.settings_json).unwrap();
    for fragment in ["private-value", "one-time", "u:pw"] {
        assert!(!settings.contains(fragment));
    }
    assert!(rt.settings.active_subscription_id.is_none());
}

#[tokio::test]
async fn credential_names_are_filtered_before_preview_and_blank_confirmation() {
    for field in [
        "X_API_KEY　=demo",
        "auth-str　: demo",
        "profile_password=demo",
    ] {
        let (_temp, mut rt, events) = fixture();
        let source = if field.contains("profile_password") {
            "proxies: [{name: Tokyo-demo, ws-opts: {headers: {profile_password: demo}}}]".into()
        } else {
            format!("proxies: [{{name: '{field}'}}]")
        };
        let result = preview(&mut rt, &events, 1, &source).await.unwrap();
        assert_eq!(result.suggested_name, "YAML 配置 · 1 个节点");
        assert!(confirm(&mut rt, &events, 1, false).await.is_ok());
        assert!(
            !std::fs::read_to_string(&rt.dirs.settings_json)
                .unwrap()
                .contains("demo")
        );
    }
}

#[tokio::test]
async fn remote_host_resembling_a_credential_uses_a_valid_default_name() {
    for host in ["key:8080", "psk:8080"] {
        let (_temp, mut rt, events) = fixture();
        rt.subscriptions
            .start(SubscriptionRequest::Import(Some(1)), async move {
                Download::Profile {
                    name: String::new(),
                    url: format!("http://{host}/sub"),
                    result: Ok(remote_profile(unix_now())),
                }
            });
        finish_download_at(&mut rt, unix_now()).await;
        let BackendEvent::SubscriptionPreview {
            result: Ok(result), ..
        } = events.try_recv().unwrap()
        else {
            panic!("expected remote preview");
        };
        assert_eq!(result.source_label, format!("http://{host}"));
        confirm(&mut rt, &events, 1, false).await.unwrap();
        assert_eq!(rt.settings.subscriptions[0].name, result.suggested_name);
    }
}

#[tokio::test]
async fn local_credential_filename_remains_private_when_imported() {
    let (temp, mut rt, events) = fixture();
    let path = temp.path().join("auth-str=demo.yaml");
    std::fs::write(&path, YAML).unwrap();
    let result = preview(&mut rt, &events, 1, path.to_str().unwrap())
        .await
        .unwrap();
    assert_eq!(result.suggested_name, "本地配置");
    assert_eq!(result.source_label, "profile.yaml");
    confirm(&mut rt, &events, 1, false).await.unwrap();
    assert!(
        !std::fs::read_to_string(&rt.dirs.settings_json)
            .unwrap()
            .contains("auth-str")
    );
}

#[tokio::test]
async fn failed_remote_replacement_preserves_linked_file_and_removes_new_credential() {
    let (temp, mut rt, events) = fixture();
    let original = temp.path().join("local.yaml");
    std::fs::write(&original, YAML).unwrap();
    let source = original.to_str().unwrap();
    preview(&mut rt, &events, 42, source).await.unwrap();
    let id = confirm(&mut rt, &events, 42, false).await.unwrap();
    let before = rt.settings.clone();
    let path = rt.dirs.profile_path(&id);
    let bytes = std::fs::read(&path).unwrap();
    std::fs::remove_file(&rt.dirs.settings_json).unwrap();
    std::fs::create_dir(&rt.dirs.settings_json).unwrap();

    let mut response = remote_profile(unix_now());
    response.body = YAML.replace("Tokyo 01", "New name");
    let download = Download::Profile {
        name: "New subscription".into(),
        url: "https://example.invalid/new".into(),
        result: Ok(response),
    };
    rt.subscriptions.start(
        SubscriptionRequest::Edit(id.clone()),
        async move { download },
    );
    finish_download_at(&mut rt, unix_now()).await;

    assert_eq!(rt.settings, before);
    assert_eq!(std::fs::read(path).unwrap(), bytes);
    assert_eq!(read_local_profile_source(&rt.dirs, &id), Some(original));
    assert_eq!(
        rt.keychain.load(&format!("subscription:{id}")).unwrap(),
        None
    );
    let replies: Vec<_> = events
        .try_iter()
        .filter_map(|event| match event {
            BackendEvent::SubscriptionEditFinished { id, ok, error } => Some((id, ok, error)),
            _ => None,
        })
        .collect();
    assert_eq!(
        replies,
        [(id, false, Some("保存或应用订阅配置失败".into()))]
    );
}

#[tokio::test]
async fn shutdown_before_validation_discards_every_download_without_touching_existing_sources() {
    let (_temp, mut rt, events) = fixture();
    let id = "remote";
    let url = "https://example.invalid/original";
    rt.settings.subscriptions.push(SubscriptionMeta {
        id: id.into(),
        name: "Saved".into(),
        kind: SubscriptionKind::Remote,
        ..Default::default()
    });
    rt.keychain.store("subscription:remote", url).unwrap();
    let saved = rt.settings.clone();
    let path = rt.dirs.profile_path(id);
    std::fs::write(&path, "original").unwrap();
    let now = unix_now();
    rt.shutdown.cancel();
    for (request, download) in [
        (
            SubscriptionRequest::Import(None),
            Download::Profile {
                name: "Imported".into(),
                url: url.into(),
                result: Ok(remote_profile(now)),
            },
        ),
        (
            SubscriptionRequest::Refresh(id.into()),
            Download::Profile {
                name: String::new(),
                url: String::new(),
                result: Ok(remote_profile(now)),
            },
        ),
        (
            SubscriptionRequest::Edit(id.into()),
            Download::Profile {
                name: "Replacement".into(),
                url: "https://example.invalid/changed".into(),
                result: Ok(remote_profile(now)),
            },
        ),
    ] {
        let candidate = rt.dirs.root.join("config.candidate.yaml");
        std::fs::write(&candidate, "temporary").unwrap();
        rt.subscriptions.start(request, async move { download });
        finish_download_at(&mut rt, now).await;
        assert!(!candidate.exists());
        assert_eq!(rt.settings, saved);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "original");
        assert_eq!(
            rt.keychain.load("subscription:remote").unwrap().as_deref(),
            Some(url)
        );
        assert!(drain_events(&events).is_empty());
    }
}

#[tokio::test]
async fn switch_only_commits_selection_after_settings_save_and_keeps_queued_imports_on_failure() {
    for fail in [true, false] {
        let (_temp, mut rt, events) = fixture();
        preview(&mut rt, &events, 76, YAML).await.unwrap();
        let id = confirm(&mut rt, &events, 76, false).await.unwrap();
        let previous = rt.settings.clone();
        std::fs::write(&rt.dirs.config_yaml, "previous").unwrap();
        if fail {
            std::fs::remove_file(&rt.dirs.settings_json).unwrap();
            std::fs::create_dir(&rt.dirs.settings_json).unwrap();
        }
        rt.subscriptions
            .start(SubscriptionRequest::Import(None), async {
                Download::Profile {
                    name: "waiting".into(),
                    url: String::new(),
                    result: Ok(remote_profile(unix_now())),
                }
            });
        rt.handle_command(UiCommand::SwitchSubscription(id.clone()))
            .await;
        let result = rt.subscriptions.tasks.join_next_with_id().await.unwrap();
        assert_eq!(
            rt.subscriptions
                .complete(result, &rt.emit)
                .unwrap()
                .activate,
            fail
        );
        let replies: Vec<_> = events
            .try_iter()
            .filter_map(|event| match event {
                BackendEvent::Settings(_) => Some("settings"),
                BackendEvent::Subscriptions(_, selected) => {
                    assert_eq!(selected.as_ref(), (!fail).then_some(&id));
                    Some("subscriptions")
                }
                BackendEvent::Toast(t) if t.title == "保存设置失败，已撤销变更" => {
                    Some("failed")
                }
                BackendEvent::Toast(t) if t.title == "已切换订阅" => Some("switched"),
                _ => None,
            })
            .collect();
        if fail {
            assert_eq!(rt.settings, previous);
            assert_eq!(
                std::fs::read_to_string(&rt.dirs.config_yaml).unwrap(),
                "previous"
            );
            assert_eq!(replies, ["failed", "subscriptions"]);
        } else {
            assert_eq!(rt.settings.active_subscription_id, Some(id));
            assert_eq!(replies, ["settings", "subscriptions", "switched"]);
        }
        assert!(!rt.dirs.root.join("config.candidate.yaml").exists());
    }
}
