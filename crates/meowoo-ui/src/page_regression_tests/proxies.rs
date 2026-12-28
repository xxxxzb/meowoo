use super::*;

#[test]
fn primary_rule_drives_overview_switch_group_badge_and_menu_command() {
    let (mut rt, _, events) = make_event_runtime(Page::Overview);
    let mut proxies = rt.state.app.proxies.clone();
    proxies.proxies.insert(
        "出口B".into(),
        ProxyNode {
            name: "出口B".into(),
            proxy_type: "Selector".into(),
            all: Some(vec!["香港 01".into(), "东京 01".into()]),
            now: Some("香港 01".into()),
            ..Default::default()
        },
    );
    events.send(BackendEvent::Proxies(proxies)).unwrap();
    let mut rules = rt.state.app.rules.clone();
    rules.rules.last_mut().unwrap().proxy = "出口B".into();
    events.send(BackendEvent::Rules(rules.clone())).unwrap();
    rt.update(|s, tx| {
        crate::on_poll(s, 0.1, tx);
    });
    rt.frame(0.1);
    let card = texts_under_key(&rt, "ov-exit-card");
    assert!(
        card.contains(&"出口B".into()) && card.contains(&"香港 01".into()),
        "{card:?}"
    );
    let (mut menu, commands) =
        make_menubar_preview_runtime(rt.state.app.popover_snapshot(), (340.0, 800.0), true);
    click_key(&mut menu, "mb-node-东京 01", 0.15);
    assert_eq!(
        commands.try_recv().unwrap(),
        UiCommand::SelectProxy {
            subscription_id: Some("nebula".into()),
            group: "出口B".into(),
            node: "东京 01".into()
        }
    );
    click_key(&mut rt, "ov-switch-exit", 0.2);
    assert_eq!(texts_under_key(&rt, "px-group-title"), ["出口B"]);
    assert!(texts_under_key(&rt, "px-group-header").contains(&"主策略".into()));
    click_key(&mut rt, "grp-节点选择", 0.3);
    assert!(texts_under_key(&rt, "px-group-header").contains(&"仅此服务".into()));
    rt.update(|s, _| s.go(Page::Overview));
    rules.rules.last_mut().unwrap().proxy = "REJECT".into();
    events.send(BackendEvent::Rules(rules)).unwrap();
    rt.update(|s, tx| {
        crate::on_poll(s, 0.4, tx);
    });
    rt.frame(0.4);
    assert!(texts_under_key(&rt, "ov-exit-card").contains(&"REJECT".into()));
    assert!(rt.find("ov-switch-exit").is_none());
}

#[test]
fn delay_action_rechecks_the_subscription_and_group_before_dispatch() {
    let (mut rt, commands) = make_runtime(Page::Proxies);
    let group = "节点选择";
    let action = rt.state.test_proxy_action(group);
    let original = rt.state.app.settings.active_subscription_id.clone();
    rt.update(|state, _| {
        state.app.settings.active_subscription_id = Some("backup-local".into());
        action(state);
        assert!(state.app.testing_group.is_none());
        assert_eq!(state.app.toast.as_ref().unwrap().level, ToastLevel::Warning);
        state.app.settings.active_subscription_id = original.clone();
        let mut node = state.app.proxies.proxies.remove(group).unwrap();
        action(state);
        assert!(state.app.testing_group.is_none());
        let members = node.all.take();
        state.app.proxies.proxies.insert(group.into(), node);
        action(state);
        assert!(state.app.testing_group.is_none());
        state.app.proxies.proxies.get_mut(group).unwrap().all = members;
        assert!(commands.try_recv().is_err());
        action(state);
        action(state);
        assert_eq!(state.app.testing_group.as_deref(), Some(group));
    });
    assert_eq!(
        commands.try_recv().unwrap(),
        UiCommand::TestGroupDelay {
            subscription_id: original,
            group: group.into()
        }
    );
    assert!(commands.try_recv().is_err());
}

