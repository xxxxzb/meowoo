use meowoo_model::{
    BackendEvent, CoreConfigSnapshot, CoreStatus, DelayHistoryEntry, ThemePreference, UpdateRestore,
};

use super::*;
use crate::TrayMenuSnapshot;

fn running() -> AppState {
    let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
    app.apply_event(BackendEvent::ActivePort(Port::DEV_MIXED));
    app.apply_event(BackendEvent::ExitChecking(12));
    app.apply_event(BackendEvent::ExitIp {
        request: 12,
        checked_at: 123,
        ip: Some("203.0.113.24".into()),
        country: None,
        location: None,
    });
    app
}

fn set_shortcuts(app: &mut AppState, favorites: &[String], recent: &[String]) {
    let key = app.settings.active_rule_scope_key().to_owned();
    let scope = app.settings.subscription_states.entry(key).or_default();
    scope.node_favorites = Some(favorites.to_vec());
    scope.node_recents = Some(recent.to_vec());
}

fn quick(app: &AppState) -> TrayQuickActions {
    TrayMenuSnapshot::from_app(app).quick
}

#[test]
fn subscription_check_and_budget_track_the_live_subscription_not_the_stats_tab() {
    let mut app = running();
    let first = quick(&app);
    assert!(first.subscriptions.title.contains("Nebula Cloud"));
    assert!(first.subscriptions.choices[0].selected);
    let next = &first.subscriptions.choices[1];
    assert!(!next.selected);
    assert_eq!(
        next.target,
        TraySelection::SwitchSubscription("backup-local".into())
    );
    assert!(first.usage_line.contains("预计够用"));
    assert!(
        first
            .budget
            .as_deref()
            .is_some_and(|b| b.starts_with("每日可用"))
    );

    app.apply_event(BackendEvent::Subscriptions(
        app.settings.subscriptions.clone(),
        Some("backup-local".into()),
    ));
    assert_eq!(
        app.stats.selected_subscription_id.as_deref(),
        Some("nebula")
    );
    let switched = quick(&app);
    assert!(switched.subscriptions.title.contains("Backup · 自建"));
    assert!(!switched.subscriptions.choices[0].selected);
    assert!(switched.subscriptions.choices[1].selected);
    assert!(switched.usage_line.contains("余 36.00 GB"));
    assert!(switched.usage_line.contains("预计超额"));
    assert!(switched.usage_line.contains("本地估算"));
    let budget = switched.budget.unwrap();
    assert!(
        budget.contains("约 4 天用完") && budget.contains("3 GB/天"),
        "{budget}"
    );

    app.apply_event(BackendEvent::Subscriptions(Vec::new(), None));
    let empty = quick(&app);
    assert_eq!(empty.subscriptions.title, "订阅　未选择");
    assert!(empty.subscriptions.choices.is_empty());
    assert!(empty.budget.is_none());
    assert!(empty.usage_line.contains("未设置"));
}

#[test]
fn threshold_is_visible_alongside_the_forecast_even_after_notification() {
    let mut app = running();
    let cfg = app.settings.usage_estimate_mut(Some("nebula"));
    cfg.alert_thresholds_pct = vec![75, 85];
    cfg.fired_alerts_by_cycle.insert(
        app.stats.usage_telemetry_by_sub["nebula"].cycle_key.clone(),
        vec![75, 85],
    );
    app.settings.subscriptions[0].used_bytes = Some(172 << 30);
    let cycle = app.stats.usage_telemetry_by_sub.get_mut("nebula").unwrap();
    cycle.elapsed_days = cycle.cycle_days - 1;
    let menu = quick(&app);
    assert!(menu.usage_line.contains("预计够用"), "{}", menu.usage_line);
    assert!(menu.usage_alert);
    assert!(menu.usage_line.contains("用量已达 85%"));
    assert!(!menu.usage_line.contains("75%"));
    assert!(menu.budget.is_some());

    app.stats.usage_telemetry_by_sub.clear();
    let waiting = quick(&app);
    assert!(waiting.usage_line.contains("暂无预测"));
    assert!(waiting.usage_line.contains("用量已达 85%"));
    assert!(waiting.budget.is_none());
    app.settings.subscriptions[0].used_bytes = Some(149 << 30);
    assert!(!quick(&app).usage_alert);
    assert!(!quick(&app).usage_line.contains("已达"));
    app.settings.subscriptions[0].used_bytes = Some(172 << 30);
    app.settings
        .usage_estimate_mut(Some("nebula"))
        .alerts_enabled = false;
    assert!(!quick(&app).usage_alert);
    assert!(!quick(&app).usage_line.contains("已达"));
}

