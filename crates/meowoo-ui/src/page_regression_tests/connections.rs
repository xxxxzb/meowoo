use super::*;

#[test]
fn connections_page_filters_opens_drawer_and_closes_all() {
    let (mut rt, cmd_rx) = make_runtime(Page::Connections);

    assert!(rt.find("page-Connections").is_some());
    assert!(rt.find("conn-drawer").is_none());

    click_key(&mut rt, "cx-proxy", 0.05);
    assert_eq!(rt.state.connections.filter, ConnectionFilter::Proxy);
    click_key(&mut rt, "cx-direct", 0.10);
    assert_eq!(rt.state.connections.filter, ConnectionFilter::Direct);
    click_key(&mut rt, "cx-all", 0.15);
    assert_eq!(rt.state.connections.filter, ConnectionFilter::All);

    click_key(&mut rt, "conn-c2", 0.20);
    assert_eq!(rt.state.connections.selected_id.as_deref(), Some("c2"));
    assert!(
        rt.find("conn-drawer").is_some(),
        "clicking conn-c2 should render conn-drawer"
    );

    rt.update(|s, _| {
        s.connections.selected_id = None;
    });
    rt.frame(0.25);
    assert!(rt.find("conn-drawer").is_none());

    let ids = rt
        .state
        .app
        .connections
        .connections
        .iter()
        .map(|c| c.id.clone())
        .collect();
    click_key(&mut rt, "cx-close-all", 0.30);
    assert!(cmd_rx.try_recv().is_err());
    rt.update(|s, _| {
        s.app
            .connections
            .connections
            .push(meowoo_model::ConnectionEntry {
                id: "late".into(),
                ..Default::default()
            })
    });
    rt.frame(0.32);
    click_key(&mut rt, "cx-confirm", 0.35);
    assert_eq!(cmd_rx.try_recv().unwrap(), UiCommand::CloseConnections(ids));
    assert_eq!(rt.state.app.connections.connections[0].id, "late");
}

#[test]
fn changing_connection_filters_cancels_pending_close_all() {
    let (mut rt, rx) = make_runtime(Page::Connections);
    let total = rt.state.app.connections.connections.len();
    click_key(&mut rt, "cx-close-all", 0.1);
    assert!(rt.find("cx-confirm").is_some());
    click_key(&mut rt, "cx-search", 0.2);
    rt.paste("chatgpt");
    rt.frame(0.3);
    assert!(rt.find("cx-confirm").is_none());
    assert!(rt.find("cx-close-matched").is_some());
    assert!(rt.find("conn-c2").is_some());
    click_key(&mut rt, "cx-close-all", 0.4);
    assert_eq!(
        rt.state
            .connections
            .confirm
            .as_ref()
            .map(|(ids, hidden)| (ids.len(), *hidden)),
        Some((total, total - 1))
    );
    click_key(&mut rt, "cx-search-clear", 0.45);
    assert!(rt.state.connections.search.text.is_empty());
    assert!(rt.state.connections.confirm.is_none());
    rt.paste("chatgpt");
    rt.frame(0.46);
    click_key(&mut rt, "cx-close-all", 0.48);
    assert!(rt.find("cx-confirm").is_some());
    click_key(&mut rt, "cx-direct", 0.5);
    assert!(rt.find("cx-confirm").is_none());
    assert!(rt.find("cx-close-matched").is_none());
    click_key(&mut rt, "cx-close-all", 0.9);
    assert!(rt.find("cx-confirm").is_some());
    click_key(&mut rt, "cx-clear-filter", 1.0);
    assert!(rt.find("cx-confirm").is_none());
    assert!(rt.find("conn-c2").is_some());
    assert_eq!(rt.state.app.connections.connections.len(), total);
    assert!(rx.try_recv().is_err());
}