#[test]
fn stale_proxy_card_cannot_select_a_same_named_node_after_a_subscription_change() {
    let (mut rt, commands) = make_runtime(Page::Proxies);
    rt.update(|s, _| s.go_to_proxy_group(Some("节点选择".into())));
    rt.frame(0.1);
    let (x, y) = rt.find("node-节点选择-香港 01").unwrap();
    rt.pointer_down(x, y);
    rt.update(|s, _| {
        let same_named = s.app.proxies.clone();
        s.app.apply_event(BackendEvent::Subscriptions(
            s.app.settings.subscriptions.clone(),
            Some("backup-local".into()),
        ));
        assert!(s.app.proxies.proxies.is_empty());
        s.app.apply_event(BackendEvent::Proxies(same_named));
        s.go_to_proxy_group(Some("节点选择".into()));
    });
    rt.pointer_up(x, y);
    rt.frame(0.2);
    assert!(commands.try_recv().is_err());
    assert_eq!(
        rt.state.app.proxies.proxies["节点选择"].now.as_deref(),
        Some("自动选择")
    );
    assert_eq!(
        rt.state.app.toast.as_ref().unwrap().level,
        ToastLevel::Warning
    );
    click_key(&mut rt, "node-节点选择-香港 01", 0.3);
    assert_eq!(
        commands.try_recv().unwrap(),
        UiCommand::SelectProxy {
            subscription_id: Some("backup-local".into()),
            group: "节点选择".into(),
            node: "香港 01".into(),
        }
    );
}

#[test]
fn held_proxy_press_cannot_follow_a_same_named_node_across_a_redraw() {
    let (mut main, main_commands) = make_runtime(Page::Proxies);
    main.update(|s, _| s.go_to_proxy_group(Some("节点选择".into())));
    main.frame(0.1);
    let mut preview = main.state.app.popover_snapshot();
    preview.mode = OutboundMode::Global;
    let (menu, menu_commands) = make_menubar_preview_runtime(preview, (340.0, 800.0), true);
    for (mut rt, commands, key) in [
        (main, main_commands, "node-节点选择-香港 01"),
        (menu, menu_commands, "mb-node-东京 02"),
    ] {
        let (x, y) = rt.find(key).unwrap();
        rt.pointer_down(x, y);
        rt.update(|s, _| {
            s.app.settings.active_subscription_id = Some("backup-local".into());
        });
        rt.frame(0.2);
        rt.pointer_up(x, y);
        rt.frame(0.3);
        assert!(commands.try_recv().is_err(), "stale press on {key}");
        click_key(&mut rt, key, 0.4);
        assert!(matches!(
            commands.try_recv(),
            Ok(UiCommand::SelectProxy { subscription_id: Some(id), .. }) if id == "backup-local"
        ));
    }
}

#[test]
fn proxies_jump_selects_the_requested_policy_and_global_stays_out_of_drag_order() {
    let (mut rt, commands) = make_runtime(Page::Overview);
    rt.update(|s, _| {
        s.app.proxies.proxies.insert(
            "GLOBAL".into(),
            ProxyNode {
                name: "GLOBAL".into(),
                proxy_type: "Selector".into(),
                all: Some(vec!["自动选择".into(), "DIRECT".into(), "东京 01".into()]),
                now: Some("DIRECT".into()),
                ..Default::default()
            },
        );
        s.app.mode = OutboundMode::Global;
        s.proxy.search.replace_text("旧搜索");
        s.proxy.region = meowoo_model::RegionFilter::Region(meowoo_model::RegionCode::Us);
        s.go_to_proxy_group(None);
    });
    for i in 1..=30 {
        rt.frame(f64::from(i) / 60.0);
    }
    assert_eq!(rt.state.app.page, Page::Proxies);
    assert_eq!(rt.state.proxy.selected_group.as_deref(), Some("GLOBAL"));
    assert!(rt.state.proxy.search.text.is_empty());
    assert_eq!(
        texts_under_key(&rt, "px-member-count"),
        ["3 个选项 · 1 个节点"]
    );
    assert!(
        texts_under_key(&rt, "px-group-header")
            .iter()
            .any(|t| t == "全局出口")
    );
    assert!(rt.find("px-favorite-DIRECT").is_none());
    assert!(rt.find("px-favorite-自动选择").is_none());
    let global_y = rt.find("grp-GLOBAL").unwrap().1;
    let before: Vec<_> = rt
        .state
        .app
        .ordered_groups()
        .iter()
        .map(|g| g.name.clone())
        .collect();
    let (x, y) = rt.find(&format!("grp-{}", before[0])).unwrap();
    assert!(global_y < y);
    rt.pointer_down(x, y);
    rt.pointer_move(x, y + 54.0);
    rt.frame(0.55);
    rt.pointer_up(x, y + 54.0);
    rt.frame(0.60);
    let UiCommand::SetProxyGroupOrder { order: saved, .. } = commands.try_recv().unwrap() else {
        panic!("expected group order")
    };
    let mut expected = before;
    expected.swap(0, 1);
    assert_eq!(saved, expected);
    assert_eq!(rt.state.proxy.selected_group.as_deref(), Some("GLOBAL"));
    click_key(&mut rt, "node-GLOBAL-东京 01", 0.65);
    assert_eq!(
        commands.try_recv().unwrap(),
        UiCommand::SelectProxy {
            subscription_id: Some("nebula".into()),
            group: "GLOBAL".into(),
            node: "东京 01".into()
        }
    );
    assert!(rt.state.app.settings.recent_nodes().is_empty());
    click_key(&mut rt, "grp-OpenAI", 0.75);
    assert_eq!(rt.state.proxy.selected_group.as_deref(), Some("OpenAI"));
    click_key(&mut rt, "grp-GLOBAL", 0.8);
    assert_eq!(rt.state.proxy.selected_group.as_deref(), Some("GLOBAL"));
    rt.update(|s, _| {
        s.app.mode = OutboundMode::Rule;
        s.go_to_proxy_group(Some("OpenAI".into()));
    });
    rt.frame(0.9);
    assert!(rt.find("grp-GLOBAL").is_none());
    assert_eq!(texts_under_key(&rt, "px-group-title"), ["OpenAI"]);
    assert!(
        texts_under_key(&rt, "px-group-header")
            .iter()
            .any(|t| t == "仅此服务")
    );
    rt.update(|s, _| s.go_to_proxy_group(Some("不存在".into())));
    rt.frame(1.0);
    assert_eq!(texts_under_key(&rt, "px-group-title"), ["兜底"]);
    assert!(
        texts_under_key(&rt, "px-group-header")
            .iter()
            .any(|t| t == "主策略")
    );
    rt.update(|s, _| s.go_to_proxy_group(Some("自动选择".into())));
    rt.frame(1.1);
    assert!(
        texts_under_key(&rt, "px-group-header")
            .iter()
            .any(|t| t == "主策略")
    );
    rt.update(|s, _| {
        s.app.proxies.proxies.get_mut("节点选择").unwrap().now = Some("香港 01".into());
    });
    rt.frame(1.2);
    assert!(
        texts_under_key(&rt, "px-group-header")
            .iter()
            .any(|t| t == "仅此服务")
    );
}

