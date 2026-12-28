use super::*;

#[test]
fn rules_search_matches_config_types_in_live_rows_without_folding_domains() {
    let (mut rt, _rx) = make_runtime(Page::Rules);
    rt.update(|s, _| {
        s.app.rules.rules = [
            ("DomainSuffix", "example.test", "DIRECT"),
            ("IPCIDR", "10.0.0.0/8", "DIRECT"),
            ("Domain", "domainsuffix.test", "IPCIDR"),
        ]
        .into_iter()
        .enumerate()
        .map(|(index, (kind, payload, proxy))| meowoo_model::RuleEntry {
            index,
            rule_type: kind.into(),
            payload: payload.into(),
            proxy: proxy.into(),
            ..Default::default()
        })
        .collect();
    });
    rt.frame(0.05);
    click_key(&mut rt, "rule-search", 0.1);
    for (query, expected, time) in [
        ("DOMAIN-SUFFIX", Some(0), 0.2),
        ("ip-cidr", Some(1), 0.3),
        ("-", None, 0.4),
        ("#3", Some(2), 0.5),
    ] {
        replace_focused_input_via_keyboard(&mut rt, query, time);
        for i in 0..3 {
            assert_eq!(
                rt.find(&format!("rule-{i}")).is_some(),
                Some(i) == expected,
                "{query} row {i}"
            );
        }
    }
}

#[test]
fn cancel_rule_draft_allows_fresh_connection_prefill() {
    let draft = "DOMAIN,previous.test,DIRECT";
    for (close, expected) in [
        ("add-rule-cancel", "DOMAIN,chatgpt.com,OpenAI"),
        ("rule-add-open", draft),
    ] {
        let (mut rt, _rx) = make_runtime(Page::Rules);
        click_key(&mut rt, "rule-add-open", 0.1);
        rt.frame(0.7);
        click_key(&mut rt, "add-rule-input", 0.8);
        replace_focused_input_via_keyboard(&mut rt, draft, 0.9);
        assert_eq!(rt.state.rules.draft.text, draft);
        click_key(&mut rt, close, 1.0);
        assert!(!rt.state.rules.add_open);
        click_key(&mut rt, "nav-Connections", 1.1);
        rt.frame(1.7);
        click_key(&mut rt, "conn-c2", 1.8);
        rt.frame(2.4);
        click_key(&mut rt, "drawer-add-rule", 2.5);
        assert_eq!(rt.state.app.page, Page::Rules);
        assert!(rt.state.rules.add_open);
        assert_eq!(rt.state.rules.draft.text, expected, "{close}");
    }
}

#[test]
fn rules_page_filters_adds_toggles_and_refreshes_providers() {
    let (mut rt, cmd_rx, tx) = make_event_runtime(Page::Rules);

    assert!(rt.find("page-Rules").is_some());
    assert!(rt.find("rule-add-form").is_none());

    click_key(&mut rt, "rule-chip-OpenAI", 0.05);
    assert_eq!(rt.state.rules.policy.as_deref(), Some("OpenAI"));
    click_key(&mut rt, "rule-chip-all", 0.10);
    assert!(rt.state.rules.policy.is_none());

    click_key(&mut rt, "rule-add-open", 0.15);
    assert!(rt.find("rule-add-form").is_some());
    rt.update(|s, _| {
        s.rules
            .draft
            .replace_text("DOMAIN-SUFFIX,rust-lang.org,节点选择");
    });
    rt.frame(0.20);
    click_key(&mut rt, "add-rule-submit", 0.25);
    let UiCommand::AppendRule {
        request_id,
        subscription_id,
        rule,
    } = cmd_rx.try_recv().expect("AppendRule dispatched")
    else {
        panic!("append rule")
    };
    assert_eq!(
        subscription_id,
        rt.state.app.settings.active_subscription_id
    );
    assert_eq!(rule, "DOMAIN-SUFFIX,rust-lang.org,节点选择");

    click_key(&mut rt, "rule-sw-0", 0.27);
    click_key(&mut rt, "rule-up-0", 0.28);
    assert!(
        cmd_rx.try_recv().is_err(),
        "ignore index-based edits until the insertion completes"
    );
    tx.send(BackendEvent::RuleSaved {
        request_id,
        index: None,
    })
    .unwrap();
    rt.update(|s, _| {
        s.drain_backend_events();
    });
    rt.frame(0.29);
    click_key(&mut rt, "rule-sw-0", 0.30);
    assert!(matches!(
        cmd_rx.try_recv().expect("ToggleRule dispatched"),
        UiCommand::ToggleRule { index: 0, .. }
    ));

    click_key(&mut rt, "rp-refresh-all", 0.35);
    assert_eq!(
        cmd_rx
            .try_recv()
            .expect("RefreshAllRuleProviders dispatched"),
        UiCommand::RefreshAllRuleProviders
    );
}