#[test]
fn opening_drawer_cancels_close_all_so_one_escape_dismisses_it() {
    let (mut rt, rx) = make_runtime(Page::Connections);
    let initial_count = rt.state.app.connections.connections.len();
    click_key(&mut rt, "cx-close-all", 0.1);
    assert!(rt.find("cx-confirm").is_some());
    click_key(&mut rt, "conn-c2", 0.4);
    rt.frame(0.8);
    assert!(rt.find("conn-drawer").is_some());
    assert!(rt.find("cx-confirm").is_none());
    rt.update(|s, tx| {
        let escape = KeyEvent {
            key: Key::Escape,
            mods: Mods::default(),
        };
        assert!(on_key(s, &escape, tx));
    });
    rt.frame(1.2);
    assert!(rt.find("conn-drawer").is_none());
    assert_eq!(rt.state.app.connections.connections.len(), initial_count);
    assert!(rx.try_recv().is_err());
}

#[test]
fn connections_page_renders_non_empty_backend_snapshot_with_unresolved_ips() {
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
    app.page = Page::Connections;
    let mut rt = Runtime::new(
        UiState::new(app, Some(bridge)),
        shell::view,
        (1280.0, 820.0),
        Env::new(true, 2.0),
    );
    rt.frame(0.0);

    assert_eq!(texts_under_key(&rt, "cx-active-count"), vec!["0"]);
    assert!(
        rt.find("conn-empty-state").is_some(),
        "empty connections table should render conn-empty-state"
    );
    assert!(
        texts_under_key(&rt, "conn-table-card")
            .iter()
            .any(|t| t == "暂无活跃连接"),
        "empty connections table should render empty-state copy"
    );

    // Deliver a snapshot matching real meow-rs domain traffic where destinationIP/sourceIP were null -> "".
    ev_tx
        .send(BackendEvent::Connections(ConnectionsSnapshot {
            rates_sampled: false,
            upload_total: 1024,
            download_total: 8192,
            memory: 13_975_552,
            connections: vec![ConnectionEntry {
                id: "live-1".into(),
                metadata: ConnectionMetadata {
                    network: "tcp".into(),
                    conn_type: "Https".into(),
                    source_ip: String::new(),
                    destination_ip: String::new(),
                    source_port: 53252,
                    destination_port: 443,
                    host: "chatgpt.com".into(),
                    dns_mode: "normal".into(),
                    process: String::new(),
                    process_path: String::new(),
                    sniff_host: String::new(),
                    inbound_name: String::new(),
                    inbound_port: 0,
                },
                upload: 256,
                download: 4096,
                start: "2026-12-03T06:30:03Z".into(),
                chains: vec!["香港 01".into(), "节点选择".into()],
                rule: "Domain".into(),
                rule_payload: "chatgpt.com".into(),
                down_speed: 0,
                up_speed: 0,
            }],
        }))
        .expect("send connections snapshot");

    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    rt.frame(0.05);

    assert_eq!(texts_under_key(&rt, "cx-active-count"), vec!["1"]);
    assert!(
        rt.find("conn-live-1").is_some(),
        "live connection row must be rendered after BackendEvent::Connections"
    );
    assert!(
        rt.find("conn-empty-state").is_none(),
        "conn-empty-state must disappear once live connections arrive"
    );
    let table_texts = texts_under_key(&rt, "conn-table-card");
    assert!(
        table_texts.iter().any(|t| t == "chatgpt.com"),
        "expected chatgpt.com in rendered table texts: {table_texts:?}"
    );
    assert!(
        !table_texts.iter().any(|t| t == "暂无活跃连接"),
        "empty-state copy must disappear once live connections arrive"
    );

    click_key(&mut rt, "conn-live-1", 0.10);
    assert!(rt.find("conn-drawer").is_some());
    let drawer_texts = texts_under_key(&rt, "conn-drawer");
    assert!(
        drawer_texts.iter().any(|t| t == "Domain,chatgpt.com"),
        "expected rule text in drawer: {drawer_texts:?}"
    );
    assert!(
        drawer_texts.iter().any(|t| t == ":53252"),
        "expected fallback source port formatting when sourceIP is empty: {drawer_texts:?}"
    );
}