#[test]
fn proxies_jump_reveals_the_group_header_once_after_scrolling() {
    let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
    app.page = Page::Settings;
    let mut rt = Runtime::new(
        UiState::new(app, None),
        shell::view,
        (960.0, 640.0),
        Env::new(true, 2.0),
    );
    rt.frame(0.0);
    rt.update(|_, tx| tx.scroll_to_instant("content-scroll", 0.0, 520.0));
    rt.frame(0.05);
    rt.update(|s, _| s.go_to_proxy_group(Some("OpenAI".into())));
    rt.frame(0.1);
    rt.update(|s, tx| {
        crate::on_poll(s, 0.15, tx);
    });
    rt.frame(0.15);
    let header_y = |rt: &Runtime<UiState>| rt.presented("px-group-header").unwrap().0[1];
    assert!(
        header_y(&rt) >= TOOLBAR_HEIGHT,
        "header offscreen at {}",
        header_y(&rt)
    );
    rt.update(|_, tx| tx.scroll_to_instant("content-scroll", 0.0, 520.0));
    rt.frame(0.2);
    rt.update(|s, tx| {
        crate::on_poll(s, 0.25, tx);
    });
    rt.frame(0.25);
    assert!(header_y(&rt) < 0.0, "manual scroll must be preserved");
}

