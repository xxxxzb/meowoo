use super::*;

fn assert_overview_starts_with(rt: &Runtime<UiState>, card: &str) {
    let page = rt.presented("page-Overview").unwrap().0;
    let first = rt.presented(card).unwrap().0;
    assert_eq!(first[1] - page[1], 24.0);
    let texts = texts_under_key(rt, "page-Overview").join("");
    for label in ["复制代理地址", "网站诊断", "截图隐私"] {
        assert!(!texts.contains(label), "{label}");
    }
}

fn assert_dual_memory_geometry(rt: &Runtime<UiState>, label: &str) {
    let ([cx, cy, cw, ch], _) = rt
        .presented("ov-mem-cell")
        .unwrap_or_else(|| panic!("{label}: missing ov-mem-cell"));
    let ([tx, _ty, tw, _th], _) = rt
        .presented("ov-mem-total")
        .unwrap_or_else(|| panic!("{label}: missing ov-mem-total"));
    let ([px, _py, pw, _ph], _) = rt
        .presented("ov-mem-peak")
        .unwrap_or_else(|| panic!("{label}: missing ov-mem-peak"));
    let ([clx, cly, clw, clh], _) = rt
        .presented("ov-mem-client")
        .unwrap_or_else(|| panic!("{label}: missing ov-mem-client"));
    let ([cox, coy, cow, coh], _) = rt
        .presented("ov-mem-core")
        .unwrap_or_else(|| panic!("{label}: missing ov-mem-core"));

    let cell_right = cx + cw;
    let cell_bottom = cy + ch;
    assert!(
        tx + tw <= px + 0.5,
        "{label}: ov-mem-total ({tx}+{tw}) overlaps ov-mem-peak ({px})"
    );
    assert!(
        px + pw <= cell_right - 18.0,
        "{label}: ov-mem-peak overflows 292pt column right padding (peak_right={}, cell_right={cell_right})",
        px + pw
    );
    assert!(
        (cly - coy).abs() < 4.0,
        "{label}: client/core breakdown wrapped onto different lines (client_y={cly}, core_y={coy})"
    );
    assert!(
        clx + clw < cox,
        "{label}: ov-mem-client ({clx}+{clw}) collides with ov-mem-core ({cox})"
    );
    assert!(
        cox + cow <= cell_right - 18.0,
        "{label}: ov-mem-core overflows 292pt column right padding (core_right={}, cell_right={cell_right})",
        cox + cow
    );
    assert!(
        cly + clh <= cell_bottom + 1.0 && coy + coh <= cell_bottom + 1.0,
        "{label}: breakdown overflows cell bottom (client_bottom={}, core_bottom={}, cell_bottom={cell_bottom})",
        cly + clh,
        coy + coh
    );
}

#[test]
fn overview_dual_memory_fits_292pt_column_across_sizes_themes_and_large_values() {
    let cases = [
        (
            "default-dark-1280",
            ThemePreference::Dark,
            (1280.0, 820.0),
            None,
        ),
        (
            "default-light-1280",
            ThemePreference::Light,
            (1280.0, 820.0),
            None,
        ),
        ("min-dark-960", ThemePreference::Dark, (960.0, 640.0), None),
        (
            "min-light-960",
            ThemePreference::Light,
            (960.0, 640.0),
            None,
        ),
        (
            "tiny-bytes-kb-960",
            ThemePreference::Dark,
            (960.0, 640.0),
            Some((512u64, 983_040u64, 983_552u64)),
        ),
        (
            "hundreds-mb-960",
            ThemePreference::Dark,
            (960.0, 640.0),
            Some((450_887_680u64, 256_901_120u64, 780_000_000u64)),
        ),
        (
            "multi-gb-960",
            ThemePreference::Light,
            (960.0, 640.0),
            Some((1_331_439_861u64, 1_127_428_915u64, 2_684_354_560u64)),
        ),
        (
            "over-10gb-960",
            ThemePreference::Dark,
            (960.0, 640.0),
            Some((13_250_000_000u64, 11_005_853_696u64, 25_000_000_000u64)),
        ),
    ];

    for (label, theme, size, custom_mem) in cases {
        let mut app = AppState::demo_fixture(theme, false);
        app.page = Page::Overview;
        if let Some((client, core, peak)) = custom_mem {
            app.client_memory_bytes = Some(client);
            app.core_memory_bytes = Some(core);
            app.memory_peak_bytes = peak;
        }
        let mut rt = Runtime::new(
            UiState::new(app, None),
            shell::view,
            size,
            Env::new(theme == ThemePreference::Dark, 2.0),
        );
        rt.frame(0.0);
        assert_dual_memory_geometry(&rt, label);
    }
}