#[test]
fn connections_empty_vs_filtered_no_match_and_clear_filter() {
    let mut empty_app = AppState::default();
    empty_app.page = Page::Connections;
    let mut empty_rt = Runtime::new(
        UiState::new(empty_app, None),
        shell::view,
        (960.0, 640.0),
        Env::new(true, 2.0),
    );
    empty_rt.frame(0.0);
    assert_eq!(texts_under_key(&empty_rt, "cx-active-count"), vec!["0"]);
    assert!(empty_rt.find("cx-filtered-count").is_none());
    assert!(empty_rt.find("conn-empty-state").is_some());
    assert!(empty_rt.find("cx-clear-filter").is_none());
    assert_eq!(
        texts_under_key(&empty_rt, "conn-empty-state"),
        vec!["暂无活跃连接"]
    );

    // Truly empty even with an active filter/search still reports empty data without `0 / 0` noise.
    click_key(&mut empty_rt, "cx-direct", 0.05);
    empty_rt.update(|s, _| {
        s.connections.search.replace_text("chatgpt");
    });
    empty_rt.frame(0.10);
    assert_eq!(texts_under_key(&empty_rt, "cx-active-count"), vec!["0"]);
    assert!(empty_rt.find("cx-filtered-count").is_none());
    assert!(empty_rt.find("cx-clear-filter").is_none());
    assert_eq!(
        texts_under_key(&empty_rt, "conn-empty-state"),
        vec!["暂无活跃连接"]
    );

    let (mut rt, _cmd_rx) = make_runtime(Page::Connections);
    let total = rt.state.app.connections.connections.len();
    assert!(total > 0);
    assert_eq!(
        texts_under_key(&rt, "cx-active-count"),
        vec![total.to_string()]
    );
    assert!(rt.find("cx-filtered-count").is_none());

    // Whitespace-only search does not count as an active filter.
    rt.update(|s, _| {
        s.connections.search.replace_text("   ");
    });
    rt.frame(0.02);
    assert!(rt.find("cx-filtered-count").is_none());
    assert!(rt.find("conn-empty-state").is_none());
    assert!(rt.find("conn-c2").is_some());

    rt.update(|s, _| {
        s.connections.search.replace_text("no-such-domain");
    });
    rt.frame(0.05);
    assert_eq!(
        texts_under_key(&rt, "cx-active-count"),
        vec![total.to_string()]
    );
    assert_eq!(texts_under_key(&rt, "cx-filtered-count"), vec!["0"]);
    assert!(rt.find("conn-empty-state").is_some());
    assert!(rt.find("cx-clear-filter").is_some());
    let empty_texts = texts_under_key(&rt, "conn-empty-state");
    assert!(
        !empty_texts.iter().any(|t| t == "暂无活跃连接"),
        "filtered no-match must not claim there are no active connections: {empty_texts:?}"
    );
    assert!(
        empty_texts
            .iter()
            .any(|t| t == "没有符合 「no-such-domain」 的活跃连接"),
        "expected search no-match headline, got: {empty_texts:?}"
    );
    assert!(
        empty_texts
            .iter()
            .any(|t| t == &format!("当前共有 {total} 条活跃连接")),
        "expected active total subtitle, got: {empty_texts:?}"
    );

    click_key(&mut rt, "cx-clear-filter", 0.10);
    assert_eq!(rt.state.connections.filter, ConnectionFilter::All);
    assert!(rt.state.connections.search.text.is_empty());
    assert!(rt.find("conn-empty-state").is_none());
    assert!(rt.find("cx-filtered-count").is_none());
    assert!(rt.find("conn-c2").is_some());

    rt.update(|s, _| {
        s.app.connections.connections.retain(|c| !c.is_direct());
    });
    rt.frame(0.15);
    let proxy_total = rt.state.app.connections.connections.len();
    assert!(proxy_total > 0);

    click_key(&mut rt, "cx-direct", 0.20);
    assert_eq!(rt.state.connections.filter, ConnectionFilter::Direct);
    assert_eq!(
        texts_under_key(&rt, "cx-active-count"),
        vec![proxy_total.to_string()]
    );
    assert_eq!(texts_under_key(&rt, "cx-filtered-count"), vec!["0"]);
    let seg_empty_texts = texts_under_key(&rt, "conn-empty-state");
    assert!(!seg_empty_texts.iter().any(|t| t == "暂无活跃连接"));
    assert!(
        seg_empty_texts
            .iter()
            .any(|t| t == "没有符合 直连 的活跃连接"),
        "expected segment no-match headline, got: {seg_empty_texts:?}"
    );
    assert!(
        seg_empty_texts
            .iter()
            .any(|t| t == &format!("当前共有 {proxy_total} 条活跃连接")),
        "expected proxy total subtitle, got: {seg_empty_texts:?}"
    );

    // Combined segment + search filter shows joined condition and resets both in one click.
    rt.update(|s, _| {
        s.connections.search.replace_text("chatgpt");
    });
    rt.frame(0.25);
    let combined_texts = texts_under_key(&rt, "conn-empty-state");
    assert!(
        combined_texts
            .iter()
            .any(|t| t == "没有符合 直连 · 「chatgpt」 的活跃连接"),
        "expected combined filter headline, got: {combined_texts:?}"
    );

    click_key(&mut rt, "cx-clear-filter", 0.30);
    assert_eq!(rt.state.connections.filter, ConnectionFilter::All);
    assert!(rt.state.connections.search.text.is_empty());
    assert!(rt.find("conn-empty-state").is_none());
    assert!(rt.find("cx-filtered-count").is_none());
    assert!(rt.find("conn-c2").is_some());

    // Long full-width CJK search query + segment filter truncates with ellipsis and keeps
    // every child inside conn-table-card bounds at 960x640.
    let long_query = "测".repeat(50);
    let mut narrow_app = AppState::demo_fixture(ThemePreference::Dark, false);
    narrow_app.page = Page::Connections;
    let mut narrow_state = UiState::new(narrow_app, None);
    narrow_state.connections.filter = ConnectionFilter::Direct;
    narrow_state.connections.search.replace_text(long_query);
    let mut narrow_rt = Runtime::new(
        narrow_state,
        shell::view,
        (960.0, 640.0),
        Env::new(true, 2.0),
    );
    narrow_rt.frame(0.0);
    let narrow_texts = texts_under_key(&narrow_rt, "conn-empty-state");
    assert!(
        narrow_texts.iter().any(|t| t.contains("…")),
        "long CJK search query should be truncated with ellipsis: {narrow_texts:?}"
    );
    let ([card_x, _, card_w, _], _) = narrow_rt
        .presented("conn-table-card")
        .expect("conn-table-card rendered");
    let empty_children: Vec<_> = narrow_rt
        .elements()
        .into_iter()
        .filter(|el| !el.exiting && el.path.contains("/conn-empty-state/"))
        .collect();
    assert!(!empty_children.is_empty());
    for el in &empty_children {
        let [ex, _, ew, _] = el.target;
        assert!(
            ex >= card_x - 0.5 && ex + ew <= card_x + card_w + 0.5,
            "conn-empty-state child {} ({:?}) overflows conn-table-card [{card_x}, {}]: [{ex}, {}]",
            el.path,
            el.text,
            card_x + card_w,
            ex + ew
        );
    }
}