#[test]
fn proxies_favorites_recent_and_low_multiplier_filters_target_real_members_only() {
    let (mut rt, commands) = make_runtime(Page::Proxies);
    let subscription = rt.state.app.active_subscription().unwrap().name.clone();
    assert!(texts_under_key(&rt, "px-subscription").contains(&subscription));
    click_key(&mut rt, "px-favorite-香港 01", 0.05);
    let UiCommand::ToggleFavoriteNode {
        node,
        subscription_id,
    } = commands.try_recv().unwrap()
    else {
        panic!("expected favorite save")
    };
    assert_eq!(node, "香港 01");
    assert_eq!(
        subscription_id,
        rt.state.app.settings.active_subscription_id
    );
    assert!(
        commands.try_recv().is_err(),
        "favoriting must not switch nodes"
    );
    click_key(&mut rt, "px-favorites", 0.1);
    assert_eq!(
        texts_under_key(&rt, "px-member-count"),
        ["1 个选项 · 1 个节点"]
    );
    assert!(rt.find("node-自动选择-香港 01").is_some());
    click_key(&mut rt, "px-favorite-香港 01", 0.15);
    assert!(rt.state.app.settings.favorite_nodes().is_empty());
    assert!(rt.find("px-nodes-empty").is_some());
    click_key(&mut rt, "px-clear-filter", 0.2);
    assert!(rt.find("node-自动选择-香港 02").is_some());
    rt.update(|s, _| {
        for name in ["香港 01", "东京 01", "DIRECT", "已移除"] {
            s.app.settings.record_recent_node(name);
        }
    });
    rt.frame(0.25);
    click_key(&mut rt, "px-recent", 0.3);
    assert_eq!(
        texts_under_key(&rt, "px-member-count"),
        ["2 个选项 · 2 个节点"]
    );
    assert!(
        rt.find("node-自动选择-东京 01").unwrap().0 < rt.find("node-自动选择-香港 01").unwrap().0
    );
    click_key(&mut rt, "region-香港", 0.35);
    assert!(rt.find("node-自动选择-东京 01").is_none());

    rt.update(|s, _| {
        let name = "香港 低倍率 [0.2x]";
        let nodes = &mut s.app.proxies.proxies;
        nodes.insert(
            name.into(),
            ProxyNode {
                name: name.into(),
                proxy_type: "Trojan".into(),
                ..Default::default()
            },
        );
        nodes
            .get_mut("OpenAI")
            .unwrap()
            .all
            .as_mut()
            .unwrap()
            .push(name.into());
        s.go_to_low_multiplier_nodes();
    });
    rt.frame(0.4);
    assert_eq!(texts_under_key(&rt, "px-group-title"), ["OpenAI"]);
    assert_eq!(
        texts_under_key(&rt, "px-member-count"),
        ["1 个选项 · 1 个节点"]
    );
    let card = texts_under_key(&rt, "node-OpenAI-香港 低倍率 [0.2x]");
    for label in ["香港", "倍率 0.2x", "未测"] {
        assert!(card.iter().any(|t| t == label), "{card:?}");
    }
    click_key(&mut rt, "px-low-multiplier", 0.45);
    assert!(rt.find("node-OpenAI-香港 01").is_some());
    click_key(&mut rt, "px-low-multiplier", 0.5);
    rt.update(|s, _| {
        s.app.rules.rules.last_mut().unwrap().proxy = "节点选择".into();
        s.go_to_proxy_group(None);
    });
    rt.frame(0.55);
    assert!(rt.find("node-节点选择-自动选择").is_some());
    rt.update(|s, _| {
        let id = s.app.settings.active_subscription_id.clone();
        let cfg = s.app.settings.usage_estimate_mut(id.as_deref());
        cfg.auto_parse_multiplier = false;
        cfg.node_multiplier_overrides
            .insert("香港 01".into(), meowoo_model::NodeMultiplier::ONE);
        s.go_to_low_multiplier_nodes();
    });
    rt.frame(0.6);
    assert!(rt.find("px-nodes-empty").is_some());
    rt.update(|s, _| {
        let id = s.app.settings.active_subscription_id.clone();
        let cfg = s.app.settings.usage_estimate_mut(id.as_deref());
        cfg.node_multiplier_overrides.insert(
            "香港 01".into(),
            meowoo_model::NodeMultiplier::from_milli(500),
        );
        s.go_to_low_multiplier_nodes();
    });
    rt.frame(0.65);
    assert_eq!(texts_under_key(&rt, "px-group-title"), ["节点选择"]);
    assert!(
        texts_under_key(&rt, "node-节点选择-香港 01")
            .iter()
            .any(|label| label == "倍率 0.5x")
    );
    assert_eq!(
        texts_under_key(&rt, "px-member-count"),
        ["1 个选项 · 1 个节点"]
    );
}