#[test]
fn overview_dual_memory_updates_on_core_stop_while_keeping_client_and_peak() {
    let (cmd_tx, _cmd_rx) = mpsc::sync_channel::<UiCommand>(16);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(16);
    let bridge = UiBridge {
        command_tx: cmd_tx,
        event_rx: ev_rx,
        on_waker_ready: None,
        on_ready: None,
        on_quit: None,
    };

    let mut app = AppState::default();
    app.settings.subscriptions = AppState::demo_fixture(ThemePreference::Dark, false)
        .settings
        .subscriptions;
    let mut rt = Runtime::new(
        UiState::new(app, Some(bridge)),
        shell::view,
        (960.0, 640.0),
        Env::new(true, 2.0),
    );
    rt.frame(0.0);
    assert_dual_memory_geometry(&rt, "initial-placeholder");
    assert_eq!(texts_under_key(&rt, "ov-mem-total"), vec!["—"]);
    assert_eq!(texts_under_key(&rt, "ov-mem-peak"), vec!["峰值 —"]);
    assert_eq!(texts_under_key(&rt, "ov-mem-client"), vec!["界面", "—"]);
    assert_eq!(texts_under_key(&rt, "ov-mem-core"), vec!["内核", "—"]);

    ev_tx
        .send(BackendEvent::CoreStatus(CoreStatus::Running {
            version: "0.30.0".into(),
            pid: Some(4242),
            started_at_unix: 1_764_640_000,
            under_helper: false,
        }))
        .expect("send running");
    ev_tx
        .send(BackendEvent::ProcessMemory(ProcessMemorySnapshot {
            client_bytes: Some(94_162_125),
            core_bytes: Some(9_227_469),
        }))
        .expect("send running dual memory");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    rt.frame(0.05);
    assert_eq!(rt.state.app.client_memory_bytes, Some(94_162_125));
    assert_eq!(rt.state.app.core_memory_bytes, Some(9_227_469));
    assert_eq!(rt.state.app.memory_peak_bytes, 94_162_125 + 9_227_469);
    assert_dual_memory_geometry(&rt, "live-running");
    assert_eq!(texts_under_key(&rt, "ov-mem-total"), vec!["98.6", "MB"]);
    assert_eq!(texts_under_key(&rt, "ov-mem-peak"), vec!["峰值 98.6 MB"]);
    assert_eq!(
        texts_under_key(&rt, "ov-mem-client"),
        vec!["界面", "89.8 MB"]
    );
    assert_eq!(texts_under_key(&rt, "ov-mem-core"), vec!["内核", "8.8 MB"]);

    ev_tx
        .send(BackendEvent::CoreStatus(CoreStatus::Stopped))
        .expect("send stopped");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    rt.frame(0.10);
    assert_eq!(rt.state.app.client_memory_bytes, Some(94_162_125));
    assert_eq!(rt.state.app.core_memory_bytes, None);
    assert!(rt.state.app.memory_peak_bytes >= rt.state.app.total_memory_bytes());
    assert_dual_memory_geometry(&rt, "core-stopped");
    assert_eq!(texts_under_key(&rt, "ov-mem-total"), vec!["89.8", "MB"]);
    assert_eq!(texts_under_key(&rt, "ov-mem-peak"), vec!["峰值 98.6 MB"]);
    assert_eq!(
        texts_under_key(&rt, "ov-mem-client"),
        vec!["界面", "89.8 MB"]
    );
    assert_eq!(texts_under_key(&rt, "ov-mem-core"), vec!["内核", "—"]);
}

