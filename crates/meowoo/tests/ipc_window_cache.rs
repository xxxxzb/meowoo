#![allow(clippy::unwrap_used)]

use std::sync::mpsc;
use std::time::Duration;

use meowoo::ipc::{IpcServerConfig, connect_ui_session, spawn_ipc_server};
use meowoo_model::{
    AppState, BackendEvent, ConnectionEntry, ConnectionsSnapshot, Page, StatisticsSnapshot,
    SubscriptionKind, SubscriptionMeta, SystemProxyState, ThemePreference,
    TrafficAccountingSummary, TrafficSample, UiCommand,
};

const TIMEOUT: Duration = Duration::from_secs(3);

fn foreground_events(state: &AppState) -> [BackendEvent; 6] {
    [
        BackendEvent::Connections(state.connections.clone()),
        BackendEvent::LogsBatch(state.logs.iter().cloned().collect()),
        BackendEvent::DnsResults(state.dns_results.clone()),
        BackendEvent::DnsQueryAnswer(state.dns_answer.clone().unwrap()),
        BackendEvent::RuleProviders(state.rule_providers.clone()),
        BackendEvent::Statistics(StatisticsSnapshot {
            proxies: [("node".into(), Default::default())].into(),
            ..Default::default()
        }),
    ]
}

fn assert_loaded(state: &AppState, fixture: &AppState) {
    assert!(!state.connections.connections.is_empty());
    assert!(!state.logs.is_empty());
    assert_eq!(state.dns_results, fixture.dns_results);
    assert_eq!(state.dns_answer, fixture.dns_answer);
    assert_eq!(state.rule_providers, fixture.rule_providers);
    assert!(state.statistics.proxies.contains_key("node"));
}