#[test]
fn exhausted_untrusted_and_degraded_usage_do_not_offer_misleading_forecasts() {
    const GB: u64 = 1 << 30;
    let mut app = running();
    let sub = &mut app.settings.subscriptions[0];
    sub.usage_sync_error = Some("error at secret.example".into());
    sub.used_bytes = Some(160 * GB);
    let degraded = quick(&app);
    assert!(degraded.usage_line.contains("同步失败"));
    assert!(degraded.usage_line.contains("余 40.00 GB"));
    assert!(!degraded.usage_line.contains("secret"));

    app.settings.subscriptions[0].usage_sync_error = None;
    let cycle = app.stats.usage_telemetry_by_sub.get_mut("nebula").unwrap();
    cycle.elapsed_days = cycle.cycle_days;
    let last_day = quick(&app);
    assert!(
        !last_day
            .budget
            .as_deref()
            .is_some_and(|s| s.contains("每天"))
    );

    app.stats.usage_telemetry_by_sub.clear();
    assert!(quick(&app).budget.is_none());
    assert!(quick(&app).usage_line.contains("暂无预测"));

    app.settings.subscriptions[0].used_bytes = Some(200 * GB);
    assert!(quick(&app).usage_line.contains("已用尽"));
    app.settings.subscriptions[0].used_bytes = Some(202 * GB);
    assert!(quick(&app).usage_line.contains("已超额 2.00 GB"));
    assert!(quick(&app).budget.is_none());
}

#[test]
fn same_named_proxy_targets_are_rebound_when_the_subscription_changes() {
    let mut app = running();
    let names = ["香港 01".into()];
    set_shortcuts(&mut app, &names, &names);
    let old = TrayMenuSnapshot::from_app(&app);
    let same_named = app.proxies.clone();
    app.apply_event(BackendEvent::Subscriptions(
        app.settings.subscriptions.clone(),
        Some("backup-local".into()),
    ));
    set_shortcuts(&mut app, &names, &names);
    let pending = TrayMenuSnapshot::from_app(&app);
    assert!(pending.groups.groups.is_empty());
    assert!(pending.quick.favorites.choices.is_empty());
    assert!(pending.quick.recent.choices.is_empty());
    app.apply_event(BackendEvent::Proxies(same_named));
    let new = TrayMenuSnapshot::from_app(&app);
    assert_eq!(old.groups.groups, new.groups.groups);
    assert_eq!(
        old.groups.diff_action(&new.groups, false),
        crate::ProxyMenuSyncAction::Rebuild
    );
    for (menu, id) in [(old, "nebula"), (new, "backup-local")] {
        assert_eq!(menu.groups.subscription_id.as_deref(), Some(id));
        for choices in [menu.quick.favorites, menu.quick.recent] {
            assert_eq!(
                choices.choices[0].target,
                TraySelection::SelectProxy {
                    subscription_id: Some(id.into()),
                    group: "节点选择".into(),
                    node: "香港 01".into(),
                }
            );
        }
    }
}