#[test]
fn overview_exit_card_shows_placeholder_without_samples_and_real_stability_after_delay_tests() {
    let (cmd_tx, _cmd_rx) = mpsc::sync_channel::<UiCommand>(16);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(16);
    let bridge = UiBridge {
        command_tx: cmd_tx,
        event_rx: ev_rx,
        on_waker_ready: None,
        on_ready: None,
        on_quit: None,
    };

    let mut rt = Runtime::new(
        UiState::new(AppState::default(), Some(bridge)),
        shell::view,
        (1280.0, 820.0),
        Env::new(true, 2.0),
    );
    rt.frame(0.0);

    // 1. Fresh non-demo state before core startup: no fabricated 99.8%, no fake 0.30.0 version, no fake "最近 1 小时".
    assert_overview_starts_with(&rt, "ov-welcome");
    assert!(rt.find("ov-add-sub").is_some());
    assert!(rt.find("ov-traffic-chart").is_none());
    let all_initial_texts: Vec<String> = rt
        .elements()
        .into_iter()
        .filter(|el| !el.exiting)
        .filter_map(|el| el.text)
        .collect();
    assert!(
        !all_initial_texts.iter().any(|t| t.contains("99.8%")),
        "initial overview must never render hardcoded 99.8%: {all_initial_texts:?}"
    );
    assert!(
        !all_initial_texts.iter().any(|t| t.contains("0.30.0")),
        "stopped core must never fabricate version 0.30.0: {all_initial_texts:?}"
    );
    assert!(
        !all_initial_texts.iter().any(|t| t.contains("最近 1 小时")),
        "rule hits card must use real session scope rather than fabricated 1-hour window"
    );

    // 2. Real core starts with 0 traffic and an untested proxy exit node.
    let mut snap = ProxiesSnapshot::default();
    snap.proxies.insert(
        "DIRECT".into(),
        ProxyNode {
            name: "DIRECT".into(),
            proxy_type: "Direct".into(),
            alive: true,
            ..Default::default()
        },
    );
    snap.proxies.insert(
        "东京 01".into(),
        ProxyNode {
            name: "东京 01".into(),
            proxy_type: "VLESS".into(),
            alive: true,
            udp: true,
            ..Default::default()
        },
    );
    snap.proxies.insert(
        "节点选择".into(),
        ProxyNode {
            name: "节点选择".into(),
            proxy_type: "Selector".into(),
            alive: true,
            all: Some(vec!["东京 01".into(), "DIRECT".into()]),
            now: Some("东京 01".into()),
            ..Default::default()
        },
    );
    ev_tx
        .send(BackendEvent::CoreStatus(CoreStatus::Running {
            version: "0.31.0".into(),
            pid: Some(4242),
            started_at_unix: 1_764_640_000,
            under_helper: false,
        }))
        .expect("send core running");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
        assert!(s.app.core_is_serving());
        assert!(s.should_schedule_poll_timer());
        assert!(!s.should_animate_traffic_wave());
    });
    rt.frame(0.025);
    assert_overview_starts_with(&rt, "ov-welcome");
    assert!(rt.find("ov-traffic-chart").is_none());
    ev_tx
        .send(BackendEvent::Proxies(snap.clone()))
        .expect("send untested proxies");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
        assert!(s.should_animate_traffic_wave());
    });
    rt.frame(0.05);
    assert_overview_starts_with(&rt, "ov-traffic-card");
    assert!(rt.find("ov-traffic-chart").is_some());

    assert_eq!(
        texts_under_key(&rt, "ov-exit-stability"),
        vec!["稳定性", "观察中"]
    );
    assert!(
        !rt.elements()
            .into_iter()
            .filter(|el| !el.exiting)
            .filter_map(|el| el.text)
            .any(|t| t.contains("99.8%")),
        "running untested core must never display hardcoded 99.8%"
    );

    // 3. After real delay-test history arrives (3 passes + 1 timeout = 75%) and exit IP resolves.
    let sample = |delay: u16| DelayHistoryEntry {
        time: "2026-12-03T00:00:00Z".into(),
        delay,
    };
    if let Some(node) = snap.proxies.get_mut("东京 01") {
        node.delay = Some(46);
        node.history = vec![sample(44), sample(0), sample(48), sample(46)];
    }
    ev_tx
        .send(BackendEvent::Proxies(snap.clone()))
        .expect("send tested proxies");
    ev_tx.send(BackendEvent::ExitChecking(1)).unwrap();
    ev_tx
        .send(BackendEvent::ExitIp {
            request: 1,
            checked_at: 42,
            country: None,
            ip: Some("198.51.100.42".into()),
            location: Some("日本 · 东京".into()),
        })
        .expect("send exit ip");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    rt.frame(0.10);

    assert_eq!(
        texts_under_key(&rt, "ov-exit-ip"),
        vec!["出口 IP", "198.51.100.42"]
    );
    assert_eq!(
        texts_under_key(&rt, "ov-exit-location"),
        vec!["所在地", "日本 · 东京"]
    );
    assert_eq!(
        texts_under_key(&rt, "ov-exit-stability"),
        vec!["稳定性 · 测速", "75%"]
    );

    // 4. Switching primary selector to built-in DIRECT resets stability back to "—".
    if let Some(group) = snap.proxies.get_mut("节点选择") {
        group.now = Some("DIRECT".into());
    }
    ev_tx
        .send(BackendEvent::Proxies(snap))
        .expect("send direct proxies");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    rt.frame(0.15);

    assert_eq!(
        texts_under_key(&rt, "ov-exit-stability"),
        vec!["稳定性", "—"]
    );
}

