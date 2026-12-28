use super::*;

#[test]
fn overview_chain_shows_transport_order_and_only_the_matching_destination() {
    for (theme, dark) in [
        (ThemePreference::Dark, true),
        (ThemePreference::Light, false),
    ] {
        let mut state = UiState::new(AppState::default(), None);
        crate::apply_scene(
            &mut state,
            if dark {
                "overview-chain"
            } else {
                "overview-chain-light"
            },
        );
        assert_eq!(state.app.settings.theme, theme);
        let mut rt = Runtime::new(state, shell::view, (960.0, 640.0), Env::new(dark, 2.0));
        rt.frame(0.0);
        let (card, _) = assert_card_bounds_invariant(&rt, "ov-chain-card", "chain");
        assert!(card[0] + card[2] <= 936.5 && card[1] + card[3] < 640.0);
        let mut last = card[0];
        for (key, expected) in [
            ("ov-chain-local", "本机"),
            ("ov-chain-front", "香港 01"),
            ("ov-chain-exit", "洛杉矶 01"),
            ("ov-chain-destination", "chatgpt.com"),
        ] {
            let (rect, _) = rt.presented(key).unwrap();
            assert!(
                last <= rect[0] && rect[0] + rect[2] <= card[0] + card[2],
                "{key} overlaps"
            );
            last = rect[0] + rect[2];
            assert!(texts_under_key(&rt, key).contains(&expected.to_owned()));
        }
        click_key(&mut rt, "ov-chain-details", 0.20);
        assert!(
            texts_under_key(&rt, "ov-chain-full")
                .iter()
                .any(|s| s.contains("亚洲中转"))
        );
        rt.update(|st, _| {
            let conns = &mut st.app.connections.connections;
            let mut other = conns
                .iter()
                .find(|c| c.metadata.host == "chatgpt.com")
                .unwrap()
                .clone();
            other.metadata.host = "api.example.org".into();
            conns.push(other);
            st.bump_overview_rev();
        });
        rt.frame(0.3);
        assert!(texts_under_key(&rt, "ov-chain-destination").contains(&"多个目标".to_owned()));
        assert!(
            texts_under_key(&rt, "ov-chain-full")
                .iter()
                .any(|s| s.contains("api.example.org、chatgpt.com"))
        );
        rt.update(|st, _| {
            st.app.proxies.proxies.get_mut("亚洲中转").unwrap().now = Some("东京 03".into());
            st.app.mode = OutboundMode::Direct;
            st.bump_overview_rev();
        });
        rt.frame(0.4);
        assert!(texts_under_key(&rt, "ov-chain-front").contains(&"东京 03".to_owned()));
        assert!(rt.find("ov-chain-destination").is_none());
        assert!(texts_under_key(&rt, "ov-chain-card").contains(&"直连模式".to_owned()));
        assert!(
            !texts_under_key(&rt, "ov-chain-full")
                .iter()
                .any(|s| s.contains("chatgpt.com"))
        );
    }
}