#[test]
fn rules_empty_vs_filtered_no_match_and_clear_filter() {
    let mut empty_app = AppState::default();
    empty_app.page = Page::Rules;
    let mut empty_rt = Runtime::new(
        UiState::new(empty_app, None),
        shell::view,
        (960.0, 640.0),
        Env::new(true, 2.0),
    );
    empty_rt.frame(0.0);
    assert!(empty_rt.find("rule-empty-state").is_some());
    assert!(empty_rt.find("rule-clear-filter").is_none());
    assert!(empty_rt.find("rule-count-summary").is_none());
    assert_eq!(
        texts_under_key(&empty_rt, "rule-empty-state"),
        vec!["暂无规则"]
    );

    let (mut rt, _cmd_rx) = make_runtime(Page::Rules);
    let total = rt.state.app.rules.rules.len();
    assert!(total > 0);
    assert!(rt.find("rule-count-summary").is_none());

    click_key(&mut rt, "rule-chip-OpenAI", 0.05);
    let openai_count = rt
        .state
        .app
        .rules
        .rules
        .iter()
        .filter(|r| r.proxy == "OpenAI")
        .count();
    assert!(openai_count > 0);
    assert_eq!(
        texts_under_key(&rt, "rule-filtered-count"),
        vec![format!("{openai_count} / {total}")]
    );
    rt.update(|s, _| {
        s.rules.search.replace_text("bilibili");
    });
    rt.frame(0.10);
    assert_eq!(
        texts_under_key(&rt, "rule-filtered-count"),
        vec![format!("0 / {total}")]
    );
    let empty_texts = texts_under_key(&rt, "rule-empty-state");
    assert!(
        empty_texts
            .iter()
            .any(|t| t == "没有符合 OpenAI · 「bilibili」 的规则"),
        "expected rule no-match headline, got: {empty_texts:?}"
    );
    assert!(
        empty_texts
            .iter()
            .any(|t| t == &format!("当前共有 {total} 条规则")),
        "expected total rules subtitle, got: {empty_texts:?}"
    );

    click_key(&mut rt, "rule-clear-filter", 0.15);
    assert!(rt.state.rules.policy.is_none());
    assert!(rt.state.rules.search.text.is_empty());
    assert!(rt.find("rule-empty-state").is_none());
    assert!(rt.find("rule-count-summary").is_none());
    assert!(rt.find("rule-0").is_some());
}