#[test]
fn overview_exit_stability_tracks_current_node_traffic_and_dial_failures_only() {
    use meowoo_model::{LogEntry, StatisticsSnapshot};

    let (cmd_tx, _cmd_rx) = mpsc::sync_channel(16);
    let (ev_tx, ev_rx) = mpsc::sync_channel(16);
    let bridge = UiBridge {
        command_tx: cmd_tx,
        event_rx: ev_rx,
        on_waker_ready: None,
        on_ready: None,
        on_quit: None,
    };
    let app = AppState::demo_fixture(ThemePreference::Light, false);
    let mut ui = UiState::new(app, Some(bridge));
    ui.logs.frozen = Some(ui.app.logs.clone());
    let mut proxies = ui.app.proxies.clone();
    let mut rt = Runtime::new(ui, shell::view, (960.0, 640.0), Env::new(false, 2.0));
    rt.frame(0.0);
    let mut stats = StatisticsSnapshot::default();
    let mut send = |event, time, expected: [&str; 2]| {
        ev_tx.send(event).expect("send backend event");
        rt.update(|state, _| assert!(state.drain_backend_events()));
        rt.frame(time);
        assert_eq!(texts_under_key(&rt, "ov-exit-stability"), expected);
    };
    let history = ["稳定性 · 测速", "100%"];
    let flowing = ["稳定性 · 5 分钟", "通畅"];
    stats.proxies.entry("东京 03".into()).or_default().download = 1024;
    send(BackendEvent::Statistics(stats.clone()), 0.1, history);
    stats.proxies.entry("DIRECT".into()).or_default().download = 2048;
    send(BackendEvent::Statistics(stats.clone()), 0.2, history);
    stats.proxies.entry("东京 03".into()).or_default().download += 1;
    send(BackendEvent::Statistics(stats), 0.3, flowing);
    let warning = |message: &str| LogEntry {
        level: LogLevel::Warning,
        message: message.into(),
        ..Default::default()
    };
    send(
        BackendEvent::LogsBatch(vec![
            warning("Tun example.org:443 dial error using Direct → DIRECT: timed out"),
            warning("Tun example.org:443 dial error using AI → 东京 030: timed out"),
            warning("recv_loop task error: Connection reset by peer"),
            warning("No SYNACK within 3s of open_stream – closing session"),
        ]),
        0.4,
        flowing,
    );
    send(
        BackendEvent::LogsBatch(vec![
            warning("HTTPS example.org:443 dial error using AI → 东京 03: IO error: timed out"),
            warning("Socks5 example.org:443 dial error using Final → 东京 03: timed out"),
        ]),
        0.5,
        ["稳定性 · 5 分钟", "失败 2 次"],
    );
    proxies.proxies.get_mut("节点选择").unwrap().now = Some("DIRECT".into());
    send(BackendEvent::Proxies(proxies), 0.6, ["稳定性", "—"]);
}