#[test]
fn shortcuts_follow_the_active_chain_preserve_order_and_skip_stale_targets() {
    let mut app = running();
    let favorites = [
        "已删除",
        "香港 01",
        "自动选择",
        "DIRECT",
        "香港 01",
        "东京 01",
    ]
    .map(String::from);
    let recent = ["东京 01", "香港 01"].map(String::from);
    set_shortcuts(&mut app, &favorites, &recent);
    let menu = TrayQuickActions::from_app(&app);
    assert_eq!(menu.exit_line, "节点　东京 03 · 38 ms");
    assert_eq!(menu.favorites.choices.len(), 2);
    assert_eq!(menu.favorites.title, "常用节点");
    assert_eq!(menu.favorites.choices[0].label, "香港 01 · 62 ms");
    assert_eq!(menu.recent.title, "最近使用");
    assert_eq!(menu.recent.choices[0].label, "东京 01 · 44 ms");
    assert_eq!(
        menu.favorites.choices[0].target,
        TraySelection::SelectProxy {
            subscription_id: Some("nebula".into()),
            group: "节点选择".into(),
            node: "香港 01".into(),
        }
    );
    app.proxies.proxies.get_mut("节点选择").unwrap().now = Some("香港 01".into());
    let switched = TrayQuickActions::from_app(&app);
    assert!(switched.favorites.choices[0].selected);
    assert!(switched.recent.choices[1].selected);

    app.mode = OutboundMode::Global;
    app.proxies.proxies.remove("GLOBAL");
    let waiting = TrayQuickActions::from_app(&app);
    assert!(waiting.favorites.choices.is_empty());
    assert_eq!(waiting.exit_line, "节点　未选择");
    app.proxies.proxies.insert(
        "GLOBAL".into(),
        ProxyNode {
            name: "GLOBAL".into(),
            proxy_type: "Selector".into(),
            all: Some(vec!["节点选择".into(), "东京 01".into()]),
            now: Some("节点选择".into()),
            ..Default::default()
        },
    );
    let global = TrayQuickActions::from_app(&app);
    assert_eq!(
        global.recent.choices[0].target,
        TraySelection::SelectProxy {
            subscription_id: Some("nebula".into()),
            group: "GLOBAL".into(),
            node: "东京 01".into(),
        }
    );
    assert_eq!(
        global.recent.choices[1].target,
        switched.recent.choices[1].target
    );

    app.proxies.proxies.get_mut("GLOBAL").unwrap().now = Some("东京 01".into());
    let pinned = TrayQuickActions::from_app(&app);
    assert_eq!(
        pinned.recent.choices.len(),
        1,
        "must not edit an unrelated group"
    );
    assert!(pinned.recent.choices[0].selected);

    app.mode = OutboundMode::Direct;
    let direct = TrayQuickActions::from_app(&app);
    assert_eq!(direct.exit_line, "节点　直连");
    assert!(direct.recent.choices.is_empty() && direct.favorites.choices.is_empty());
}

#[test]
fn primary_rule_limits_shortcuts_to_the_current_selectable_path() {
    let mut app = running();
    app.proxies.proxies.insert(
        "出口B".into(),
        ProxyNode {
            name: "出口B".into(),
            proxy_type: "Selector".into(),
            all: Some(vec!["香港 01".into()]),
            now: Some("香港 01".into()),
            ..Default::default()
        },
    );
    let names = ["东京 01".into(), "香港 01".into()];
    set_shortcuts(&mut app, &names, &names);
    app.rules.rules.last_mut().unwrap().proxy = "出口B".into();
    let menu = TrayQuickActions::from_app(&app);
    assert_eq!(menu.exit_line, "节点　香港 01 · 62 ms");
    for choices in [menu.favorites.choices, menu.recent.choices] {
        assert_eq!(choices.len(), 1);
        assert_eq!(
            choices[0].target,
            TraySelection::SelectProxy {
                subscription_id: Some("nebula".into()),
                group: "出口B".into(),
                node: "香港 01".into()
            }
        );
    }
    app.proxies.proxies.get_mut("出口B").unwrap().proxy_type = "LoadBalance".into();
    for (target, expected) in [
        ("出口B", "节点　香港 01 · 62 ms"),
        ("香港 01", "节点　香港 01 · 62 ms"),
        ("DIRECT", "节点　直连"),
        ("REJECT", "节点　拒绝连接"),
    ] {
        app.rules.rules.last_mut().unwrap().proxy = target.into();
        let menu = TrayQuickActions::from_app(&app);
        assert_eq!(menu.exit_line, expected);
        assert!(menu.favorites.choices.is_empty() && menu.recent.choices.is_empty());
    }
}