#[test]
fn filtered_bulk_close_targets_only_matches_and_never_empty_sets() {
    let (mut rt, rx) = make_runtime(Page::Connections);
    rt.update(|s, _| {
        s.app.connections.connections = (0..7)
            .map(|n| ConnectionEntry {
                id: n.to_string(),
                metadata: ConnectionMetadata {
                    host: format!("target{n}.test"),
                    ..Default::default()
                },
                ..Default::default()
            })
            .collect();
        s.connections.search.replace_text("target4");
    });
    rt.frame(0.1);
    assert_eq!(
        texts_under_key(&rt, "cx-close-matched"),
        ["断开匹配的 1 条"]
    );
    click_key(&mut rt, "cx-close-all", 0.2);
    assert!(rt.find("cx-confirm").is_some());
    click_key(&mut rt, "cx-cancel", 0.3);
    assert!(rx.try_recv().is_err());
    click_key(&mut rt, "cx-close-matched", 0.4);
    assert_eq!(
        rx.try_recv().unwrap(),
        UiCommand::CloseConnections(vec!["4".into()])
    );
    assert_eq!(rt.state.app.connections.connections.len(), 6);
    assert!(rt.find("cx-close-matched").is_none());
}

#[test]
fn drawer_prefills_investigations_and_preserves_connection_search() {
    for (action, target) in [
        ("drawer-locate-rule", Page::Rules),
        ("drawer-dns", Page::Dns),
        ("drawer-logs", Page::Logs),
        ("drawer-add-rule", Page::Rules),
    ] {
        let (mut rt, rx) = make_runtime(Page::Connections);
        click_key(&mut rt, "conn-c2", 0.1);
        rt.update(|s, _| s.connections.search.replace_text("prev"));
        rt.frame(0.7);
        let conn = rt
            .state
            .app
            .connections
            .connections
            .iter()
            .find(|c| c.id == "c2")
            .unwrap()
            .clone();
        let host = conn.metadata.display_host();
        click_key(&mut rt, action, 0.8);
        assert_eq!(rt.state.app.page, target, "{action}");
        match action {
            "drawer-add-rule" => assert!(rt.state.rules.draft.text.contains(host)),
            "drawer-locate-rule" => assert!(!rt.state.rules.search.text.is_empty()),
            "drawer-dns" => assert_eq!(rx.try_recv().unwrap(), UiCommand::QueryDns(host.into())),
            _ => assert_eq!(rt.state.logs.search.text, host),
        }
        rt.update(|s, _| s.go(Page::Connections));
        assert_eq!(rt.state.connections.search.text, "prev");
    }
}