#[test]
fn overview_exit_stability_expires_samples_and_resets_on_core_or_subscription_changes() {
    use crate::exit_stability::{ExitStability, Observation};
    use meowoo_model::{LogEntry, StatisticsSnapshot};

    let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
    let mut monitor = ExitStability::default();
    let failure = BackendEvent::LogsBatch(vec![LogEntry {
        level: LogLevel::Warning,
        message: "Tun example.org:443 dial error using AI → 东京 03: timed out".into(),
        ..Default::default()
    }]);
    monitor.observe(&app, &failure, 10);
    monitor.observe(&app, &failure, 10);
    let mut stats = StatisticsSnapshot::default();
    monitor.observe(&app, &BackendEvent::Statistics(stats.clone()), 18);
    stats.proxies.entry("东京 03".into()).or_default().download = 2;
    monitor.observe(&app, &BackendEvent::Statistics(stats), 20);
    assert!(!monitor.expire(309));
    assert_eq!(
        monitor.status(&app, "东京 03"),
        Some(Observation::Failures(2))
    );
    assert!(monitor.expire(310));
    assert_eq!(monitor.status(&app, "东京 03"), Some(Observation::Flowing));
    assert!(monitor.expire(320));
    assert_eq!(monitor.status(&app, "东京 03"), Some(Observation::Waiting));
    for event in [
        BackendEvent::CoreStatus(CoreStatus::Stopped),
        BackendEvent::Subscriptions(Vec::new(), Some("other".into())),
    ] {
        monitor.observe(&app, &failure, 330);
        monitor.observe(&app, &event, 331);
        assert_eq!(monitor.status(&app, "东京 03"), Some(Observation::Waiting));
    }
    app.settings.log_level = LogLevel::Error;
    assert_eq!(monitor.status(&app, "东京 03"), None);
}

#[test]
fn overview_exit_stability_uses_exact_routes_and_source_time_across_midnight() {
    use crate::exit_stability::{ExitStability, Observation};
    use meowoo_model::LogEntry;

    let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
    let mut monitor = ExitStability::default();
    let node = "中转 → 东京 03: 专线";
    app.proxies.proxies.insert(
        node.into(),
        ProxyNode {
            name: node.into(),
            proxy_type: "Trojan".into(),
            ..Default::default()
        },
    );
    let failure = |route: &str, module: &str, timestamp: &str| LogEntry {
        level: LogLevel::Error,
        timestamp: timestamp.into(),
        module: module.into(),
        message: format!("Tun example.org:443 dial error using {route}: IO error: timed out"),
        ..Default::default()
    };
    let midnight = 1_767_225_600;
    let mut entries = vec![
        failure("东京 03: 国内直连 → DIRECT", "core", "23:59:59"),
        failure("AI → 东京 03", "Session", "23:59:59"),
        failure("AI → 东京 03", "core", "2025-12-31T23:54:59Z"),
        failure("AI → 东京 03", "core", "23:54:59.999"),
        failure(&format!("AI → {node}"), "core", "23:59:59"),
    ];
    monitor.observe(&app, &BackendEvent::LogsBatch(entries.clone()), midnight);
    assert_eq!(monitor.status(&app, "东京 03"), Some(Observation::Waiting));
    app.proxies.proxies.get_mut("节点选择").unwrap().now = Some(node.into());
    app.settings.log_level = LogLevel::Error;
    entries.push(failure(node, "core", "00:00:01"));
    monitor.observe(&app, &BackendEvent::LogsBatch(entries), midnight + 1);
    assert_eq!(monitor.status(&app, node), Some(Observation::Failures(2)));
    monitor.expire(midnight);
    assert_eq!(monitor.status(&app, node), Some(Observation::Failures(1)));
    monitor.expire(midnight + 299);
    assert_eq!(monitor.status(&app, node), None);
}