#[test]
fn exit_latency_distinguishes_no_measurement_running_test_and_failed_test() {
    let mut app = running();
    let node = app.proxies.proxies.get_mut("东京 03").unwrap();
    node.delay = None;
    node.history.clear();
    assert_eq!(quick(&app).exit_line, "节点　东京 03");
    let testing = |testing| BackendEvent::GroupDelayTesting {
        group: "自动选择".into(),
        testing,
    };
    app.apply_event(testing(true));
    assert!(quick(&app).exit_line.contains("测速中"));
    app.apply_event(testing(false));
    app.proxies
        .proxies
        .get_mut("东京 03")
        .unwrap()
        .history
        .push(DelayHistoryEntry::default());
    assert!(quick(&app).exit_line.contains("测速超时"));
    let node = app.proxies.proxies.get_mut("东京 03").unwrap();
    node.history.clear();
    node.delay = Some(0);
    assert!(quick(&app).exit_line.contains("测速失败"));
}

#[test]
fn private_labels_keep_action_targets_but_hide_every_visible_identifier() {
    let mut app = running();
    app.settings.subscriptions[1].name = "私人订阅.example".into();
    let names = ["东京 03".into(), "香港 01".into()];
    set_shortcuts(&mut app, &names, &names);
    app.settings.privacy_mode = true;
    let private = TrayMenuSnapshot::from_app(&app);
    app.settings.privacy_mode = false;
    let quick = &private.quick;
    assert_eq!(quick.subscriptions.title, "订阅　第 1 项");
    assert_eq!(quick.subscriptions.choices[1].label, "订阅 2");
    assert_eq!(
        quick.subscriptions.choices[1].target,
        TraySelection::SwitchSubscription("backup-local".into())
    );
    assert_eq!(quick.exit_line, "节点　已隐藏 · 38 ms");
    assert!(quick.check_title.contains("已隐藏"));
    assert!(!quick.check_title.contains("203.0.113.24"));
    for menu in [&quick.favorites, &quick.recent] {
        assert!(!menu.title.contains("东京"));
        assert!(
            menu.choices
                .iter()
                .all(|item| item.label.starts_with("节点 "))
        );
        assert_eq!(
            menu.choices[1].target,
            TraySelection::SelectProxy {
                subscription_id: Some("nebula".into()),
                group: "节点选择".into(),
                node: "香港 01".into(),
            }
        );
    }
    for group in &private.groups.groups {
        assert!(group.title.starts_with("策略组 "));
        assert!(
            group
                .nodes
                .iter()
                .all(|node| node.label.starts_with("选项 "))
        );
    }
    assert_eq!(
        private
            .groups
            .diff_action(&TrayMenuSnapshot::from_app(&app).groups, false),
        crate::ProxyMenuSyncAction::UpdateInPlace
    );
}

#[test]
fn copy_uses_only_the_serving_port_and_never_the_saved_default() {
    let mut app = running();
    assert_eq!(app.settings.mixed_port, Port::DEFAULT_MIXED);
    let current = quick(&app).copy_port.unwrap();
    assert_eq!(TrayCopy::Address.text(current), "http://127.0.0.1:17890");
    app.apply_event(BackendEvent::Config(CoreConfigSnapshot {
        mixed_port: 27891,
        ..Default::default()
    }));
    let menu = TrayMenuSnapshot::from_app(&app);
    assert!(menu.status_line.title.starts_with("端口　27891"));
    let port = menu.quick.copy_port.unwrap();
    assert_eq!(TrayCopy::Address.text(port), "http://127.0.0.1:27891");
    assert_eq!(
        TrayCopy::Terminal.text(port),
        "export http_proxy=http://127.0.0.1:27891 https_proxy=http://127.0.0.1:27891 all_proxy=socks5h://127.0.0.1:27891"
    );
    app.update_restore = UpdateRestore::WaitingForPort;
    let blocked = TrayMenuSnapshot::from_app(&app);
    assert!(
        blocked
            .status_line
            .title
            .starts_with("⚠️ 端口 27891 已被占用")
    );
    assert!(blocked.quick.copy_port.is_none());
    app.update_restore = UpdateRestore::Idle;
    app.apply_event(BackendEvent::CoreStatus(CoreStatus::Stopped));
    assert!(quick(&app).copy_port.is_none());
    app = running();
    app.active_port = None;
    let waiting = TrayMenuSnapshot::from_app(&app);
    assert!(waiting.quick.copy_port.is_none());
    assert!(waiting.status_line.title.contains("端口待确认"));
    assert!(!waiting.status_line.title.contains("7890"));
}