#[test]
fn rules_multi_providers_wrap_cleanly_at_960x640_and_search_is_case_insensitive() {
    use meowoo_model::RuleProviderEntry;

    for (theme, dark) in [
        (ThemePreference::Dark, true),
        (ThemePreference::Light, false),
    ] {
        let mut app = AppState::demo_fixture(theme, false);
        app.page = Page::Rules;
        for extra in [
            ("apple-cn", "Domain", 312),
            ("reject-ads", "Domain", 48_900),
        ] {
            app.rule_providers.providers.insert(
                extra.0.into(),
                RuleProviderEntry {
                    name: extra.0.into(),
                    provider_type: "Rule".into(),
                    behavior: extra.1.into(),
                    format: "MrsRule".into(),
                    vehicle_type: "HTTP".into(),
                    rule_count: extra.2,
                    updated_at: "1 小时前更新".into(),
                },
            );
        }
        assert_eq!(app.rule_providers.providers.len(), 6);

        let mut rt = Runtime::new(
            UiState::new(app, None),
            shell::view,
            (960.0, 640.0),
            Env::new(dark, 2.0),
        );
        rt.frame(0.0);

        let keys: Vec<String> = rt
            .state
            .app
            .rule_providers
            .providers
            .keys()
            .map(|k| format!("rp-card-{k}"))
            .collect();
        let mut rects = Vec::new();
        for key in &keys {
            let (rect, _) = assert_card_bounds_invariant(&rt, key, &format!("rules-6-{theme:?}"));
            assert!(
                rect[0] + rect[2] <= 960.0 - 23.0,
                "{theme:?}: {key} overflowed right bound: {rect:?}"
            );
            assert!(
                rect[2] >= 200.0,
                "{theme:?}: {key} squished too narrow ({}) instead of wrapping cleanly",
                rect[2]
            );
            rects.push(rect);
        }
        let min_y = rects.iter().map(|r| r[1]).fold(f32::INFINITY, f32::min);
        let max_y = rects.iter().map(|r| r[1]).fold(f32::NEG_INFINITY, f32::max);
        assert!(
            max_y - min_y >= 50.0,
            "{theme:?}: 6 rule providers should wrap into multiple rows (min_y={min_y}, max_y={max_y})"
        );
        for i in 0..rects.len() {
            for j in (i + 1)..rects.len() {
                assert_eq!(
                    rect_intersection_area(rects[i], rects[j]),
                    0.0,
                    "{theme:?}: provider cards {i} and {j} overlapped"
                );
            }
        }
        let ([_, _, _, sh], _) = rt
            .presented("rule-list-scroll")
            .expect("rule-list-scroll presented");
        assert!(
            sh >= 120.0,
            "{theme:?}: rule-list-scroll must remain usable with 6 providers (got {sh})"
        );
    }

    let (mut rt, _cmd_rx) = make_runtime(Page::Rules);
    rt.update(|s, _| {
        s.rules.search.replace_text("domain-suffix");
    });
    rt.frame(0.05);
    assert!(rt.find("rule-empty-state").is_none());
    rt.update(|s, _| {
        s.rules.search.replace_text("节点选择");
    });
    rt.frame(0.10);
    assert!(rt.find("rule-empty-state").is_none());
}

#[test]
fn rules_page_locks_system_hosts_prefix_rows_from_toggle_and_reorder() {
    let (mut rt, cmd_rx) = make_runtime(Page::Rules);
    rt.update(|s, _| {
        s.app.apply_event(BackendEvent::SystemHostsRuleCount(2));
    });
    rt.frame(0.05);

    // Locked `/etc/hosts` switches must stay compact (26x15) and column-aligned with managed rows.
    let (locked_sw, _) = rt.presented("rule-sw-0").expect("rule-sw-0 presented");
    let (managed_sw, _) = rt.presented("rule-sw-2").expect("rule-sw-2 presented");
    assert!(
        (locked_sw[2] - 26.0).abs() <= 0.5 && (locked_sw[3] - 15.0).abs() <= 0.5,
        "locked /etc/hosts switch must stay compact 26x15, got {locked_sw:?}"
    );
    assert!(
        (locked_sw[0] - managed_sw[0]).abs() <= 0.5 && (locked_sw[2] - managed_sw[2]).abs() <= 0.5,
        "locked switch {locked_sw:?} must align cleanly with managed switch {managed_sw:?}"
    );

    // Clicking locked prefix rows (0 and 1) must not emit ToggleRule or ReorderRule.
    click_key(&mut rt, "rule-up-0", 0.10);
    click_key(&mut rt, "rule-sw-0", 0.15);
    click_key(&mut rt, "rule-up-1", 0.20);
    click_key(&mut rt, "rule-sw-1", 0.25);
    assert!(
        cmd_rx.try_recv().is_err(),
        "locked /etc/hosts prefix rows must not dispatch rule commands"
    );

    // The first managed rule (index 2) moves DOWN to index 3 rather than up into prefix row 1.
    let revision = rt
        .state
        .app
        .rules
        .edit_revision(rt.state.app.settings.active_subscription_id.as_deref());
    click_key(&mut rt, "rule-up-2", 0.30);
    assert_eq!(
        cmd_rx.try_recv().expect("first managed rule moves down"),
        UiCommand::ReorderRule {
            revision,
            from: 2,
            to: 3
        }
    );

    // Subsequent managed rules (index 3) move UP to index 2 (staying below locked prefix).
    let revision = rt
        .state
        .app
        .rules
        .edit_revision(rt.state.app.settings.active_subscription_id.as_deref());
    click_key(&mut rt, "rule-up-3", 0.35);
    assert_eq!(
        cmd_rx.try_recv().expect("managed rule moves up safely"),
        UiCommand::ReorderRule {
            revision,
            from: 3,
            to: 2
        }
    );

    click_key(&mut rt, "rule-sw-2", 0.40);
    assert!(matches!(
        cmd_rx.try_recv().expect("managed rule toggles"),
        UiCommand::ToggleRule { index: 2, .. }
    ));
}