#[test]
fn overview_exit_stability_discards_old_baselines_and_optimistic_subscription_state() {
    use crate::exit_stability::Observation;
    use meowoo_model::StatisticsSnapshot;

    let mut state = UiState::new(AppState::demo_fixture(ThemePreference::Light, false), None);
    let stats = |download| {
        let mut snapshot = StatisticsSnapshot::default();
        snapshot
            .proxies
            .entry("东京 03".into())
            .or_default()
            .download = download;
        BackendEvent::Statistics(snapshot)
    };
    let status = |state: &UiState| state.exit_stability.status(&state.app, "东京 03");
    state.exit_stability.observe(&state.app, &stats(10), 0);
    state.exit_stability.observe(&state.app, &stats(20), 301);
    assert_eq!(status(&state), Some(Observation::Waiting));
    state.exit_stability.observe(&state.app, &stats(30), 302);
    assert_eq!(status(&state), Some(Observation::Flowing));
    state.dispatch(UiCommand::SwitchSubscription("backup-local".into()));
    state.exit_stability.observe(&state.app, &stats(40), 303);
    assert_eq!(status(&state), Some(Observation::Waiting));
    state.exit_stability.observe(&state.app, &stats(50), 304);
    assert_eq!(status(&state), Some(Observation::Flowing));
    state.dispatch(UiCommand::DeleteSubscription("backup-local".into()));
    assert_eq!(status(&state), Some(Observation::Waiting));

    for second in (400..720).step_by(4) {
        state.exit_stability.observe(
            &state.app,
            &BackendEvent::Statistics(StatisticsSnapshot::default()),
            second,
        );
    }
    state.exit_stability.observe(&state.app, &stats(60), 720);
    assert_eq!(status(&state), Some(Observation::Flowing));
}

#[test]
fn overview_exit_stability_ignores_queued_samples_before_subscription_confirmation() {
    use crate::exit_stability::Observation;
    use meowoo_model::{LogEntry, StatisticsSnapshot};

    let (command_tx, _commands) = mpsc::sync_channel(4);
    let (events, event_rx) = mpsc::sync_channel(8);
    let bridge = UiBridge {
        command_tx,
        event_rx,
        on_waker_ready: None,
        on_ready: None,
        on_quit: None,
    };
    let mut state = UiState::new(
        AppState::demo_fixture(ThemePreference::Dark, false),
        Some(bridge),
    );
    let stats = |download| {
        let mut snapshot = StatisticsSnapshot::default();
        snapshot
            .proxies
            .entry("东京 03".into())
            .or_default()
            .download = download;
        BackendEvent::Statistics(snapshot)
    };
    let failed = BackendEvent::LogsBatch(vec![LogEntry {
        level: LogLevel::Warning,
        message: "Tun example.org:443 dial error using AI → 东京 03: timed out".into(),
        ..Default::default()
    }]);
    events.send(failed.clone()).unwrap();
    events.send(stats(10)).unwrap();
    state.dispatch(UiCommand::SwitchSubscription("backup-local".into()));
    assert!(state.drain_backend_events());
    events
        .send(BackendEvent::Settings(Box::new(state.app.settings.clone())))
        .unwrap();
    events.send(stats(20)).unwrap();
    events.send(stats(30)).unwrap();
    assert!(state.drain_backend_events());
    let status = |state: &UiState| state.exit_stability.status(&state.app, "东京 03");
    assert_eq!(status(&state), Some(Observation::Waiting));
    events.send(failed).unwrap();
    assert!(state.drain_backend_events());
    assert_eq!(status(&state), Some(Observation::Failures(1)));
}

#[test]
fn sidebar_waits_for_confirmed_port_and_proxy_poll_does_not_clear_import_error() {
    let (mut rt, _rx, tx) = make_event_runtime(Page::Overview);
    rt.update(|s, _| {
        s.app.active_port = None;
        s.subscriptions.import_error = Some("请修正订阅地址".into());
    });
    rt.frame(0.1);
    assert_overview_starts_with(&rt, "ov-traffic-card");
    assert!(rt.find("sb-port").is_none());
    tx.send(BackendEvent::Proxies(rt.state.app.proxies.clone()))
        .unwrap();
    tx.send(BackendEvent::ActivePort(Port::try_new(15432).unwrap()))
        .unwrap();
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    rt.frame(0.3);
    assert_overview_starts_with(&rt, "ov-traffic-card");
    assert_eq!(texts_under_key(&rt, "sb-port"), ["监听端口 15432"]);
    assert!(rt.state.subscriptions.import_error.is_some());
}