#[test]
fn exit_check_never_presents_a_previous_result_as_pending_or_failed() {
    let mut app = running();
    assert!(quick(&app).check_title.contains("上次 203.0.113.24"));
    app.exit_pending = true;
    let pending = TrayQuickActions::from_app(&app);
    assert_eq!(pending.check_title, "正在检测出口…");
    assert!(!pending.check_enabled);
    app.exit_pending = false;
    app.exit_failed = true;
    let failed = TrayQuickActions::from_app(&app);
    assert_eq!(failed.check_title, "出口检测失败 · 重新检测");
    assert!(failed.check_enabled);
    app.exit_failed = false;
    app.exit_ip = None;
    assert!(quick(&app).check_title.contains("尚未检测"));
    app.core_status = CoreStatus::Stopped;
    assert!(!quick(&app).check_enabled);
}

#[test]
fn long_and_sensitive_names_are_bounded_without_altering_selection_keys() {
    let mut app = running();
    let sub = &mut app.settings.subscriptions[0];
    sub.name = format!("A&B\n{}-测试-终点", "长名称".repeat(25));
    app.settings.subscriptions[1].name = "https://example.invalid/sub?secret=key".into();
    let choices = quick(&app).subscriptions.choices;
    assert!(choices[0].label.starts_with("A&&B"));
    assert!(choices[0].label.ends_with("-测试-终点"));
    assert!(!choices[0].label.contains('\n'));
    assert!(choices[0].label.chars().count() <= 31);
    assert_eq!(
        choices[0].target,
        TraySelection::SwitchSubscription("nebula".into())
    );
    assert_eq!(choices[1].label, "https://example.invalid");
}

#[test]
fn menu_latency_preserves_redaction_escaping_and_character_limits() {
    for (raw, expected) in [
        ("  节点甲 ", "节点甲"),
        (
            "🇸🇬 Singapore | 低延迟专线-0001",
            "🇸🇬 Singapore | 低延迟专线-0001",
        ),
        ("a&b\u{0085}c", "a&&bc"),
        (
            "https://name:pass@example.invalid/path",
            "https://example.invalid",
        ),
        (
            "0123456789012345678901234567890",
            "0123456789012345678901…4567890",
        ),
    ] {
        assert_eq!(menu_label(raw, None), expected);
        assert_eq!(
            menu_label(raw, Some(u16::MAX)),
            format!("{expected}  (65535 ms)")
        );
    }
}

#[test]
fn menu_names_truncate_visible_characters_before_escaping_mnemonics() {
    let prefix = "节".repeat(21);
    let tail = "de&f🍀gh";
    assert_eq!(
        menu_name(&format!(" {prefix}&z{tail} ")),
        format!("{prefix}&&zde&&f🍀gh")
    );
    assert_eq!(
        menu_name(&format!(" {prefix}&zzde&f\n🍀gh ")),
        format!("{prefix}&&…de&&f🍀gh")
    );
    assert_eq!(menu_name("a&&b\n c"), "a&&&&b c");
    assert_eq!(
        menu_name("https://u:p@example.invalid/private/token"),
        "https://example.invalid"
    );
}

#[test]
fn fast_labels_cover_control_ranges_unicode_boundaries_and_digit_widths() {
    for c in ('\0'..='\u{1f}').chain('\u{7f}'..='\u{9f}') {
        assert_eq!(menu_label(&format!("港{c}A"), Some(7)), "港A  (7 ms)");
    }
    for name in [
        "港 A",
        "東京 · A",
        "☁️",
        "A\u{a0}B",
        "012345678901234567890123456789",
    ] {
        for ms in [0, 9, 10, 99, 100, 999, 1000, 9999, 10000, u16::MAX] {
            assert_eq!(menu_label(name, Some(ms)), format!("{name}  ({ms} ms)"));
        }
    }
    let limit = "🦀".repeat(30);
    assert_eq!(menu_name(&limit), limit);
    assert_eq!(
        menu_name(&format!("{limit}z")),
        format!("{}…{}z", "🦀".repeat(22), "🦀".repeat(6))
    );
}

