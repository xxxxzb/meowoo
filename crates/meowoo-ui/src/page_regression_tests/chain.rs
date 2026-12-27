use super::*;

#[test]
fn overview_chain_shows_transport_order_and_only_the_matching_destination() {
    for (theme, dark) in [
        (ThemePreference::Dark, true),
        (ThemePreference::Light, false),
    ] {
        let mut state = UiState::new(AppState::default(), None);
        crate::load_chain_scene(&mut state, theme);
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