#[test]
fn proxies_long_names_expand_within_cards_and_leave_controls_reachable() {
    let group = "与其他策略组同名的超长服务选择器-日本节点-东京线路".repeat(3);
    let name = "TokyoServerWithAnUnbrokenLongIdentifier".repeat(3);
    let mut app = AppState::demo_fixture(ThemePreference::Light, false);
    app.page = Page::Proxies;
    app.settings.subscriptions[0].name = "长订阅名称".repeat(12);
    app.proxies.proxies.insert(
        group.clone(),
        ProxyNode {
            name: group.clone(),
            proxy_type: "Selector".into(),
            all: Some(vec![name.clone()]),
            now: Some(name.clone()),
            ..Default::default()
        },
    );
    app.proxies.proxies.insert(
        name.clone(),
        ProxyNode {
            name: name.clone(),
            proxy_type: "Shadowsocks".into(),
            ..Default::default()
        },
    );
    let mut ui = UiState::new(app, None);
    ui.proxy.selected_group = Some(group.clone());
    let mut rt = Runtime::new(ui, shell::view, (960.0, 640.0), Env::new(false, 2.0));
    for i in 0..=60 {
        rt.frame(f64::from(i) / 60.0);
    }
    let node_key = format!("node-{group}-{name}");
    let height = |rt: &Runtime<UiState>, key: &str| rt.presented(key).unwrap().0[3];
    let title_h = height(&rt, "px-group-title");
    let node_h = height(&rt, &node_key);
    for expanded in [false, true] {
        assert_eq!(rt.state.proxy.names_expanded, expanded);
        assert_card_bounds_invariant(&rt, "px-groups-card", "long names");
        for key in ["px-group-header", &node_key, "px-subscription"] {
            let ([x, _, w, _], _) = rt.presented(key).unwrap();
            assert!(x + w <= 960.0 - 23.5, "{key} outside viewport");
            for el in rt
                .elements()
                .iter()
                .filter(|el| !el.exiting && el.path.contains(&format!("/{key}/")))
            {
                let [left, _, width, _] = el.rect;
                assert!(
                    left >= x - 0.5 && left + width <= x + w + 0.5,
                    "{} outside {key} [{x}, {w}] at [{left}, {width}]",
                    el.path
                );
            }
        }
        assert!(rt.find("px-test").is_some());
        assert!(rt.find("px-sort").is_some());
        if !expanded {
            click_key(&mut rt, "px-expand-names", 1.05);
            for i in 1..=60 {
                rt.frame(1.05 + f64::from(i) / 60.0);
            }
        }
    }
    assert!(height(&rt, "px-group-title") > title_h);
    assert!(height(&rt, &node_key) > node_h);
    click_key(&mut rt, "px-expand-names", 2.1);
    for i in 1..=60 {
        rt.frame(2.1 + f64::from(i) / 60.0);
    }
    assert_eq!(height(&rt, &node_key), node_h);
}

#[test]
fn proxies_latency_uses_real_samples_and_retains_last_success_during_retests() {
    let (mut rt, _) = make_runtime(Page::Proxies);
    let key = "node-自动选择-香港 01";
    rt.update(|s, _| {
        let node = s.app.proxies.proxies.get_mut("香港 01").unwrap();
        node.history.clear();
        node.delay = None;
        node.alive = false;
    });
    rt.frame(0.05);
    let labels = texts_under_key(&rt, key);
    assert!(labels.iter().any(|t| t == "未测"));
    assert!(!labels.iter().any(|t| t == "超时" || t.contains("最近成功")));
    rt.update(|s, _| s.app.proxies.proxies.get_mut("香港 01").unwrap().delay = Some(0));
    rt.frame(0.1);
    assert!(texts_under_key(&rt, key).iter().any(|t| t == "失败"));
    rt.update(|s, _| {
        let node = s.app.proxies.proxies.get_mut("香港 01").unwrap();
        node.delay = None;
        node.history.push(DelayHistoryEntry {
            time: "2020-03-03T08:45:00Z".into(),
            delay: 24,
        });
    });
    rt.frame(0.15);
    assert!(texts_under_key(&rt, key).iter().any(|t| t == "24 ms"));
    rt.update(|s, _| s.app.testing_group = Some("自动选择".into()));
    rt.frame(0.2);
    let testing = texts_under_key(&rt, key);
    assert!(testing.iter().any(|t| t == "测速中"));
    assert!(testing.iter().any(|t| t == "最近成功 2020-03-03"));
    rt.update(|s, _| {
        s.app.testing_group = None;
        let node = s.app.proxies.proxies.get_mut("香港 01").unwrap();
        node.history.push(DelayHistoryEntry {
            time: "2020-03-04T08:45:00Z".into(),
            delay: 0,
        });
    });
    rt.frame(0.25);
    let timeout = texts_under_key(&rt, key);
    assert!(timeout.iter().any(|t| t == "超时"));
    assert!(timeout.iter().any(|t| t == "最近成功 2020-03-03"));
}