#[test]
fn connection_paging_counts_unloaded_rows_before_bulk_close() {
    let (mut rt, _rx) = make_runtime(Page::Connections);
    rt.update(|s, _| {
        s.app.connections.connections = (0..123)
            .map(|i| ConnectionEntry {
                id: i.to_string(),
                ..Default::default()
            })
            .collect();
    });
    rt.frame(0.1);
    assert!(rt.find("cx-load-more").is_some());
    click_key(&mut rt, "cx-close-all", 0.2);
    let (ids, hidden) = rt.state.connections.confirm.as_ref().unwrap();
    assert_eq!((ids.len(), *hidden), (123, 3));
    rt.update(|_, tx| tx.scroll_center_in_instant("conn-list-scroll", "cx-load-more"));
    rt.frame(0.4);
    click_key(&mut rt, "cx-load-more", 0.5);
    assert!(rt.state.connections.confirm.is_none());
    assert!(rt.find("cx-load-more").is_none());
    click_key(&mut rt, "cx-close-all", 0.6);
    assert_eq!(rt.state.connections.confirm.as_ref().unwrap().1, 0);
}

#[test]
fn drawer_uses_sniffed_host_and_avoids_fake_ip_and_missing_targets() {
    for (sniff, dest, expected) in [
        ("sniffed.test", "198.18.0.1", "DOMAIN,sniffed.test,"),
        ("", "198.19.1.1", ""),
        ("", "", ""),
        ("", "192.0.2.1", "IP-CIDR,192.0.2.1/32,"),
    ] {
        let (mut rt, _rx) = make_runtime(Page::Connections);
        rt.update(|s, _| {
            let conn = s
                .app
                .connections
                .connections
                .iter_mut()
                .find(|c| c.id == "c2")
                .unwrap();
            conn.metadata.host.clear();
            conn.metadata.sniff_host = sniff.into();
            conn.metadata.destination_ip = dest.into();
            s.connections.selected_id = Some(conn.id.clone());
        });
        rt.frame(0.1);
        rt.frame(0.7);
        click_key(&mut rt, "drawer-add-rule", 0.8);
        if expected.is_empty() {
            assert_eq!(rt.state.app.page, Page::Connections);
            assert!(rt.state.rules.draft.text.is_empty());
        } else {
            assert!(rt.state.rules.draft.text.starts_with(expected));
        }
    }
}