#[test]
fn rules_show_unreachable_rows_and_preserve_pending_draft_on_failure() {
    let (mut rt, rx) = make_runtime(Page::Rules);
    let (tx, events) = mpsc::sync_channel(4);
    rt.update(|s, _| {
        s.bridge.as_mut().unwrap().event_rx = events;
        s.app.rules.rules = vec![
            meowoo_model::RuleEntry {
                rule_type: "Match".into(),
                proxy: "DIRECT".into(),
                ..Default::default()
            },
            meowoo_model::RuleEntry {
                index: 1,
                rule_type: "DOMAIN".into(),
                payload: "a.test".into(),
                proxy: "DIRECT".into(),
                ..Default::default()
            },
        ];
    });
    rt.frame(0.1);
    let revision = rt
        .state
        .app
        .rules
        .edit_revision(rt.state.app.settings.active_subscription_id.as_deref());
    click_key(&mut rt, "rule-before-1", 0.2);
    assert_eq!(
        rx.try_recv().unwrap(),
        UiCommand::ReorderRule {
            revision,
            from: 1,
            to: 0
        }
    );
    click_key(&mut rt, "rule-add-open", 0.3);
    assert!(
        texts_under_key(&rt, "rule-position")
            .join("")
            .contains("第 2 条")
    );
    let raw = "DOMAIN,example.test,DIRECT";
    rt.update(|s, _| s.rules.draft.replace_text(raw));
    rt.frame(0.4);
    click_key(&mut rt, "add-rule-submit", 0.5);
    let UiCommand::AppendRule {
        request_id,
        subscription_id,
        rule,
    } = rx.try_recv().unwrap()
    else {
        panic!("append rule")
    };
    assert_eq!(
        subscription_id,
        rt.state.app.settings.active_subscription_id
    );
    assert_eq!(rule, raw);
    click_key(&mut rt, "rule-add-open", 0.61);
    tx.send(BackendEvent::RuleSaved {
        request_id,
        index: None,
    })
    .unwrap();
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    assert!(rt.state.rules.add_open);
    assert_eq!(rt.state.rules.draft.text, raw);
    rt.frame(0.7);
    click_key(&mut rt, "add-rule-submit", 0.8);
    let UiCommand::AppendRule {
        request_id: retry, ..
    } = rx.try_recv().unwrap()
    else {
        panic!("retry rule")
    };
    assert_ne!(retry, request_id);
    tx.send(BackendEvent::RuleSaved {
        request_id,
        index: None,
    })
    .unwrap();
    rt.update(|s, _| {
        s.drain_backend_events();
        assert!(!s.rules.add_open);
        assert_eq!(s.rules.pending.as_ref().unwrap().request_id, retry);
    });
    tx.send(BackendEvent::RuleSaved {
        request_id: retry,
        index: Some(1),
    })
    .unwrap();
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    assert_eq!(rt.state.rules.search.text, "#2");
}

#[test]
fn rule_paging_keeps_policy_choices_and_absolute_indices_beyond_visible_rows() {
    let (mut rt, _rx) = make_runtime(Page::Rules);
    rt.update(|s, _| {
        s.rules.limit = 1;
        s.rules.search.replace_text("DOMAIN-SUFFIX");
        s.rules.policy = Some("DIRECT".into());
        s.app.rules.rules = ["DIRECT", "REJECT", "DIRECT"]
            .into_iter()
            .enumerate()
            .map(|(index, proxy)| meowoo_model::RuleEntry {
                index,
                proxy: proxy.into(),
                payload: format!("{index}.test"),
                rule_type: "DomainSuffix".into(),
                ..Default::default()
            })
            .collect();
    });
    rt.frame(0.1);
    assert_eq!(texts_under_key(&rt, "rule-filtered-count"), ["2 / 3"]);
    assert!(rt.find("rule-chip-REJECT").is_some());
    assert!(rt.find("rule-2").is_none());
    click_key(&mut rt, "rule-load-more", 0.6);
    assert!(rt.find("rule-2").is_some());
    assert!(rt.find("rule-1").is_none());
    assert!(rt.find("rule-load-more").is_none());
    click_key(&mut rt, "rule-chip-REJECT", 1.0);
    assert_eq!(texts_under_key(&rt, "rule-filtered-count"), ["1 / 3"]);
    assert!(rt.find("rule-1").is_some());
}