#[test]
fn proxies_group_rows_drag_to_reorder_and_persist_per_subscription() {
    let (mut rt, cmd_rx) = make_runtime(Page::Proxies);
    let before: Vec<String> = rt
        .state
        .app
        .ordered_groups()
        .iter()
        .map(|g| g.name.clone())
        .collect();
    assert!(before.len() >= 3, "demo fixture needs several groups");
    let selected_before = rt.state.proxy.selected_group.clone();
    assert!(rt.find("px-groups-reorder-hint").is_some());

    let first_key = format!("grp-{}", before[0]);
    let ([_, y0, _, _], _) = rt.presented(&first_key).expect("first group row");
    let ([_, y1, _, _], _) = rt
        .presented(&format!("grp-{}", before[1]))
        .expect("second group row");
    let pitch = y1 - y0;
    let (x, y) = rt.find(&first_key).expect("first group row hit point");
    rt.pointer_down(x, y);
    rt.frame(0.02);
    for step in 1..=10 {
        rt.pointer_move(x, y + pitch * 2.0 * step as f32 / 10.0);
        rt.frame(0.02 + f64::from(step) * 0.016);
    }
    let drag = rt.state.proxy.drag.expect("drag in progress");
    assert!(drag.dragging && drag.to == 2, "drag target: {drag:?}");
    let ([_, lifted_y, _, _], _) = rt.presented(&first_key).expect("lifted row");
    assert!(
        (lifted_y - (y0 + pitch * 2.0)).abs() < 2.0,
        "lifted row follows the pointer: {lifted_y} vs {}",
        y0 + pitch * 2.0
    );
    rt.pointer_up(x, y + pitch * 2.0);
    for i in 1..=40 {
        rt.frame(0.3 + f64::from(i) / 60.0);
    }

    let mut expected = before;
    let moved = expected.remove(0);
    expected.insert(2, moved);
    let after: Vec<String> = rt
        .state
        .app
        .ordered_groups()
        .iter()
        .map(|g| g.name.clone())
        .collect();
    assert_eq!(after, expected);
    assert_eq!(
        rt.state.proxy.selected_group, selected_before,
        "a drag must not select the dragged group"
    );
    assert!(rt.state.proxy.drag.is_none());
    let saved = cmd_rx
        .try_iter()
        .find_map(|c| match c {
            UiCommand::SetProxyGroupOrder { order, .. } => Some(order),
            _ => None,
        })
        .expect("reorder saves settings");
    assert_eq!(saved, expected.as_slice());

    let ys: Vec<f32> = expected
        .iter()
        .map(|n| rt.presented(&format!("grp-{n}")).expect("group row").0[1])
        .collect();
    assert!(
        ys.windows(2).all(|w| w[0] < w[1]),
        "rows must be laid out in the saved order: {ys:?}"
    );

    click_key(&mut rt, &format!("grp-{}", expected[1]), 1.2);
    assert_eq!(
        rt.state.proxy.selected_group.as_deref(),
        Some(expected[1].as_str())
    );
    assert!(rt.state.proxy.drag.is_none());

    let mut cancel = crate::state::GroupDrag::press(1);
    cancel.follow(expected.len(), 200.0, 40.0, 2.0);
    assert_eq!(cancel.shift(1), 200.0);
    assert_eq!(cancel.shift(0), 0.0);
}

#[test]
fn proxies_group_drag_cancel_or_unmount_leaves_no_stale_state() {
    let (mut rt, cmd_rx) = make_runtime(Page::Proxies);
    let names = |rt: &Runtime<UiState>| -> Vec<String> {
        rt.state
            .app
            .ordered_groups()
            .iter()
            .map(|g| g.name.clone())
            .collect()
    };
    let before = names(&rt);
    let first_key = format!("grp-{}", before[0]);
    let drag_down = |rt: &mut Runtime<UiState>, t0: f64| -> (f32, f32) {
        let (x, y) = rt.find(&first_key).expect("first group row");
        rt.pointer_down(x, y);
        rt.frame(t0);
        for step in 1..=8 {
            rt.pointer_move(x, y + 12.0 * step as f32);
            rt.frame(t0 + f64::from(step) * 0.016);
        }
        assert!(rt.state.proxy.drag.is_some_and(|d| d.dragging));
        (x, y + 96.0)
    };

    // Escape cancels: nothing moves or saves, and no later press is swallowed.
    let (x, y) = drag_down(&mut rt, 0.05);
    rt.key(KeyEvent {
        key: Key::Escape,
        mods: Mods::default(),
    });
    rt.frame(0.3);
    rt.pointer_up(x, y);
    rt.frame(0.35);
    assert!(rt.state.proxy.drag.is_none());
    assert!(!rt.state.proxy.drop_swallows_press);
    assert_eq!(names(&rt), before);
    assert!(
        !cmd_rx
            .try_iter()
            .any(|c| matches!(c, UiCommand::SetProxyGroupOrder { .. }))
    );

    // Leaving the page mid-drag (tray / IPC navigation) drops the drag, so the rows come back
    // in their real order.
    let (x, y) = drag_down(&mut rt, 0.5);
    rt.update(|s, _| s.go(Page::Overview));
    rt.frame(0.8);
    rt.pointer_up(x, y);
    rt.frame(0.85);
    assert!(rt.state.proxy.drag.is_none());
    rt.update(|s, _| s.go(Page::Proxies));
    for i in 1..=40 {
        rt.frame(0.9 + f64::from(i) / 60.0);
    }
    let ys: Vec<f32> = before
        .iter()
        .map(|n| rt.presented(&format!("grp-{n}")).expect("group row").0[1])
        .collect();
    assert!(
        ys.windows(2).all(|w| w[0] < w[1]),
        "rows must render in the unchanged order: {ys:?}"
    );
    assert_eq!(names(&rt), before);
}