#[test]
fn filtered_close_includes_unloaded_rule_and_process_matches_in_snapshot_order() {
    let (mut rt, rx) = make_runtime(Page::Connections);
    rt.update(|s, _| {
        s.connections.limit = 1;
        s.connections.search.replace_text("  EXample  ");
        s.app.connections.connections = (0..4)
            .map(|n| {
                let mut conn = ConnectionEntry {
                    id: format!("page{n}"),
                    ..Default::default()
                };
                match n {
                    0 => conn.metadata.host = "Example.org".into(),
                    2 => conn.metadata.process = "example-client".into(),
                    3 => conn.rule_payload = "myEXAMPLE.net".into(),
                    _ => {}
                }
                conn
            })
            .collect();
    });
    rt.frame(0.1);
    assert_eq!(texts_under_key(&rt, "cx-filtered-count"), ["3"]);
    assert_eq!(
        texts_under_key(&rt, "cx-load-more"),
        ["加载更多 · 已显示 1 / 3 条"]
    );
    assert!(rt.find("conn-page0").is_some());
    assert!(rt.find("conn-page2").is_none());
    click_key(&mut rt, "cx-close-matched", 0.6);
    assert_eq!(
        rx.try_recv().unwrap(),
        UiCommand::CloseConnections(vec!["page0".into(), "page2".into(), "page3".into()])
    );
    assert_eq!(rt.state.app.connections.connections[0].id, "page1");
}

#[test]
fn connection_search_can_cross_the_rule_payload_separator() {
    let (mut rt, _rx) = make_runtime(Page::Connections);
    rt.update(|s, _| {
        s.connections.search.replace_text("FiX,Ex");
        s.app.connections.connections = ["example.org", "other.example.org", ""]
            .into_iter()
            .enumerate()
            .map(|(index, payload)| ConnectionEntry {
                id: format!("rule{index}"),
                rule: "DomainSuffix".into(),
                rule_payload: payload.into(),
                ..Default::default()
            })
            .collect();
    });
    rt.frame(0.1);
    assert_eq!(texts_under_key(&rt, "cx-filtered-count"), ["1"]);
    assert!(rt.find("conn-rule0").is_some());
    assert!(rt.find("conn-rule1").is_none());
    assert!(rt.find("conn-rule2").is_none());
}

#[test]
fn pause_discards_snapshots_until_resumed_then_reconciles_the_drawer() {
    let (mut rt, rx, events) = make_event_runtime(Page::Connections);
    click_key(&mut rt, "cx-pause", 0.1);
    assert_eq!(texts_under_key(&rt, "cx-pause"), ["继续"]);
    let empty = || BackendEvent::Connections(ConnectionsSnapshot::default());
    events.send(empty()).unwrap();
    rt.update(|s, _| {
        s.drain_backend_events();
    });
    rt.frame(0.2);
    assert!(rt.find("conn-c2").is_some());
    click_key(&mut rt, "cx-pause", 0.3);
    assert_eq!(texts_under_key(&rt, "cx-pause"), ["暂停"]);
    click_key(&mut rt, "conn-c2", 0.4);
    assert!(rt.find("conn-drawer").is_some());
    events.send(empty()).unwrap();
    rt.update(|s, _| {
        s.drain_backend_events();
    });
    rt.frame(0.5);
    assert!(rt.state.connections.selected_id.is_none());
    assert!(rt.find("conn-drawer").is_none() && rt.find("conn-c2").is_none());
    assert!(rx.try_recv().is_err());
}