#[test]
fn unfiltered_first_rule_page_keeps_the_seven_smallest_unique_policies() {
    let (mut rt, _) = make_runtime(Page::Rules);
    rt.update(|s, _| {
        s.rules.limit = 1;
        s.app.rules.rules = ["z", "g", "h", "f", "d", "c", "b", "g", "", "e", "a"]
            .into_iter()
            .enumerate()
            .map(|(index, proxy)| meowoo_model::RuleEntry {
                index,
                proxy: proxy.into(),
                payload: format!("{index}.example"),
                rule_type: "Domain".into(),
                ..Default::default()
            })
            .collect();
    });
    rt.frame(0.3);
    assert!(rt.find("rule-0").is_some());
    assert!(rt.find("rule-1").is_none());
    assert!(rt.find("rule-filtered-count").is_none());
    let keys = rt
        .elements()
        .into_iter()
        .filter(|el| !el.exiting)
        .filter_map(|el| {
            el.path
                .rsplit('/')
                .next()?
                .strip_prefix("rule-chip-")
                .map(str::to_owned)
        })
        .collect::<Vec<_>>();
    assert_eq!(keys, ["all", "a", "b", "c", "d", "e", "f", "g"]);
    click_key(&mut rt, "rule-chip-a", 0.6);
    assert!(rt.find("rule-10").is_some());
    assert_eq!(texts_under_key(&rt, "rule-filtered-count"), ["1 / 11"]);
}

#[test]
fn overflow_provider_grid_scrolls_to_a_single_refresh_without_moving_rules() {
    let (mut rt, rx, _) = make_sized_event_runtime(Page::Rules, (960.0, 640.0));
    rt.update(|s, _| {
        s.app.rule_providers.providers = (1..=9)
            .map(|i| {
                let name = format!("set-{i}");
                let entry = meowoo_model::RuleProviderEntry {
                    name: name.clone(),
                    behavior: "Domain".into(),
                    ..Default::default()
                };
                (name, entry)
            })
            .collect();
    });
    rt.frame(0.1);
    rt.frame(0.6);
    let table = rt.presented("rule-table-header").unwrap().0;
    let grid = rt.presented("rp-cards-grid").unwrap().0;
    let last = rt.presented("rp-ref-set-9").unwrap().0;
    assert!(last[1] + last[3] > grid[1] + grid[3]);
    rt.update(|_, tx| tx.scroll_center_in_instant("rp-cards-grid", "rp-ref-set-9"));
    rt.frame(0.7);
    assert_eq!(rt.presented("rule-table-header").unwrap().0, table);
    click_key(&mut rt, "rp-ref-set-9", 0.8);
    assert_eq!(
        rx.try_recv().unwrap(),
        UiCommand::RefreshRuleProvider("set-9".into())
    );
    assert!(rx.try_recv().is_err());
}

#[test]
fn rule_position_tracks_enabled_fallback_even_when_filtered_out() {
    let (mut rt, rx) = make_runtime(Page::Rules);
    rt.update(|s, _| {
        s.app.mode = OutboundMode::Global;
        s.app.settings.active_subscription_id = None;
        s.app.rules.rules.truncate(2);
        let fallback = &mut s.app.rules.rules[1];
        fallback.rule_type = "FINAL".into();
        fallback.extra.disabled = true;
        s.rules.search.replace_text("#1");
        s.rules.draft.replace_text("MATCH,DIRECT");
    });
    rt.frame(0.1);
    click_key(&mut rt, "rule-add-open", 0.2);
    assert_eq!(
        texts_under_key(&rt, "rule-position"),
        ["默认配置 · 末尾第 3 条 · 切回规则模式后生效"]
    );
    rt.update(|s, _| s.app.rules.rules[1].extra.disabled = false);
    rt.frame(0.3);
    assert_eq!(
        texts_under_key(&rt, "rule-position"),
        ["已有启用的兜底规则，请先停用原规则"]
    );
    assert_eq!(rt.state.rules.draft.text, "MATCH,DIRECT");
    assert!(rx.try_recv().is_err());
}