#[test]
fn proxies_groups_card_wraps_all_group_rows_across_sizes_themes_and_counts() {
    let sizes = [(960.0, 640.0), (1280.0, 820.0)];
    let themes = [ThemePreference::Dark, ThemePreference::Light];

    for theme in themes {
        for size in sizes {
            let label = format!("proxies-{theme:?}-{}x{}", size.0 as u32, size.1 as u32);
            let mut app = AppState::demo_fixture(theme, false);
            app.page = Page::Proxies;
            let expected_groups: Vec<String> = app
                .proxies
                .visible_groups()
                .into_iter()
                .map(|g| g.name.clone())
                .collect();
            assert!(
                expected_groups.len() >= 5,
                "{label}: demo fixture must contain multiple strategy groups"
            );

            let mut rt = Runtime::new(
                UiState::new(app, None),
                shell::view,
                size,
                Env::new(theme == ThemePreference::Dark, 2.0),
            );
            rt.frame(0.0);

            let ([ox, oy, ow, oh], [ix, iy, iw, ih]) =
                assert_card_bounds_invariant(&rt, "px-groups-card", &label);
            let expected_w = if size.0 < 1084.0 { 196.0 } else { 248.0 };
            assert!(
                (ow - expected_w).abs() <= 0.5,
                "{label}: px-groups-card width ({ow}) expected {expected_w}"
            );
            assert!(
                oh >= 300.0,
                "{label}: px-groups-card outer height ({oh}) must wrap all group rows instead of collapsing"
            );

            for grp_name in &expected_groups {
                let row_key = format!("grp-{grp_name}");
                let ([rx, ry, rw, rh], _) = rt
                    .presented(&row_key)
                    .unwrap_or_else(|| panic!("{label}: missing group row '{row_key}'"));
                assert!(
                    rx >= ix + 7.5
                        && rx + rw <= ix + iw - 7.5
                        && ry >= iy + 7.5
                        && ry + rh <= iy + ih - 7.5,
                    "{label}: group row '{row_key}' [{rx}, {ry}, {rw}, {rh}] must sit inside px-groups-card 8pt padding + 1pt border (outer [{ox}, {oy}, {ow}, {oh}])"
                );
            }

            if theme == ThemePreference::Light {
                let pose = rt
                    .presented_pose("px-groups-card")
                    .expect("px-groups-card pose");
                assert!(
                    pose.shadows().iter().any(|sh| !sh.inset),
                    "{label}: light px-groups-card must keep its outer drop shadow"
                );
            }
        }
    }

    for count in [1usize, 16usize] {
        let label = format!("proxies-groups-count-{count}");
        let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
        app.page = Page::Proxies;
        let template = app
            .proxies
            .proxies
            .get("节点选择")
            .cloned()
            .expect("demo fixture has 节点选择");
        app.proxies
            .proxies
            .retain(|k, p| k == "GLOBAL" || !p.is_group());
        for i in 0..count {
            let mut g = template.clone();
            g.name = format!("策略组-{i:02}");
            app.proxies.proxies.insert(g.name.clone(), g);
        }
        let mut ui = UiState::new(app, None);
        ui.proxy.selected_group = Some("策略组-00".into());

        let mut rt = Runtime::new(ui, shell::view, (960.0, 640.0), Env::new(true, 2.0));
        rt.frame(0.0);

        let ([_ox, oy, _ow, oh], _) = assert_card_bounds_invariant(&rt, "px-groups-card", &label);
        let last_key = format!("grp-策略组-{:02}", count - 1);
        let ([_rx, ry, _rw, rh], _) = rt
            .presented(&last_key)
            .unwrap_or_else(|| panic!("{label}: missing {last_key}"));
        assert!(
            ry + rh <= oy + oh - 8.5,
            "{label}: last group '{last_key}' bottom ({}) overflows px-groups-card bottom ({})",
            ry + rh,
            oy + oh
        );
    }
}