#[test]
fn close_row_only_clears_selection_for_the_closed_connection() {
    let (shell, rx) = make_runtime(Page::Connections);
    let mut rt = Runtime::new(
        shell.state,
        |s, _| crate::pages::connections::view(s, &Palette::dark()),
        (1100.0, 700.0),
        Env::new(true, 2.0),
    );
    rt.frame(0.0);
    click_key(&mut rt, "conn-c2", 0.1);
    click_key(&mut rt, "conn-x-c1", 0.2);
    assert_eq!(
        rx.try_recv().unwrap(),
        UiCommand::CloseConnection("c1".into())
    );
    assert_eq!(rt.state.connections.selected_id.as_deref(), Some("c2"));
    assert!(rt.find("conn-c1").is_none());
    rt.frame(0.7);
    click_key(&mut rt, "conn-x-c2", 0.8);
    assert_eq!(
        rx.try_recv().unwrap(),
        UiCommand::CloseConnection("c2".into())
    );
    assert!(rt.state.connections.selected_id.is_none());
    assert!(rt.find("conn-c2").is_none());
}

#[test]
fn drawer_close_can_be_retried_after_a_full_queue_without_losing_selection() {
    let (mut rt, _) = make_runtime(Page::Connections);
    let (tx, rx) = mpsc::sync_channel(1);
    tx.try_send(UiCommand::RefreshExit).unwrap();
    rt.update(|s, _| s.bridge.as_mut().unwrap().command_tx = tx);
    click_key(&mut rt, "conn-c2", 0.1);
    rt.frame(0.7);
    click_key(&mut rt, "drawer-kill", 0.8);
    assert_eq!(rt.state.connections.selected_id.as_deref(), Some("c2"));
    assert!(rt.find("conn-c2").is_some() && rt.find("conn-drawer").is_some());
    assert_eq!(rx.try_recv().unwrap(), UiCommand::RefreshExit);
    click_key(&mut rt, "drawer-kill", 0.9);
    assert_eq!(
        rx.try_recv().unwrap(),
        UiCommand::CloseConnection("c2".into())
    );
    assert!(rt.state.connections.selected_id.is_none());
    assert!(rt.find("conn-drawer").is_none() && rt.find("conn-c2").is_none());
    assert!(rt.find("conn-c1").is_some());
}

#[test]
fn ip_only_drawer_rejects_mapped_fake_ip_and_copies_a_real_ipv6_host_rule() {
    let (mut rt, rx) = make_runtime(Page::Connections);
    let clip = rune::clipboard::memory();
    rt.use_clipboard(&clip);
    clip.set_text("keep");
    rt.update(|s, _| {
        s.app.connections.connections = vec![ConnectionEntry {
            id: "ip".into(),
            metadata: ConnectionMetadata {
                destination_ip: "::ffff:198.18.0.42".into(),
                ..Default::default()
            },
            chains: vec!["node".into(), "policy".into()],
            rule: "IP-CIDR".into(),
            ..Default::default()
        }];
        s.connections.selected_id = Some("ip".into());
    });
    rt.frame(0.1);
    rt.frame(0.7);
    let body = texts_under_key(&rt, "drawer-body-scroll");
    assert!(body.windows(2).any(|pair| pair == ["来源", "—"]));
    click_key(&mut rt, "drawer-dns", 0.8);
    assert_eq!(
        rt.state.app.toast.as_ref().unwrap().title,
        "这条连接没有可查询的域名"
    );
    assert_eq!(rt.state.app.page, Page::Connections);
    click_key(&mut rt, "drawer-copy-rule", 0.9);
    assert_eq!(clip.text().unwrap().as_str(), "keep");
    assert_eq!(
        rt.state.app.toast.as_ref().unwrap().title,
        "未找到可用域名或真实目标 IP，无法复制规则"
    );
    rt.update(|s, _| {
        s.app.connections.connections[0].metadata.destination_ip = "2001:db8::7".into();
    });
    rt.frame(1.0);
    click_key(&mut rt, "drawer-copy-rule", 1.1);
    let rule = "IP-CIDR,2001:db8::7/128,policy";
    assert_eq!(clip.text().unwrap().as_str(), rule);
    assert_eq!(
        rt.state.app.toast.as_ref().unwrap().summary.as_deref(),
        Some(rule)
    );
    click_key(&mut rt, "drawer-locate-rule", 1.2);
    assert_eq!(rt.state.app.page, Page::Rules);
    assert_eq!(rt.state.rules.search.text, "IP-CIDR");
    assert!(rx.try_recv().is_err());
}