#[test]
fn delayed_probe_start_and_result_cannot_cross_selection_or_profile_reload() {
    let (mut rt, _rx, tx) = make_event_runtime(Page::Overview);
    let finish = |request| BackendEvent::ExitIp {
        request,
        checked_at: 42,
        country: None,
        ip: Some("192.0.2.5".into()),
        location: None,
    };
    rt.update(|s, _| {
        s.app.settings.manual_exit_check = true;
        assert!(s.dispatch(UiCommand::SelectProxy {
            subscription_id: s.app.settings.active_subscription_id.clone(),
            group: "PROXY".into(),
            node: "A".into()
        }));
        assert!(s.dispatch(UiCommand::SelectProxy {
            subscription_id: s.app.settings.active_subscription_id.clone(),
            group: "PROXY".into(),
            node: "B".into()
        }));
    });
    for request in 1..=2 {
        tx.send(BackendEvent::ExitChecking(request)).unwrap();
        tx.send(finish(request)).unwrap();
        rt.update(|s, _| {
            s.drain_backend_events();
        });
        assert!(rt.state.app.exit_ip.is_none());
        tx.send(BackendEvent::RouteChanged {
            selection_complete: true,
        })
        .unwrap();
        rt.update(|s, _| {
            assert!(s.drain_backend_events());
        });
    }
    tx.send(BackendEvent::ExitChecking(3)).unwrap();
    tx.send(finish(3)).unwrap();
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
        assert!(s.app.exit_ip.is_some());
        s.site_request = Some((19, "example.test".into()));
        s.site_report = Some(Default::default());
    });
    tx.send(BackendEvent::RouteChanged {
        selection_complete: false,
    })
    .unwrap();
    tx.send(finish(3)).unwrap();
    tx.send(BackendEvent::SiteDiagnosis(
        meowoo_model::diagnosis::SiteDiagnosis {
            request: 19,
            ..Default::default()
        },
    ))
    .unwrap();
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    assert!(
        rt.state.app.exit_ip.is_none()
            && rt.state.site_request.is_none()
            && rt.state.site_report.is_none()
    );
}

#[test]
fn exit_card_keeps_hop_separators_and_independent_probe_fields() {
    let (mut rt, commands) = make_runtime(Page::Overview);
    let hops = rt.state.app.resolved_exit().route_hops;
    assert!(hops.len() >= 2);
    let texts = texts_under_key(&rt, "ov-exit-card");
    let path = hops.join(" › ");
    assert!(texts.join(" ").contains(&path));
    assert_eq!(texts.iter().filter(|t| *t == "›").count(), hops.len() - 1);

    rt.update(|s, _| {
        s.app.mode = OutboundMode::Direct;
        s.app.exit_ip = Some("203.0.113.17".into());
        s.app.exit_location = None;
        s.app.exit_checked_at = None;
        s.app.exit_pending = false;
        s.app.exit_failed = true;
    });
    rt.frame(0.2);
    assert!(
        !texts_under_key(&rt, "ov-exit-card")
            .iter()
            .any(|t| t == "›")
    );
    assert_eq!(
        texts_under_key(&rt, "ov-exit-ip"),
        ["出口 IP", "203.0.113.17"]
    );
    assert_eq!(texts_under_key(&rt, "ov-exit-location"), ["所在地", "—"]);
    assert_eq!(
        texts_under_key(&rt, "ov-probe-state"),
        ["Cloudflare · 检测失败"]
    );
    assert_eq!(texts_under_key(&rt, "ov-refresh-exit"), ["重试"]);
    click_key(&mut rt, "ov-refresh-exit", 0.3);
    assert_eq!(commands.try_recv().ok(), Some(UiCommand::RefreshExit));
}