#[test]
fn proxies_test_button_guards_core_stopped_and_busy_and_node_grid_memo_skips_unrelated_updates() {
    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(16);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(16);
    let bridge = UiBridge {
        command_tx: cmd_tx,
        event_rx: ev_rx,
        on_waker_ready: None,
        on_ready: None,
        on_quit: None,
    };
    let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
    app.page = Page::Proxies;
    app.core_status = CoreStatus::Stopped;

    let mut rt = Runtime::new(
        UiState::new(app, Some(bridge)),
        shell::view,
        (1280.0, 820.0),
        Env::new(true, 2.0),
    );
    crate::pages::proxies::reset_proxy_grid_build_count();
    rt.frame(0.0);
    assert_eq!(crate::pages::proxies::proxy_grid_build_count(), 1);

    click_key(&mut rt, "px-test", 0.05);
    assert!(rt.state.app.testing_group.is_none());
    assert!(cmd_rx.try_recv().is_err());

    crate::pages::proxies::reset_proxy_grid_build_count();
    rt.update(|s, _| {
        s.show_toast(ToastLevel::Info, "无关通知", None);
    });
    rt.frame(0.10);
    assert_eq!(
        crate::pages::proxies::proxy_grid_build_count(),
        0,
        "unrelated toast must not rebuild memoized proxies node grid"
    );

    ev_tx
        .send(BackendEvent::CoreStatus(CoreStatus::Running {
            version: "0.30.0".into(),
            pid: Some(42),
            started_at_unix: 1000,
            under_helper: false,
        }))
        .expect("send running");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    rt.frame(0.15);

    click_key(&mut rt, "px-test", 0.20);
    assert!(matches!(
        cmd_rx.try_recv().expect("TestGroupDelay dispatched"),
        UiCommand::TestGroupDelay { subscription_id, .. } if subscription_id == rt.state.app.settings.active_subscription_id
    ));
    assert!(rt.state.app.testing_group.is_some());
    assert!(
        crate::pages::proxies::proxy_grid_build_count() >= 1,
        "entering testing state must rebuild node grid"
    );

    click_key(&mut rt, "px-test", 0.25);
    assert!(cmd_rx.try_recv().is_err());

    ev_tx
        .send(BackendEvent::CoreStatus(CoreStatus::Stopped))
        .expect("send stopped");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    rt.frame(0.30);
    assert!(
        rt.state.app.testing_group.is_none(),
        "leaving running state must clear testing_group"
    );
}

#[test]
fn proxy_toolbar_tracks_visible_groups_and_leaf_nodes_across_snapshots() {
    let (mut rt, _) = make_runtime(Page::Proxies);
    rt.update(|s, _| {
        let nodes = &mut s.app.proxies.proxies;
        nodes.retain(|name, _| name == "香港 01");
        for (name, hidden) in [("GLOBAL", false), ("隐藏", true), ("可见", false)] {
            nodes.insert(
                name.into(),
                ProxyNode {
                    name: name.into(),
                    proxy_type: "Selector".into(),
                    all: Some(vec!["香港 01".into()]),
                    now: Some("香港 01".into()),
                    hidden: Some(hidden),
                    ..Default::default()
                },
            );
        }
    });
    rt.frame(0.1);
    assert_eq!(
        texts_under_key(&rt, "tb-subtitle"),
        ["1 个策略组 · 1 个节点"]
    );
    assert!(rt.find("grp-可见").is_some());
    assert!(rt.find("grp-隐藏").is_none());
    assert!(rt.find("grp-GLOBAL").is_none());
    rt.update(|s, _| {
        s.app.proxies.proxies.remove("香港 01");
    });
    rt.frame(0.2);
    assert_eq!(
        texts_under_key(&rt, "tb-subtitle"),
        ["尚未添加节点 · 流量全部直连"]
    );
    assert!(rt.find("grp-可见").is_none());
}

#[test]
fn proxy_delay_sort_preserves_ties_and_restores_recent_order() {
    let (mut rt, commands) = make_runtime(Page::Proxies);
    let names = ["香港 01", "东京 01", "香港 02"];
    rt.update(|s, _| {
        let nodes = &mut s.app.proxies.proxies;
        nodes.get_mut("自动选择").unwrap().all = Some(names.map(str::to_owned).to_vec());
        for (name, delay) in names.into_iter().zip([24, 24, 70]) {
            let node = nodes.get_mut(name).unwrap();
            node.history.clear();
            node.delay = Some(delay);
            s.app.settings.record_recent_node(name);
        }
    });
    let order = |rt: &Runtime<UiState>| {
        rt.elements()
            .into_iter()
            .filter(|el| !el.exiting)
            .filter_map(|el| {
                el.path
                    .rsplit('/')
                    .next()?
                    .strip_prefix("node-自动选择-")
                    .map(str::to_owned)
            })
            .collect::<Vec<_>>()
    };
    rt.frame(0.3);
    click_key(&mut rt, "px-recent", 0.6);
    assert_eq!(order(&rt), ["香港 02", "东京 01", "香港 01"]);
    click_key(&mut rt, "px-sort", 0.9);
    assert_eq!(order(&rt), names);
    click_key(&mut rt, "px-sort", 1.2);
    assert_eq!(order(&rt), ["香港 02", "东京 01", "香港 01"]);
    click_key(&mut rt, "px-recent", 1.5);
    assert_eq!(order(&rt), names);
    assert!(commands.try_recv().is_err());
}