#[test]
fn invalid_exit_and_stale_results_remain_hidden_in_private_mode() {
    let mut app = running();
    app.settings.privacy_mode = true;
    for (ip, expected) in [
        ("not-an-address", "检测当前出口 · 尚未检测"),
        (" 2001:db8::5 ", "检测当前出口 · 上次结果已隐藏"),
    ] {
        app.exit_ip = Some(ip.into());
        assert_eq!(quick(&app).check_title, expected);
    }
    app.exit_failed = true;
    app.exit_pending = true;
    assert_eq!(quick(&app).check_title, "正在检测出口…");
    app.active_port = None;
    assert_eq!(quick(&app).check_title, "检测当前出口（端口待确认）");
}

#[test]
fn quick_diff_cannot_reuse_a_menu_after_an_edit_followed_by_a_reordered_target() {
    use crate::ProxyMenuSyncAction::{self, Noop, Rebuild, UpdateInPlace};

    let mut app = running();
    app.settings.privacy_mode = true;
    let names = ["香港 01", "东京 01", "东京 03"].map(String::from);
    set_shortcuts(&mut app, &names, &names);
    let old = quick(&app).favorites.choices;
    let mut next = quick(&app).favorites.choices;
    assert_eq!(old.len(), 3);
    let diff =
        |rows: &[TrayChoice], force| ProxyMenuSyncAction::rows(&old, rows, force, |c| &c.target);
    assert_eq!(diff(&next, false), Noop);
    assert_eq!(diff(&next, true), UpdateInPlace);
    next[0].label = "测速中…".into();
    assert_eq!(diff(&next, false), UpdateInPlace);
    next.swap(1, 2);
    for force in [false, true] {
        assert_eq!(diff(&next, force), Rebuild);
        assert_eq!(diff(&next[..2], force), Rebuild);
    }
    next.swap(1, 2);
    next[0].target = TraySelection::SwitchSubscription("other".into());
    assert_eq!(diff(&next, false), Rebuild);
}

#[test]
fn menu_labels_filter_controls_escape_mnemonics_and_hide_urls_before_truncation() {
    for ch in char::MIN..='ÿ' {
        let inside = match ch {
            '&' => "&&".into(),
            c if c.is_control() => String::new(),
            c => c.to_string(),
        };
        let label = format!("  A{ch}B  ");
        assert_eq!(menu_name(&label), format!("A{inside}B"));
        assert_eq!(
            menu_label(&label, Some(65535)),
            format!("A{inside}B  (65535 ms)")
        );
    }
    assert_eq!(
        menu_name("📡 https://sub.example/test?k=private"),
        "📡 https://sub.example"
    );
    assert_eq!(menu_name("VLESS://private"), "vless://…");
    let prefix = "港".repeat(22);
    let suffix = "后".repeat(7);
    assert_eq!(
        menu_name(&format!("{prefix}中间{suffix}")),
        format!("{prefix}…{suffix}")
    );
}

#[test]
fn long_summary_preserves_identifying_suffix_and_full_submenu_label() {
    let mut app = running();
    let name = "🇯🇵 东京专线 · 日本东部高速网络 · 线路 007";
    app.settings.subscriptions[0].name = name.into();
    let menu = quick(&app);
    assert_eq!(menu.subscriptions.choices[0].label, name);
    let short = menu.subscriptions.title.strip_prefix("订阅　").unwrap();
    assert_eq!(short.graphemes(true).count(), 18);
    assert!(short.starts_with("🇯🇵 东京") && short.ends_with("线路 007") && short.contains('…'));
    assert_eq!(summary_name("a&b"), "a&&b");
    assert_eq!(summary_name("A\u{0d4e}&B"), "A\u{0d4e}&&B");
}

#[test]
fn summaries_keep_whole_flags_and_joined_emoji_at_both_ends() {
    for emoji in ["🇯🇵", "👩🏽‍💻", "e\u{301}"] {
        let name = format!("Premium ·{emoji} 东京专线高速网络 {emoji}线路 007");
        assert_eq!(
            summary_name(&name),
            format!("Premium ·{emoji}…{emoji}线路 007")
        );
    }
}