fn assert_released(state: &AppState) {
    assert!(state.connections.connections.is_empty());
    assert!(state.logs.is_empty());
    assert!(state.dns_results.is_empty());
    assert!(state.dns_answer.is_none());
    assert!(state.rule_providers.providers.is_empty());
    assert!(state.statistics.proxies.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn last_window_releases_tables_until_reconnect_without_interrupting_tray() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("ui.sock");
    let (tx, rx) = mpsc::sync_channel(8);
    let fixture = AppState::demo_fixture(ThemePreference::Dark, true);
    let mut initial = fixture.clone();
    initial.page = Page::Dns;
    initial.release_transient_buffers();
    let server = spawn_ipc_server(IpcServerConfig::new(socket.clone()), initial, tx, None).unwrap();

    for event in foreground_events(&fixture) {
        server.publish_event(event);
    }
    let first = connect_ui_session(&socket).unwrap();
    assert_eq!(first.initial_state.page, Page::Dns);
    assert_loaded(&first.initial_state, &fixture);

    let second = connect_ui_session(&socket).unwrap();
    first.disconnect_and_join();
    tokio::time::timeout(TIMEOUT, async {
        while server.connected_ui_count() != 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_loaded(&server.state_snapshot(), &fixture);
    let menu = server.tray_menu_snapshot().unwrap();
    let rates = server.tray_traffic_snapshot();
    second.disconnect_and_join();
    assert_eq!(
        rx.recv_timeout(TIMEOUT).unwrap(),
        UiCommand::SetUiVisibility {
            main_visible: false,
            popover_visible: false,
        }
    );
    assert_released(&server.state_snapshot());
    assert_eq!(server.tray_menu_snapshot().unwrap(), menu);
    assert_eq!(server.tray_traffic_snapshot(), rates);

    server.publish_event(BackendEvent::Traffic(TrafficSample {
        up: 321,
        down: 654,
        up_total: 8_000_000_000,
        down_total: 9_000_000_000,
    }));
    let summary = TrafficAccountingSummary {
        hourly_bucket_count: 12,
        ..Default::default()
    };
    server.publish_event(BackendEvent::TrafficAccounting(Box::new(summary.clone())));
    for event in foreground_events(&fixture) {
        server.publish_event(event);
    }
    let hidden = server.state_snapshot();
    assert_released(&hidden);
    assert_eq!(hidden.traffic_accounting, summary);
    assert_eq!(hidden.session_down_bytes, 9_000_000_000);
    assert_eq!(hidden.session_up_bytes, 8_000_000_000);
    assert_eq!(server.tray_traffic_snapshot(), (true, 321, 654));

    let reopened = connect_ui_session(&socket).unwrap();
    assert_released(&reopened.initial_state);
    assert_eq!(reopened.initial_state.page, Page::Dns);
    let mut state = reopened.initial_state.clone();
    for event in foreground_events(&fixture) {
        server.publish_event(event);
        state.apply_event(reopened.event_rx.recv_timeout(TIMEOUT).unwrap());
    }
    assert_loaded(&state, &fixture);
    assert_loaded(&server.state_snapshot(), &fixture);
    reopened.disconnect_and_join();
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn late_traffic_cannot_restore_stale_rates_during_hibernation() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("ui.sock");
    let (tx, rx) = mpsc::sync_channel(8);
    let initial = AppState::demo_fixture(ThemePreference::Dark, true);
    let server = spawn_ipc_server(IpcServerConfig::new(socket.clone()), initial, tx, None).unwrap();
    connect_ui_session(&socket).unwrap().disconnect_and_join();
    rx.recv_timeout(TIMEOUT).unwrap();
    server.publish_event(BackendEvent::SystemProxy(SystemProxyState::Off));
    server.publish_event(BackendEvent::Traffic(TrafficSample {
        down: 500,
        up: 200,
        ..Default::default()
    }));
    server.publish_event(BackendEvent::SystemProxy(SystemProxyState::Ours {
        port: 7890,
    }));
    assert_eq!(server.tray_traffic_snapshot(), (true, 0, 0));
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn last_disconnect_preserves_only_scoped_weighted_usage_until_next_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("ui.sock");
    let (tx, rx) = mpsc::sync_channel(8);
    let mut initial = AppState::default();
    for id in ["local", "other"] {
        initial.settings.subscriptions.push(SubscriptionMeta {
            id: id.into(),
            kind: SubscriptionKind::LocalFile,
            ..Default::default()
        });
        initial.settings.usage_estimate_mut(Some(id)).quota_bytes = Some(200 << 30);
    }
    initial.settings.active_subscription_id = Some("local".into());
    let server = spawn_ipc_server(IpcServerConfig::new(socket.clone()), initial, tx, None).unwrap();
    let client = connect_ui_session(&socket).unwrap();
    server.publish_event(BackendEvent::Connections(ConnectionsSnapshot {
        connections: vec![ConnectionEntry {
            id: "private-connection".into(),
            upload: 200_000_000,
            download: 800_000_000,
            chains: vec!["private-node 2x".into(), "group".into()],
            ..Default::default()
        }],
        ..Default::default()
    }));
    client.event_rx.recv_timeout(TIMEOUT).unwrap();
    let line = server.tray_menu_snapshot().unwrap().quick.usage_line;
    client.disconnect_and_join();
    rx.recv_timeout(TIMEOUT).unwrap();
    assert_eq!(server.tray_menu_snapshot().unwrap().quick.usage_line, line);

    let reopened = connect_ui_session(&socket).unwrap();
    let mut state = reopened.initial_state.clone();
    assert!(!serde_json::to_string(&state).unwrap().contains("private-"));
    let usage = state.resolved_active_subscription_usage();
    assert_eq!(usage.raw_proxy_bytes, 1_000_000_000);
    assert_eq!(usage.used_bytes, 2_000_000_000);
    assert!(usage.node_breakdown.is_empty());
    state.release_transient_buffers();
    assert_eq!(
        state
            .popover_snapshot()
            .resolved_active_subscription_usage()
            .used_bytes,
        usage.used_bytes
    );
    state.stats.selected_subscription_id = Some("other".into());
    assert_eq!(state.resolved_stats_usage().used_bytes, 0);
    state.apply_event(BackendEvent::Subscriptions(
        state.settings.subscriptions.clone(),
        Some("other".into()),
    ));
    assert_eq!(state.resolved_active_subscription_usage().used_bytes, 0);

    server.publish_event(BackendEvent::Connections(ConnectionsSnapshot::default()));
    assert_eq!(
        server
            .state_snapshot()
            .resolved_active_subscription_usage()
            .used_bytes,
        0
    );
    reopened.disconnect_and_join();
    server.shutdown().await;
}

#[test]
fn both_subscription_switch_events_discard_dns_answers() {
    let mut state = AppState::demo_fixture(ThemePreference::Dark, true);
    let answer = state.dns_answer.clone().unwrap();
    let subscriptions = state.settings.subscriptions.clone();
    state.apply_event(BackendEvent::Subscriptions(
        subscriptions,
        Some("backup-local".into()),
    ));
    assert!(state.dns_answer.is_none());

    state.apply_event(BackendEvent::DnsQueryAnswer(answer));
    let mut settings = state.settings.clone();
    settings.active_subscription_id = Some("nebula".into());
    state.apply_event(BackendEvent::Settings(Box::new(settings)));
    assert!(state.dns_answer.is_none());
}