#[test]
fn overview_chain_editor_filters_cycles_and_dispatches_scoped_changes_and_probe() {
    let (mut rt, rx) = make_runtime(Page::Proxies);
    click_key(&mut rt, "px-chains", 0.1);
    click_key(&mut rt, "chain-pick-东京 01", 0.2);
    assert!(rt.find("chain-pick-东京 01").is_none());
    assert!(rt.find("chain-pick-自动选择").is_none());
    click_key(&mut rt, "chain-pick-东京 02", 0.3);
    click_key(&mut rt, "chain-save", 0.4);
    assert_eq!(
        rx.try_recv().unwrap(),
        UiCommand::SetDialerProxy {
            subscription_id: "nebula".into(),
            exit: "东京 01".into(),
            front: Some("东京 02".into())
        }
    );
    assert!(
        rt.find("ov-chain-card").is_none(),
        "no optimistic route before commit"
    );
    rt.update(|st, _| {
        st.app.apply_event(BackendEvent::ProxyDialers(
            [
                ("东京 01".into(), "东京 02".into()),
                ("香港 01".into(), "东京 03".into()),
            ]
            .into(),
        ));
        st.app
            .settings
            .subscription_states
            .entry("nebula".into())
            .or_default()
            .dialer_overrides = Some(st.app.proxy_dialers.clone());
        st.bump_overview_rev();
    });
    rt.frame(0.8);
    click_key(&mut rt, "ov-chain-test", 0.9);
    assert_eq!(
        rx.try_recv().unwrap(),
        UiCommand::TestChainDelay {
            subscription_id: Some("nebula".into()),
            exit: "东京 01".into()
        }
    );
    click_key(&mut rt, "ov-chain-next", 1.0);
    assert!(texts_under_key(&rt, "ov-chain-exit").contains(&"香港 01".to_owned()));
    click_key(&mut rt, "ov-chain-details", 1.1);
    click_key(&mut rt, "ov-chain-edit", 1.2);
    rt.frame(1.6);
    click_key(&mut rt, "chain-restore", 1.7);
    assert_eq!(
        rx.try_recv().unwrap(),
        UiCommand::SetDialerProxy {
            subscription_id: "nebula".into(),
            exit: "香港 01".into(),
            front: None
        }
    );
}

#[test]
fn chain_summary_preserves_mixed_policies_and_hides_paused_destinations() {
    let mut state = UiState::new(AppState::default(), None);
    crate::apply_scene(&mut state, "overview-chain");
    let sample = state
        .app
        .connections
        .connections
        .iter()
        .find(|c| c.metadata.host == "chatgpt.com")
        .unwrap();
    state.app.connections.connections = ["f", "a", "a", "c", "b", "d", "e"]
        .into_iter()
        .enumerate()
        .map(|(index, name)| {
            let mut c = sample.clone();
            c.metadata.host = format!("{name}.example");
            c.chains
                .push(if index == 1 { "alt" } else { "main" }.into());
            c
        })
        .collect();
    state.chain_expanded = true;
    let mut rt = Runtime::new(state, shell::view, (1280.0, 820.0), Env::new(true, 2.0));
    rt.frame(0.1);
    assert!(texts_under_key(&rt, "ov-chain-card").contains(&"出口有 7 条连接".into()));
    assert!(texts_under_key(&rt, "ov-chain-full").contains(
        &"连接目标 · a.example、b.example、c.example、d.example、e.example 等 6 个目标".into()
    ));
    rt.update(|st, _| {
        st.connections.paused = true;
        st.bump_overview_rev();
    });
    rt.frame(0.5);
    assert!(texts_under_key(&rt, "ov-chain-card").contains(&"连接列表已暂停".into()));
    assert!(rt.find("ov-chain-destination").is_none());
    assert!(
        !texts_under_key(&rt, "ov-chain-full")
            .join("")
            .contains("example")
    );
}

#[test]
fn chain_picker_keeps_front_on_search_and_clears_it_when_changing_exit() {
    let (mut rt, commands) = make_runtime(Page::Proxies);
    click_key(&mut rt, "px-chains", 0.1);
    click_key(&mut rt, "chain-search", 0.3);
    replace_focused_input_via_keyboard(&mut rt, "  东京 01  ", 0.4);
    assert!(rt.find("chain-pick-东京 02").is_none());
    click_key(&mut rt, "chain-pick-东京 01", 0.5);
    assert!(rt.state.chain_search.text.is_empty());
    click_key(&mut rt, "chain-pick-东京 02", 0.7);
    click_key(&mut rt, "chain-search", 0.9);
    replace_focused_input_via_keyboard(&mut rt, "no-such-node", 1.0);
    assert!(rt.find("chain-save").is_some());
    assert!(rt.find("chain-pick-东京 02").is_none());
    assert_eq!(
        texts_under_key(&rt, "chain-front-list"),
        ["没有符合条件的节点"]
    );
    click_key(&mut rt, "chain-change-exit", 1.2);
    assert!(rt.state.chain_search.text.is_empty());
    click_key(&mut rt, "chain-pick-东京 01", 1.5);
    assert!(rt.find("chain-save").is_none());
    assert!(commands.try_recv().is_err());
}