#[test]
fn sparse_rule_indices_cannot_dispatch_an_out_of_bounds_move() {
    let (mut rt, rx) = make_runtime(Page::Rules);
    rt.update(|s, _| {
        s.app.rules.rules.truncate(2);
        s.app.rules.rules[1].index = 3;
    });
    rt.frame(0.1);
    let before = rt.state.app.rules.rules.clone();
    click_key(&mut rt, "rule-up-3", 0.2);
    assert!(rx.try_recv().is_err());
    assert_eq!(rt.state.app.rules.rules, before);
}

#[test]
fn pending_rule_blocks_resubmission_and_failure_preserves_a_new_draft() {
    let (mut rt, rx, events) = make_event_runtime(Page::Rules);
    click_key(&mut rt, "rule-add-open", 0.1);
    rt.update(|s, _| s.rules.draft.replace_text("DOMAIN,first.test,DIRECT"));
    rt.frame(0.3);
    click_key(&mut rt, "add-rule-submit", 0.4);
    let UiCommand::AppendRule { request_id, .. } = rx.try_recv().unwrap() else {
        panic!("missing first rule")
    };
    click_key(&mut rt, "rule-add-open", 0.7);
    let next = "DOMAIN,second.test,REJECT";
    rt.update(|s, _| s.rules.draft.replace_text(next));
    rt.frame(1.0);
    click_key(&mut rt, "add-rule-submit", 1.1);
    assert!(rx.try_recv().is_err());
    assert_eq!(
        rt.state.app.toast.as_ref().unwrap().title,
        "上一条规则正在保存"
    );
    events
        .send(BackendEvent::RuleSaved {
            request_id,
            index: None,
        })
        .unwrap();
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    assert!(rt.state.rules.pending.is_none() && rt.state.rules.add_open);
    assert_eq!(rt.state.rules.draft.text, next);
    rt.frame(1.2);
    click_key(&mut rt, "add-rule-submit", 1.3);
    assert!(
        matches!(rx.try_recv(), Ok(UiCommand::AppendRule { request_id: id, rule, .. }) if id != request_id && rule == next)
    );
}

#[test]
fn late_rule_replies_do_not_restore_another_subscription_or_steal_search_focus() {
    for switch_scope in [true, false] {
        let (mut rt, rx, events) = make_event_runtime(Page::Rules);
        rt.update(|s, _| {
            s.rules.search.replace_text("example");
            s.rules.policy = Some("DIRECT".into());
            s.rules.add_open = true;
            s.rules.draft.replace_text("DOMAIN,private.test,DIRECT");
        });
        rt.frame(0.1);
        rt.frame(0.5);
        click_key(&mut rt, "add-rule-submit", 0.6);
        let UiCommand::AppendRule { request_id, .. } = rx.try_recv().unwrap() else {
            panic!("missing append")
        };
        if switch_scope {
            let subs = rt.state.app.settings.subscriptions.clone();
            events
                .send(BackendEvent::Subscriptions(
                    subs,
                    Some("backup-local".into()),
                ))
                .unwrap();
        } else {
            click_key(&mut rt, "nav-Connections", 0.7);
        }
        events
            .send(BackendEvent::RuleSaved {
                request_id,
                index: (!switch_scope).then_some(0),
            })
            .unwrap();
        rt.update(|s, _| {
            assert!(s.drain_backend_events());
        });
        assert!(rt.state.rules.pending.is_none());
        assert!(!rt.state.rules.add_open && rt.state.rules.draft.text.is_empty());
        assert_eq!(rt.state.rules.search.text, "example");
        assert_eq!(rt.state.rules.policy.as_deref(), Some("DIRECT"));
        if switch_scope {
            assert_eq!(
                rt.state.app.settings.active_subscription_id.as_deref(),
                Some("backup-local")
            );
        } else {
            assert_eq!(rt.state.app.page, Page::Connections);
        }
    }
}
