//! Behavior-level Rune headless regression tests covering every page and menubar surface
//! (Connections + drawer, Rules, DNS, Logs, Settings, and Menubar flyout) so future PRs
//! cannot silently break existing user flows.

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod subscription_import;

use std::path::{Path, PathBuf};
use std::sync::mpsc;

use meowoo_model::{
    AppState, AppUpdateFailureStage, AppUpdateStatus, BackendEvent, ConnectionEntry,
    ConnectionFilter, ConnectionMetadata, ConnectionsSnapshot, CoreStatus, CoreUpdateInfo,
    DelayHistoryEntry, DnsMode, HelperServiceState, LogLevel, ManualUpdateReason, OutboundMode,
    PAC_AUTO_CONFIG_ENDPOINT, Page, Port, ProcessMemorySnapshot, ProxiesSnapshot, ProxyNode,
    StatsRange, StatsRankDimension, StatsTab, SubscriptionKind, SubscriptionMeta,
    SystemProxyConflictKind, SystemProxyState, SystemProxyTakeoverPrompt, ThemePreference,
    ToastLevel, ToastNotice, TunStatus, UiCommand, UpdateChannel, UpgradeStage, UsageAlertLevel,
    UsageSourceState,
};
use rune::{Color, Cx, El, Env, Key, KeyEvent, Mods, Runtime, motion_gate, text};

use crate::theme::{Palette, SIDEBAR_WIDTH, TOOLBAR_HEIGHT};
use crate::{UiBridge, UiState, on_key, shell};

fn make_runtime(page: Page) -> (Runtime<UiState>, mpsc::Receiver<UiCommand>) {
    let (rt, commands, _) = make_event_runtime(page);
    (rt, commands)
}

fn make_event_runtime(
    page: Page,
) -> (
    Runtime<UiState>,
    mpsc::Receiver<UiCommand>,
    mpsc::SyncSender<BackendEvent>,
) {
    make_sized_event_runtime(page, (1280.0, 820.0))
}

fn make_sized_event_runtime(
    page: Page,
    size: (f32, f32),
) -> (
    Runtime<UiState>,
    mpsc::Receiver<UiCommand>,
    mpsc::SyncSender<BackendEvent>,
) {
    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(32);
    let bridge = UiBridge {
        command_tx: cmd_tx,
        event_rx: ev_rx,
        on_waker_ready: None,
        on_ready: None,
        on_quit: None,
    };
    let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
    app.page = page;
    let mut rt = Runtime::new(
        UiState::new(app, Some(bridge)),
        shell::view,
        size,
        Env::new(true, 2.0),
    );
    rt.frame(0.0);
    (rt, cmd_rx, ev_tx)
}

fn click_key(rt: &mut Runtime<UiState>, key: &str, t: f64) {
    let (x, y) = rt
        .find(key)
        .unwrap_or_else(|| panic!("expected control key '{key}' to be rendered"));
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(t);
}

#[test]
fn connections_page_filters_opens_drawer_and_closes_all() {
    let (mut rt, cmd_rx) = make_runtime(Page::Connections);

    assert!(rt.find("page-Connections").is_some());
    assert!(rt.find("conn-drawer").is_none());

    click_key(&mut rt, "cx-proxy", 0.05);
    assert_eq!(rt.state.app.conn_filter, ConnectionFilter::Proxy);
    click_key(&mut rt, "cx-direct", 0.10);
    assert_eq!(rt.state.app.conn_filter, ConnectionFilter::Direct);
    click_key(&mut rt, "cx-all", 0.15);
    assert_eq!(rt.state.app.conn_filter, ConnectionFilter::All);

    click_key(&mut rt, "conn-c2", 0.20);
    assert_eq!(rt.state.app.selected_conn_id.as_deref(), Some("c2"));
    assert!(
        rt.find("conn-drawer").is_some(),
        "clicking conn-c2 should render conn-drawer"
    );

    rt.update(|s, _| {
        s.app.selected_conn_id = None;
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
            .confirm_connections
            .as_ref()
            .map(|(ids, hidden)| (ids.len(), *hidden)),
        Some((total, total - 1))
    );
    click_key(&mut rt, "cx-search-clear", 0.45);
    assert!(rt.state.confirm_connections.is_none());
    assert!(rt.state.app.conn_search.is_empty());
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
        assert_eq!(rt.state.add_rule_edit.text, draft);
        click_key(&mut rt, close, 1.0);
        assert!(!rt.state.app.add_rule_open);
        click_key(&mut rt, "nav-Connections", 1.1);
        rt.frame(1.7);
        click_key(&mut rt, "conn-c2", 1.8);
        rt.frame(2.4);
        click_key(&mut rt, "drawer-add-rule", 2.5);
        assert_eq!(rt.state.app.page, Page::Rules);
        assert!(rt.state.app.add_rule_open);
        assert_eq!(rt.state.add_rule_edit.text, expected, "{close}");
    }
}

#[test]
fn rules_page_filters_adds_toggles_and_refreshes_providers() {
    let (mut rt, cmd_rx, tx) = make_event_runtime(Page::Rules);

    assert!(rt.find("page-Rules").is_some());
    assert!(rt.find("rule-add-form").is_none());

    click_key(&mut rt, "rule-chip-OpenAI", 0.05);
    assert_eq!(rt.state.app.rule_policy_filter.as_deref(), Some("OpenAI"));
    click_key(&mut rt, "rule-chip-all", 0.10);
    assert!(rt.state.app.rule_policy_filter.is_none());

    click_key(&mut rt, "rule-add-open", 0.15);
    assert!(rt.find("rule-add-form").is_some());
    rt.update(|s, _| {
        s.add_rule_edit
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
fn dns_page_queries_and_flushes_caches() {
    let (mut rt, cmd_rx) = make_runtime(Page::Dns);

    assert!(rt.find("page-Dns").is_some());
    rt.update(|s, _| {
        s.dns_query_edit.replace_text("example.com");
    });
    rt.frame(0.05);
    click_key(&mut rt, "dns-query-btn", 0.10);
    assert_eq!(
        cmd_rx.try_recv().expect("QueryDns dispatched"),
        UiCommand::QueryDns("example.com".into())
    );

    click_key(&mut rt, "dns-flush-cache", 0.15);
    assert_eq!(
        cmd_rx.try_recv().expect("FlushDnsCache dispatched"),
        UiCommand::FlushDnsCache
    );

    click_key(&mut rt, "dns-flush-fakeip", 0.20);
    assert_eq!(
        cmd_rx.try_recv().expect("FlushFakeIp dispatched"),
        UiCommand::FlushFakeIp
    );
}

#[test]
fn dns_record_search_distinguishes_no_matches_and_resets_without_losing_records() {
    let (mut rt, _rx) = make_runtime(Page::Dns);
    click_key(&mut rt, "dns-search", 0.05);
    replace_focused_input_via_keyboard(&mut rt, " 120.92.78.98 ", 0.1);
    let rows = texts_under_key(&rt, "dns-table-card");
    assert!(rows.iter().any(|t| t == "www.bilibili.com"), "{rows:?}");
    assert!(!rows.iter().any(|t| t == "github.com"));

    replace_focused_input_via_keyboard(&mut rt, "absent.test", 0.2);
    assert!(
        texts_under_key(&rt, "dns-empty-state")
            .join("")
            .contains("absent.test")
    );
    click_key(&mut rt, "dns-clear-filter", 0.3);
    assert!(rt.state.app.dns_search.is_empty() && rt.state.dns_search_edit.text.is_empty());
    assert!(
        texts_under_key(&rt, "dns-table-card")
            .iter()
            .any(|t| t == "github.com")
    );
    rt.update(|s, _| s.app.dns_results.clear());
    rt.frame(0.4);
    assert_eq!(
        texts_under_key(&rt, "dns-empty-state"),
        ["暂无 DNS 解析记录"]
    );
    assert!(rt.find("dns-clear-filter").is_none());
}

#[test]
fn dns_records_beyond_first_page_are_searchable_and_reachable() {
    let (mut rt, _rx) = make_runtime(Page::Dns);
    rt.update(|s, _| {
        s.app.dns_results = (0..121)
            .map(|i| meowoo_model::DnsResultEntry {
                name: format!("host{i}.test"),
                ..Default::default()
            })
            .collect();
    });
    rt.frame(0.05);
    assert!(rt.find("dns-load-more").is_some());
    click_key(&mut rt, "dns-search", 0.1);
    replace_focused_input_via_keyboard(&mut rt, "HOST120", 0.15);
    assert!(rt.find("dns-load-more").is_none());
    assert!(
        texts_under_key(&rt, "dns-table-card")
            .iter()
            .any(|t| t == "host120.test")
    );
    replace_focused_input_via_keyboard(&mut rt, " ", 0.2);
    rt.update(|_, tx| tx.scroll_center_in_instant("content-scroll", "dns-load-more"));
    rt.frame(0.3);
    click_key(&mut rt, "dns-load-more", 0.4);
    assert!(rt.find("dns-load-more").is_none());
    assert!(
        texts_under_key(&rt, "dns-table-card")
            .iter()
            .any(|t| t == "host120.test")
    );
}

#[test]
fn dns_lookup_explains_empty_or_offline_submissions() {
    let (mut rt, rx) = make_runtime(Page::Dns);
    click_key(&mut rt, "dns-query-input", 0.05);
    replace_focused_input_via_keyboard(&mut rt, "  ", 0.1);
    rt.key(KeyEvent {
        key: Key::Enter,
        mods: Mods::default(),
    });
    rt.frame(0.15);
    assert_eq!(
        rt.state.app.toast.as_ref().unwrap().title,
        "请输入要解析的域名"
    );
    rt.update(|s, _| {
        s.app.core_status = CoreStatus::Stopped;
        s.dns_query_edit.replace_text("localhost");
    });
    rt.frame(0.2);
    click_key(&mut rt, "dns-query-btn", 0.25);
    assert_eq!(rt.state.app.toast.as_ref().unwrap().title, "请先启动内核");
    assert!(rx.try_recv().is_err());
}

#[test]
fn dns_drawer_rejects_late_answers_when_the_command_queue_is_full() {
    let (mut rt, rx, events) = make_event_runtime(Page::Dns);
    let previous = rt.state.app.dns_answer.clone().unwrap();
    click_key(&mut rt, "dns-query-btn", 0.1);
    assert_eq!(
        rx.try_recv().unwrap(),
        UiCommand::QueryDns(previous.name.clone())
    );
    click_key(&mut rt, "nav-Connections", 0.3);
    click_key(&mut rt, "conn-c1", 0.8);
    rt.frame(1.4);
    let (full, _receiver) = mpsc::sync_channel(1);
    full.try_send(UiCommand::RefreshExit).unwrap();
    rt.update(|s, _| s.bridge.as_mut().unwrap().command_tx = full);
    click_key(&mut rt, "drawer-dns", 1.5);
    assert_ne!(rt.state.dns_query_edit.text, previous.name);
    assert_eq!(
        rt.state.app.toast.as_ref().unwrap().title,
        "未能提交 DNS 查询，请重试"
    );
    events.send(BackendEvent::DnsQueryAnswer(previous)).unwrap();
    rt.update(|s, _| {
        s.drain_backend_events();
    });
    assert!(rt.state.app.dns_answer.is_none());
    rt.frame(2.0);
    click_key(&mut rt, "dns-diagnose", 2.1);
    assert_eq!(
        rt.state.app.toast.as_ref().unwrap().title,
        "未能提交网站诊断，请重试"
    );
    assert!(rt.state.site_request.is_none());
}

#[test]
fn dns_lookup_does_not_relabel_a_pending_site_check_or_show_a_previous_answer() {
    let (mut rt, rx, tx) = make_event_runtime(Page::Dns);
    let previous = rt.state.app.dns_answer.clone().unwrap();
    click_key(&mut rt, "dns-diagnose", 0.05);
    assert!(matches!(rx.try_recv(), Ok(UiCommand::DiagnoseSite { .. })));
    click_key(&mut rt, "dns-query-input", 0.1);
    replace_focused_input_via_keyboard(&mut rt, "Example.test.", 0.15);
    click_key(&mut rt, "dns-query-btn", 0.2);
    assert_eq!(
        rx.try_recv().unwrap(),
        UiCommand::QueryDns("Example.test.".into())
    );
    let site = texts_under_key(&rt, "dns-site-card").join("");
    assert!(site.contains("正在检测 chatgpt.com"), "{site}");
    assert!(rt.state.app.dns_answer.is_none());
    tx.send(BackendEvent::DnsQueryAnswer(previous.clone()))
        .unwrap();
    rt.update(|s, _| {
        s.drain_backend_events();
    });
    assert!(rt.state.app.dns_answer.is_none());
    tx.send(BackendEvent::DnsQueryAnswer(meowoo_model::DnsQueryAnswer {
        name: "example.test".into(),
        ..previous
    }))
    .unwrap();
    rt.update(|s, _| {
        s.drain_backend_events();
    });
    assert_eq!(
        rt.state.app.dns_answer.as_ref().unwrap().name,
        "example.test"
    );
}

#[test]
fn search_clear_preserves_other_filters_and_returns_focus_for_typing() {
    let (mut rt, _rx) = make_runtime(Page::Logs);
    click_key(&mut rt, "lv-wrn", 0.05);
    click_key(&mut rt, "log-pause", 0.1);
    assert!(rt.find("log-search-clear").is_none());
    click_key(&mut rt, "log-search", 0.2);
    replace_focused_input_via_keyboard(&mut rt, "12:27:47", 0.3);
    assert!(rt.find("log-7").is_some());
    click_key(&mut rt, "log-search-clear", 0.5);
    assert!(rt.find("log-search-clear").is_none());
    assert!(rt.state.log_search_edit.text.is_empty() && rt.state.app.log_search.is_empty());
    assert_eq!(rt.state.app.log_level_filter, Some(LogLevel::Warning));
    assert!(rt.state.app.log_paused && rt.find("log-6").is_none());
    replace_focused_input_via_keyboard(&mut rt, "测试", 0.7);
    assert_eq!(rt.state.app.log_search, "测试");
    assert!(rt.find("log-empty-state").is_some());
}

#[test]
fn log_copy_omits_inline_credentials_and_matches_the_preview() {
    let (mut rt, _rx) = make_runtime(Page::Logs);
    let clip = rune::clipboard::memory();
    rt.use_clipboard(&clip);
    for (i, message) in [
        "连接失败 user:demo-value@node.test",
        "连接失败 ops@example.test:demo-value@node.test",
        "连接失败 user:demo value@node.test",
        "连接失败 `uuid` = demo-value",
        "连接失败 UUID = demo-value",
        r#"连接失败 {"private_key":"demo-value"}"#,
        "连接失败 auth-str: demo-value /config",
        "连接失败 12:27:47 host:443",
        "连接失败 12:27:47 host:443 联系人 ops@example.test",
        "连接失败 12:27:47 host:443 联系人: ops@example.test",
        "连接失败 host:443 via @backup",
        "连接失败 gateway:443 via @backup",
        "连接失败 12:27:47 host:443 @ Tokyo",
        "连接失败 [::1]:443 via @backup",
        "12:27:47 host:443 连接失败 user:demo value@node.test",
        "12:27:47 host:443 连接失败 user:123 value@node.test",
        "12:27:47 host:443 连接失败 user:123 value:2@node.test",
        "12:27:47 host:443 连接失败 user:123 email test@node.test",
        "12:27:47 host:443 连接失败 alice.smith:1234 demo@node.test",
        "12:27:47 host:443 连接失败 proxy.example:443 demo@node.test",
        "12:27:47 host:443 连接失败 user:123\tvalue 2@node.test",
        "12:27:47 host:443 连接失败 ops@example.test:123 value@node.test",
        "12:27:47 host:443 连接失败 user:demo-value@node.test via @backup",
    ]
    .into_iter()
    .enumerate()
    {
        let t = i as f64 * 2.0;
        rt.update(|s, _| {
            s.app.logs.clear();
            s.app.logs.push_back(meowoo_model::LogEntry {
                id: i as u64,
                message: message.into(),
                ..Default::default()
            });
        });
        rt.frame(t + 0.1);
        click_key(&mut rt, &format!("log-{i}"), t + 0.5);
        rt.frame(t + 1.0);
        click_key(&mut rt, "log-copy", t + 1.1);
        let copied = clip.text().unwrap();
        let expected = if message.starts_with("12:27:47") {
            "12:27:47 host:443 连接失败 [已隐藏后续敏感内容]"
        } else if message.contains("demo") {
            "连接失败 [已隐藏后续敏感内容]"
        } else {
            message
        };
        assert_eq!(copied.as_str(), expected, "{message}");
        assert_eq!(
            texts_under_key(&rt, "log-preview"),
            [format!("复制预览 · {expected}")]
        );
    }
}

#[test]
fn logs_search_matches_timestamp_and_respects_severity() {
    let (mut rt, _rx) = make_runtime(Page::Logs);
    click_key(&mut rt, "log-search", 0.05);
    replace_focused_input_via_keyboard(&mut rt, "12:27:47", 0.1);
    assert!(rt.find("log-6").is_some());
    assert!(rt.find("log-7").is_some());
    assert!(rt.find("log-5").is_none());
    click_key(&mut rt, "lv-err", 0.15);
    assert!(rt.find("log-6").is_none());
    assert!(rt.find("log-7").is_some());
}

#[test]
fn logs_page_filters_by_level_and_pauses_stream() {
    let (mut rt, _cmd_rx) = make_runtime(Page::Logs);

    assert!(rt.find("page-Logs").is_some());
    assert!(rt.find("log-1").is_some());
    assert!(!rt.state.app.log_paused);

    click_key(&mut rt, "lv-err", 0.05);
    assert_eq!(rt.state.app.log_level_filter, Some(LogLevel::Error));

    click_key(&mut rt, "lv-all", 0.10);
    assert_eq!(rt.state.app.log_level_filter, None);

    click_key(&mut rt, "log-pause", 0.15);
    assert!(rt.state.app.log_paused);
}

#[test]
fn settings_page_switches_theme_dns_mode_channel_and_log_level() {
    let (mut rt, cmd_rx) = make_runtime(Page::Settings);

    assert!(rt.find("page-Settings").is_some());

    click_key(&mut rt, "theme-浅色", 0.05);
    assert_eq!(rt.state.app.settings.theme, ThemePreference::Light);
    assert!(matches!(
        cmd_rx.try_recv().expect("SaveSettings dispatched"),
        UiCommand::SetTheme(ThemePreference::Light)
    ));

    rt.wheel(640.0, 400.0, -500.0);
    rt.frame(0.08);

    assert!(rt.find("dns-mode-redir").is_none());
    click_key(&mut rt, "set-dns-override", 0.09);
    assert_eq!(
        cmd_rx.try_recv().expect("SetDnsStrategy dispatched"),
        UiCommand::SetDnsStrategy(meowoo_model::DnsConfigStrategy::Override)
    );

    rt.wheel(640.0, 400.0, -160.0);
    rt.frame(0.095);

    click_key(&mut rt, "dns-mode-redir", 0.10);
    assert_eq!(
        cmd_rx.try_recv().expect("SetDnsMode dispatched"),
        UiCommand::SetDnsMode(DnsMode::RedirHost)
    );

    rt.wheel(640.0, 400.0, -560.0);
    rt.frame(0.15);

    click_key(&mut rt, "ch-alpha", 0.20);
    assert_eq!(
        cmd_rx.try_recv().expect("SetUpdateChannel dispatched"),
        UiCommand::SetUpdateChannel(UpdateChannel::Alpha)
    );

    click_key(&mut rt, "set-lv-err", 0.25);
    assert_eq!(
        cmd_rx.try_recv().expect("SetLogLevel dispatched"),
        UiCommand::SetLogLevel(LogLevel::Error)
    );
}

#[test]
fn main_toolbar_omits_in_window_menubar_preview_toggle() {
    let (rt, _cmd_rx) = make_runtime(Page::Overview);

    assert!(rt.find("page-Overview").is_some());
    assert!(
        rt.find("tb-menubar-toggle").is_none(),
        "toolbar must not render legacy tb-menubar-toggle"
    );
    assert!(
        rt.find("menubar-flyout").is_none(),
        "main window must not render an in-window menubar flyout"
    );
}

fn make_menubar_preview_runtime(
    app: AppState,
    size: (f32, f32),
    dark: bool,
) -> (Runtime<UiState>, mpsc::Receiver<UiCommand>) {
    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
    let (_ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(32);
    let bridge = UiBridge {
        command_tx: cmd_tx,
        event_rx: ev_rx,
        on_waker_ready: None,
        on_ready: None,
        on_quit: None,
    };
    let mut state = UiState::new(app, Some(bridge));
    state.menubar_only = true;
    let mut rt = Runtime::new(state, shell::view, size, Env::new(dark, 2.0));
    rt.frame(0.0);
    (rt, cmd_rx)
}

#[test]
fn menubar_preview_dispatches_toggles_mode_node_navigation_and_quit() {
    let app = AppState::demo_fixture(ThemePreference::Dark, false);
    let (mut rt, cmd_rx) = make_menubar_preview_runtime(app, (340.0, 800.0), true);
    let (_, active_quit_y) = rt
        .find("mb-quit")
        .expect("mb-quit present in active menubar preview");

    assert!(rt.find("menubar-flyout").is_some());
    assert!(rt.find("mb-sysproxy-sw").is_some());
    assert!(rt.find("mb-tun-sw").is_some());

    click_key(&mut rt, "mb-sysproxy", 0.05);
    click_key(&mut rt, "mb-tun", 0.10);
    click_key(&mut rt, "mb-mode-global", 0.15);
    assert_eq!(rt.state.app.mode, OutboundMode::Global);

    click_key(&mut rt, "mb-node-东京 02", 0.20);
    click_key(&mut rt, "mb-all-nodes", 0.25);
    assert_eq!(rt.state.app.page, Page::Proxies);
    click_key(&mut rt, "mb-open-settings", 0.30);
    assert_eq!(rt.state.app.page, Page::Settings);
    click_key(&mut rt, "mb-sub-item", 0.35);
    assert_eq!(rt.state.app.page, Page::Settings);
    click_key(&mut rt, "mb-open-win", 0.40);
    assert_eq!(rt.state.app.page, Page::Overview);
    click_key(&mut rt, "mb-open-main", 0.45);
    assert_eq!(rt.state.app.page, Page::Overview);
    click_key(&mut rt, "mb-quit", 0.50);

    let recorded: Vec<UiCommand> = std::iter::from_fn(|| cmd_rx.try_recv().ok()).collect();
    assert_eq!(
        recorded,
        vec![
            UiCommand::ToggleSystemProxy,
            UiCommand::ToggleTun,
            UiCommand::SetMode(OutboundMode::Global),
            UiCommand::SelectProxy {
                subscription_id: Some("nebula".into()),
                group: "节点选择".into(),
                node: "东京 02".into(),
            },
            UiCommand::Quit,
        ]
    );

    rt.update(|s, _| {
        s.app.set_proxy_mode(OutboundMode::Rule);
        s.app.system_proxy = SystemProxyState::Off;
    });
    rt.frame(0.75);
    let (_, off_quit_y) = rt
        .find("mb-quit")
        .expect("mb-quit present in off menubar preview");
    assert!(
        active_quit_y > off_quit_y,
        "active preview bottom ({active_quit_y}pt) should be lower than compact off preview ({off_quit_y}pt)"
    );
    assert!(rt.find("menubar-flyout").is_some());
    assert!(rt.find("mb-sysproxy").is_some());
    assert!(rt.find("mb-tun").is_some());
}

#[test]
fn menubar_preview_long_primary_group_keeps_all_nodes_inside_340pt_card() {
    const LONG_GROUP: &str = "🚀 全球高速低延迟专线节点自动负载均衡选择组";

    let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
    let mut primary = app
        .proxies
        .proxies
        .remove("节点选择")
        .expect("demo fixture contains 节点选择");
    primary.name = LONG_GROUP.into();
    app.proxies
        .proxies
        .retain(|k, p| k == "GLOBAL" || !p.is_group());
    app.proxies.proxies.insert(LONG_GROUP.into(), primary);
    app.rules.rules.last_mut().unwrap().proxy = LONG_GROUP.into();
    assert_eq!(app.primary_group_name().as_deref(), Some(LONG_GROUP));

    let (mut rt, _cmd_rx) = make_menubar_preview_runtime(app, (340.0, 720.0), true);

    let ([x, _y, w, _h], _opacity) = rt.presented("mb-all-nodes").expect("mb-all-nodes rendered");
    let right_edge = x + w;
    assert!(
        right_edge <= 326.5,
        "mb-all-nodes overflows 340pt menubar inner margin: x={x}, w={w}, right_edge={right_edge}"
    );

    click_key(&mut rt, "mb-all-nodes", 0.05);
    assert_eq!(rt.state.app.page, Page::Proxies);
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

fn texts_under_key(rt: &Runtime<UiState>, key: &str) -> Vec<String> {
    let exact_suffix = format!("/{key}");
    let nested_segment = format!("/{key}/");
    rt.elements()
        .into_iter()
        .filter(|el| !el.exiting)
        .filter(|el| el.path.ends_with(&exact_suffix) || el.path.contains(&nested_segment))
        .filter_map(|el| el.text)
        .collect()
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
    assert!(rt.find("ov-welcome").is_some());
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
    assert!(rt.find("ov-welcome").is_some());
    assert!(rt.find("ov-traffic-chart").is_none());
    ev_tx
        .send(BackendEvent::Proxies(snap.clone()))
        .expect("send untested proxies");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
        assert!(s.should_animate_traffic_wave());
    });
    rt.frame(0.05);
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
    let mut app = AppState::demo_fixture(ThemePreference::Light, false);
    app.log_paused = true;
    let mut proxies = app.proxies.clone();
    let mut rt = Runtime::new(
        UiState::new(app, Some(bridge)),
        shell::view,
        (960.0, 640.0),
        Env::new(false, 2.0),
    );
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
fn settings_page_displays_other_app_conflict_and_drives_takeover_confirmation() {
    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(32);
    let bridge = UiBridge {
        command_tx: cmd_tx,
        event_rx: ev_rx,
        on_waker_ready: None,
        on_ready: None,
        on_quit: None,
    };

    let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
    app.page = Page::Settings;
    app.active_port = Some(Port::try_new(17890).expect("valid port"));
    app.port_draft = "17890".into();
    app.system_proxy = SystemProxyState::OtherApp {
        endpoint: "127.0.0.1:7890".into(),
    };

    let mut rt = Runtime::new(
        UiState::new(app, Some(bridge)),
        shell::view,
        (1280.0, 820.0),
        Env::new(true, 2.0),
    );
    rt.on_key = Some(on_key);
    rt.frame(0.0);

    rt.wheel(640.0, 400.0, -240.0);
    rt.frame(0.005);

    // Invalid port input under a fallback active_port (17890 != saved 7890) must revert to 17890.
    click_key(&mut rt, "set-port-in", 0.01);
    rt.update(|s, _| {
        s.port_edit.replace_text("80");
    });
    rt.frame(0.02);
    rt.key(KeyEvent {
        key: Key::Enter,
        mods: Mods::default(),
    });
    rt.frame(0.03);
    assert_eq!(rt.state.port_edit.text, "17890");
    assert_eq!(
        rt.state.app.settings.mixed_port,
        Port::DEFAULT_MIXED,
        "invalid port submission must not mutate saved settings.mixed_port"
    );
    assert!(cmd_rx.try_recv().is_err());
    assert!(
        rt.state.app.toast.is_none(),
        "port validation must use inline error instead of a blocking Error toast"
    );
    assert!(
        rt.find("set-port-error").is_some(),
        "inline port validation error should render beside set-port-in"
    );

    assert!(rt.find("set-sysproxy-other-badge").is_some());
    assert!(rt.find("set-sysproxy-other-status").is_some());
    assert!(rt.find("tb-sysproxy-conflict-dot").is_some());
    assert!(rt.find("sysproxy-takeover-card").is_none());

    click_key(&mut rt, "set-sysproxy", 0.05);
    assert_eq!(
        cmd_rx.try_recv().expect("ToggleSystemProxy dispatched"),
        UiCommand::ToggleSystemProxy
    );

    ev_tx
        .send(BackendEvent::SystemProxyTakeoverRequired(
            SystemProxyTakeoverPrompt {
                endpoint: "127.0.0.1:7890".into(),
                our_port: 17890,
                kind: SystemProxyConflictKind::ActiveLocalProxy,
            },
        ))
        .expect("send takeover required");
    rt.update(|s, _| {
        s.drain_backend_events();
    });
    rt.frame(0.10);

    assert!(rt.find("sysproxy-takeover-card").is_some());
    assert!(rt.find("sysproxy-takeover-confirm").is_some());
    assert!(rt.find("sysproxy-takeover-cancel").is_some());

    click_key(&mut rt, "sysproxy-takeover-cancel", 0.15);
    assert!(rt.find("sysproxy-takeover-card").is_none());
    assert!(cmd_rx.try_recv().is_err());

    ev_tx
        .send(BackendEvent::SystemProxyTakeoverRequired(
            SystemProxyTakeoverPrompt {
                endpoint: PAC_AUTO_CONFIG_ENDPOINT.into(),
                our_port: 17890,
                kind: SystemProxyConflictKind::PacAutoConfig,
            },
        ))
        .expect("send pac takeover");
    rt.update(|s, _| {
        s.drain_backend_events();
    });
    rt.frame(0.20);
    assert!(rt.find("sysproxy-takeover-card").is_some());
    rt.key(KeyEvent {
        key: Key::Escape,
        mods: Mods::default(),
    });
    rt.frame(0.25);
    assert!(rt.find("sysproxy-takeover-card").is_none());

    ev_tx
        .send(BackendEvent::SystemProxyTakeoverRequired(
            SystemProxyTakeoverPrompt {
                endpoint: PAC_AUTO_CONFIG_ENDPOINT.into(),
                our_port: 17890,
                kind: SystemProxyConflictKind::PacAutoConfig,
            },
        ))
        .expect("send pac takeover again");
    rt.update(|s, _| {
        s.drain_backend_events();
    });
    rt.frame(0.30);
    click_key(&mut rt, "sysproxy-takeover-confirm", 0.35);
    assert_eq!(
        cmd_rx
            .try_recv()
            .expect("ForceTakeoverSystemProxy dispatched"),
        UiCommand::ForceTakeoverSystemProxy
    );
    assert!(rt.find("sysproxy-takeover-card").is_none());

    ev_tx
        .send(BackendEvent::SystemProxy(SystemProxyState::Ours {
            port: 17890,
        }))
        .expect("send ours");
    rt.update(|s, _| {
        s.drain_backend_events();
    });
    rt.frame(0.40);
    assert!(rt.find("set-sysproxy-other-badge").is_none());
    assert!(rt.find("set-sysproxy-other-status").is_none());
    assert!(rt.find("tb-sysproxy-conflict-dot").is_none());
}

#[test]
fn menubar_preview_displays_other_app_conflict_and_handles_takeover_confirm_and_cancel() {
    let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
    app.active_port = Some(Port::try_new(17890).expect("valid port"));
    app.system_proxy = SystemProxyState::OtherApp {
        endpoint: "127.0.0.1:7890".into(),
    };
    app.sysproxy_takeover = Some(SystemProxyTakeoverPrompt {
        endpoint: "127.0.0.1:7890".into(),
        our_port: 17890,
        kind: SystemProxyConflictKind::ActiveLocalProxy,
    });

    let (mut rt, cmd_rx) = make_menubar_preview_runtime(app, (340.0, 900.0), true);

    assert!(rt.find("mb-sysproxy-other-notice").is_some());
    assert!(rt.find("mb-sysproxy-takeover").is_some());
    let ([cx, _cy, cw, _ch], _) = rt
        .presented("mb-sysproxy-takeover-confirm")
        .expect("confirm button rendered");
    assert!(
        cx + cw <= 326.5,
        "mb-sysproxy-takeover-confirm overflows 340pt menubar preview: x={cx}, w={cw}"
    );

    click_key(&mut rt, "mb-sysproxy-takeover-cancel", 0.05);
    assert!(rt.find("mb-sysproxy-takeover").is_none());
    assert!(rt.state.app.sysproxy_takeover.is_none());
    assert!(cmd_rx.try_recv().is_err());

    rt.update(|s, _| {
        s.app.sysproxy_takeover = Some(SystemProxyTakeoverPrompt {
            endpoint: "127.0.0.1:7890".into(),
            our_port: 17890,
            kind: SystemProxyConflictKind::ActiveLocalProxy,
        });
    });
    rt.frame(0.10);
    click_key(&mut rt, "mb-sysproxy-takeover-confirm", 0.15);
    assert!(rt.find("mb-sysproxy-takeover").is_none());
    assert_eq!(
        cmd_rx.try_recv().ok(),
        Some(UiCommand::ForceTakeoverSystemProxy)
    );
}

#[test]
fn settings_app_update_renders_all_states_dispatches_commands_and_fits_dark_light_sizes() {
    let release_url = "https://github.com/xxxxzb/meowoo/releases/tag/v0.3.0";

    for (theme, size, label) in [
        (ThemePreference::Dark, (1280.0, 820.0), "dark-1280x820"),
        (ThemePreference::Light, (960.0, 640.0), "light-960x640"),
    ] {
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
        let (_ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(32);
        let bridge = UiBridge {
            command_tx: cmd_tx,
            event_rx: ev_rx,
            on_waker_ready: None,
            on_ready: None,
            on_quit: None,
        };
        let mut app = AppState::demo_fixture(theme, false);
        app.page = Page::Settings;
        let mut rt = Runtime::new(
            UiState::new(app, Some(bridge)),
            shell::view,
            size,
            Env::new(true, 2.0),
        );
        rt.frame(0.0);

        rt.wheel(size.0 * 0.6, size.1 * 0.5, -720.0);
        rt.frame(0.05);

        assert!(
            rt.find("app-update-row").is_some(),
            "{label}: app-update-row missing"
        );
        assert!(
            rt.find("sb-app-update-pill").is_none(),
            "{label}: sidebar pill must stay hidden when Idle"
        );
        let ([rx, _ry, rw, _rh], _) = rt
            .presented("app-update-row")
            .expect("app-update-row presented");
        let ([bx, _by, bw, _bh], _) = rt
            .presented("app-check-update")
            .expect("app-check-update presented");
        assert!(
            bx + bw <= rx + rw + 0.5,
            "{label}: app-check-update overflows app-update-row"
        );

        click_key(&mut rt, "app-check-update", 0.10);
        assert_eq!(
            cmd_rx.try_recv().expect("CheckAppUpdate dispatched"),
            UiCommand::CheckAppUpdate
        );

        click_key(&mut rt, "set-auto-app-update", 0.15);
        assert_eq!(
            cmd_rx.try_recv().expect("SetAutoCheckAppUpdate dispatched"),
            UiCommand::SetAutoCheckAppUpdate(false)
        );
        assert!(!rt.state.app.settings.auto_check_app_update);

        rt.update(|s, _| s.app.app_update = AppUpdateStatus::Checking { manual: true });
        rt.frame(0.20);
        assert!(rt.find("app-update-busy").is_some());
        assert!(rt.find("sb-app-update-pill").is_none());

        rt.update(|s, _| {
            s.app.app_update = AppUpdateStatus::Downloading {
                version: "0.3.0".into(),
                received_bytes: 8_000_000,
                total_bytes: 16_000_000,
            };
        });
        rt.frame(0.25);
        assert!(rt.find("app-update-busy").is_some());
        assert!(rt.find("app-update-progress").is_some());

        rt.update(|s, _| {
            s.app.app_update = AppUpdateStatus::Verifying {
                version: "0.3.0".into(),
            };
        });
        rt.frame(0.30);
        assert!(rt.find("app-update-busy").is_some());

        rt.update(|s, _| {
            s.app.app_update = AppUpdateStatus::ReadyToRestart {
                version: "0.3.0".into(),
                release_url: release_url.into(),
                notes: Some("改进稳定性".into()),
            };
        });
        rt.frame(0.35);
        let ([rx, _ry, rw, _rh], _) = rt
            .presented("app-update-row")
            .expect("app-update-row ready");
        let ([bx, _by, bw, _bh], _) = rt
            .presented("app-restart-update")
            .expect("app-restart-update presented");
        assert!(
            bx + bw <= rx + rw + 0.5,
            "{label}: app-restart-update overflows app-update-row"
        );
        assert!(rt.find("sb-app-update-pill").is_some());
        click_key(&mut rt, "app-restart-update", 0.40);
        assert_eq!(
            cmd_rx
                .try_recv()
                .expect("RestartToApplyAppUpdate dispatched"),
            UiCommand::RestartToApplyAppUpdate
        );

        assert!(cmd_rx.try_recv().is_err());
        let running = rt.state.app.core_status.clone();
        rt.update(|s, _| {
            s.app.core_status = CoreStatus::Upgrading {
                previous: meowoo_model::PreUpgradeCore::Alive(Default::default()),
                from_version: "0.30.0".into(),
                to_version: "0.31.0".into(),
                stage: UpgradeStage::Downloading,
            };
        });
        rt.frame(0.42);
        assert!(rt.find("app-restart-update").is_none());
        assert!(rt.find("app-update-busy").is_some());
        rt.update(|s, _| s.app.core_status = running);

        rt.update(|s, _| {
            s.app.app_update = AppUpdateStatus::ManualDownloadRequired {
                version: "0.3.0".into(),
                release_url: release_url.into(),
                reason: ManualUpdateReason::AppTranslocation,
                notes: None,
            };
        });
        rt.frame(0.45);
        assert!(rt.find("sb-app-update-pill").is_some());
        click_key(&mut rt, "app-manual-download", 0.50);
        assert_eq!(
            cmd_rx.try_recv().expect("OpenAppReleasePage dispatched"),
            UiCommand::OpenAppReleasePage(release_url.into())
        );

        rt.update(|s, _| {
            s.app.app_update = AppUpdateStatus::Failed {
                stage: AppUpdateFailureStage::Verify,
                reason: "签名校验失败".into(),
                retryable: true,
            };
        });
        rt.frame(0.55);
        assert!(rt.find("sb-app-update-pill").is_none());
        click_key(&mut rt, "app-retry-update", 0.60);
        assert_eq!(
            cmd_rx.try_recv().expect("CheckAppUpdate retry dispatched"),
            UiCommand::CheckAppUpdate
        );
    }
}

#[test]
fn changing_core_channel_hides_old_upgrade_and_ignores_late_results() {
    let (mut rt, commands) = make_runtime(Page::Settings);
    let stable = CoreUpdateInfo {
        latest_version: "0.31.0".into(),
        channel: UpdateChannel::Stable,
        compatibility: meowoo_model::CompatibilityStatus::Supported,
        is_newer: true,
    };
    rt.update(|state, _| {
        state
            .app
            .apply_event(BackendEvent::CoreUpdateChecked(stable.clone()))
    });
    rt.wheel(640.0, 400.0, -1000.0);
    rt.frame(0.1);
    rt.frame(1.2);
    assert!(rt.find("core-upgrade").is_some());
    click_key(&mut rt, "ch-alpha", 1.3);
    assert_eq!(
        commands.try_recv().unwrap(),
        UiCommand::SetUpdateChannel(UpdateChannel::Alpha)
    );
    assert!(rt.state.app.core_update.is_none());
    rt.update(|state, _| {
        state
            .app
            .apply_event(BackendEvent::CoreUpdateChecking(true));
        state
            .app
            .apply_event(BackendEvent::CoreUpdateChecked(stable.clone()));
    });
    rt.frame(1.5);
    assert!(rt.find("core-check-busy").is_some());
    assert!(rt.find("core-upgrade").is_none());
    rt.update(|state, _| {
        state
            .app
            .apply_event(BackendEvent::Settings(Box::default()))
    });
    rt.frame(1.7);
    assert!(rt.find("core-check-update").is_some());
    assert!(rt.find("core-upgrade").is_none());
}

#[test]
fn settings_core_upgrade_row_matches_app_update_layout_and_keeps_check_visible() {
    let newer = CoreUpdateInfo {
        latest_version: "0.31.0".into(),
        channel: UpdateChannel::Stable,
        compatibility: meowoo_model::CompatibilityStatus::Supported,
        is_newer: true,
    };

    // `full` runs the whole state matrix once (theme-independent stages) on the default size;
    // the second configuration only re-checks the layout-critical states at the minimum size so
    // this test does not add enough parallel render load to skew wall-clock timing assertions
    // in the rest of the suite.
    for (theme, size, label, full) in [
        (
            ThemePreference::Dark,
            (1280.0, 820.0),
            "dark-1280x820",
            true,
        ),
        (
            ThemePreference::Light,
            (960.0, 640.0),
            "light-960x640",
            false,
        ),
    ] {
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
        let (_ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(32);
        let bridge = UiBridge {
            command_tx: cmd_tx,
            event_rx: ev_rx,
            on_waker_ready: None,
            on_ready: None,
            on_quit: None,
        };
        let mut app = AppState::demo_fixture(theme, false);
        app.page = Page::Settings;
        let mut rt = Runtime::new(
            UiState::new(app, Some(bridge)),
            shell::view,
            size,
            Env::new(theme == ThemePreference::Dark, 2.0),
        );
        rt.frame(0.0);
        rt.wheel(size.0 * 0.6, size.1 * 0.5, -720.0);
        rt.frame(0.05);

        assert!(
            rt.find("set-core-card").is_none(),
            "{label}: separate set-core-card should be merged into set-app-update-card"
        );
        let ([cx, cy, cw, ch], _) = rt
            .presented("set-app-update-card")
            .expect("merged card presented");
        for row_key in ["app-update-row", "core-update-row"] {
            let ([rx, ry, rw, rh], _) = rt
                .presented(row_key)
                .unwrap_or_else(|| panic!("{label}: {row_key} presented"));
            assert!(
                cx - 0.5 <= rx && rx + rw <= cx + cw + 0.5,
                "{label}: {row_key} x-bounds outside merged card"
            );
            assert!(
                cy - 0.5 <= ry && ry + rh <= cy + ch + 0.5,
                "{label}: {row_key} y-bounds outside merged card"
            );
        }
        assert!(
            rt.find("core-check-update").is_some(),
            "{label}: check button"
        );
        assert!(rt.find("core-upgrade").is_none(), "{label}: no upgrade yet");
        assert!(rt.find("core-upgrade-progress").is_none());

        rt.update(|s, _| s.app.core_update_checking = true);
        rt.frame(0.08);
        assert!(
            rt.find("core-upgrade-progress").is_some(),
            "{label}: checking progress bar"
        );
        assert!(
            rt.find("core-upgrade-shimmer").is_some(),
            "{label}: checking shimmer"
        );
        assert!(
            rt.find("core-check-busy").is_some(),
            "{label}: checking busy tag"
        );
        assert!(
            rt.find("core-check-update").is_none(),
            "{label}: check button replaced while checking"
        );
        assert!(
            texts_under_key(&rt, "core-update-row")
                .iter()
                .any(|t| t.contains("正在检查 meow-rs 新版本")),
            "{label}: checking subtitle"
        );

        rt.update(|s, _| {
            s.app.core_update_checking = false;
            s.app.core_update = Some(CoreUpdateInfo {
                latest_version: "0.30.0".into(),
                channel: UpdateChannel::Stable,
                compatibility: meowoo_model::CompatibilityStatus::Supported,
                is_newer: false,
            });
        });
        rt.frame(0.09);
        assert!(
            rt.find("core-upgrade-progress").is_none(),
            "{label}: checking progress cleared"
        );
        assert!(
            texts_under_key(&rt, "core-update-row")
                .iter()
                .any(|t| t.contains("当前已是最新正式版")),
            "{label}: up-to-date subtitle"
        );

        rt.update(|s, _| s.app.core_update = Some(newer.clone()));
        // Settle the row's slide-in transition first, so the bounds below describe the resting
        // layout rather than an intermediate animation frame.
        rt.frame(0.10);
        rt.frame(1.20);
        for key in ["core-check-update", "core-upgrade"] {
            let ([bx, by, bw, bh], _) = rt
                .presented(key)
                .unwrap_or_else(|| panic!("{label}: {key} presented"));
            let ([rx, ry, rw, rh], _) = rt.presented("core-update-row").expect("row");
            // `presented` reports the row's content box; on a settled frame every control must
            // fit inside it, so a real horizontal overflow fails instead of hiding in a tolerance.
            assert!(
                bx + bw <= rx + rw + 0.5,
                "{label}: {key} overflows row: btn=({bx},{by},{bw},{bh}) row=({rx},{ry},{rw},{rh})"
            );
            assert!(
                ry <= by && by + bh <= ry + rh + 0.5,
                "{label}: {key} outside row"
            );
        }
        if full {
            click_key(&mut rt, "core-check-update", 0.10);
            assert_eq!(
                cmd_rx.try_recv().expect("CheckCoreUpdate dispatched"),
                UiCommand::CheckCoreUpdate
            );
            click_key(&mut rt, "core-upgrade", 0.10);
            assert_eq!(
                cmd_rx.try_recv().expect("StartCoreUpgrade dispatched"),
                UiCommand::StartCoreUpgrade {
                    version: "0.31.0".into(),
                    channel: UpdateChannel::Stable,
                }
            );
        }

        rt.update(|s, _| {
            s.app.core_status = CoreStatus::Upgrading {
                previous: meowoo_model::PreUpgradeCore::Alive(Default::default()),
                from_version: "0.30.0".into(),
                to_version: "0.31.0".into(),
                stage: UpgradeStage::Downloading,
            };
            s.app.core_upgrade_progress = Some((8_400_000, 24_500_000));
        });
        rt.frame(0.20);
        assert!(
            rt.find("core-upgrade-progress").is_some(),
            "{label}: progress"
        );
        assert!(
            rt.find("core-upgrade-shimmer").is_none(),
            "{label}: determinate"
        );
        assert!(rt.find("core-upgrade-busy").is_some(), "{label}: busy tag");
        assert!(
            rt.find("core-upgrade").is_none(),
            "{label}: no upgrade while busy"
        );

        rt.update(|s, _| s.app.core_upgrade_progress = Some((8_400_000, 0)));
        rt.frame(0.25);
        assert!(
            rt.find("core-upgrade-shimmer").is_some(),
            "{label}: shimmer"
        );

        if full {
            for stage in [
                UpgradeStage::Verifying,
                UpgradeStage::Extracting,
                UpgradeStage::Validating,
                UpgradeStage::Authorizing,
                UpgradeStage::Restarting,
                UpgradeStage::HealthChecking,
            ] {
                rt.update(|s, _| {
                    if let CoreStatus::Upgrading { stage: st, .. } = &mut s.app.core_status {
                        *st = stage;
                    }
                    s.app.core_upgrade_progress = None;
                });
                rt.frame(0.10);
                assert!(
                    rt.find("core-upgrade-progress").is_some(),
                    "{label}: progress in {stage:?}"
                );
            }
        }
        rt.update(|s, _| {
            s.app.core_status = CoreStatus::Running {
                version: "0.31.0".into(),
                pid: Some(7),
                started_at_unix: 1,
                under_helper: false,
            };
            s.app.core_update = None;
        });
        rt.frame(0.10);
        assert!(
            rt.find("core-upgrade-progress").is_none(),
            "{label}: settled"
        );
        assert!(
            rt.find("core-check-update").is_some(),
            "{label}: check back"
        );

        if full {
            rt.update(|s, _| {
                s.app.core_status = CoreStatus::RollingBack {
                    to_version: "0.30.0".into(),
                    reason: "timeout".into(),
                };
            });
            rt.frame(0.10);
            assert!(
                rt.find("core-upgrade-progress").is_some(),
                "{label}: rollback"
            );
        }
    }
}

#[test]
fn returning_to_settings_after_update_centers_once_without_stealing_later_scrolls() {
    let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
    app.page = Page::Settings;
    app.focus_app_update = true;
    app.app_update_confirmed = true;
    let mut rt = Runtime::new(
        UiState::new(app, None),
        shell::view,
        (960.0, 640.0),
        Env::new(true, 2.0),
    );
    rt.frame(0.0);
    rt.update(|s, tx| {
        crate::on_poll(s, 0.01, tx);
    });
    rt.frame(1.0 / 60.0);
    let ([_, y, _, h], _) = rt.presented("app-update-row").unwrap();
    assert!(y >= TOOLBAR_HEIGHT && y + h <= 640.0, "update row at y={y}");
    assert!(
        texts_under_key(&rt, "app-update-row")
            .iter()
            .any(|s| s == "应用已更新")
    );
    rt.update(|s, _| {
        s.app
            .apply_event(BackendEvent::AppUpdateStatus(AppUpdateStatus::Checking {
                manual: true,
            }))
    });
    rt.frame(1.01);
    assert!(!rt.state.app.app_update_confirmed);
    rt.wheel(640.0, 400.0, 1200.0);
    for i in 61..=120 {
        let t = f64::from(i) / 60.0;
        rt.update(|s, tx| {
            crate::on_poll(s, t, tx);
        });
        rt.frame(t);
    }
    let ([_, y, _, _], _) = rt.presented("app-update-row").unwrap();
    assert!(y > 640.0, "unexpected focus after scrolling away at y={y}");
}

#[test]
fn sidebar_app_update_pill_fits_960x640_and_navigates_to_settings() {
    let (cmd_tx, _cmd_rx) = mpsc::sync_channel::<UiCommand>(16);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(16);
    let bridge = UiBridge {
        command_tx: cmd_tx,
        event_rx: ev_rx,
        on_waker_ready: None,
        on_ready: None,
        on_quit: None,
    };
    let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
    app.page = Page::Overview;
    app.app_update = AppUpdateStatus::ReadyToRestart {
        version: "0.3.0".into(),
        release_url: "https://github.com/xxxxzb/meowoo/releases/tag/v0.3.0".into(),
        notes: None,
    };
    let mut rt = Runtime::new(
        UiState::new(app, Some(bridge)),
        shell::view,
        (960.0, 640.0),
        Env::new(true, 2.0),
    );
    rt.frame(0.0);

    let ([px, py, pw, ph], _) = rt
        .presented("sb-app-update-pill")
        .expect("sb-app-update-pill rendered");
    assert!(
        px >= 0.0 && px + pw <= 224.0 && py + ph <= 640.0,
        "sb-app-update-pill out of sidebar bounds at 960x640: [{px}, {py}, {pw}, {ph}]"
    );

    assert!(
        texts_under_key(&rt, "sidebar-panel")
            .iter()
            .all(|t| !t.contains("meow-rs")),
        "sidebar must not show the core version"
    );

    click_key(&mut rt, "sb-app-update-pill", 0.05);
    assert_eq!(rt.state.app.page, Page::Settings);
    for i in 1..=60 {
        rt.frame(0.05 + f64::from(i) / 60.0);
    }
    let ([_, ry, _, rh], _) = rt
        .presented("app-update-row")
        .expect("app-update-row presented");
    let viewport_center_y = (TOOLBAR_HEIGHT + 640.0) * 0.5;
    let row_center_y = ry + rh * 0.5;
    assert!(
        ry >= TOOLBAR_HEIGHT - 1.0 && ry + rh <= 641.0,
        "pill must scroll Settings to app-update-row, got y={ry} h={rh}"
    );
    assert!(
        (row_center_y - viewport_center_y).abs() <= 40.0,
        "pill must center app-update-row (center={row_center_y}) near viewport center ({viewport_center_y}), not row 3 of the merged card"
    );
    assert!(
        rt.presented("app-restart-update").is_some(),
        "app-restart-update action button must be visible after pill scroll"
    );

    ev_tx
        .send(BackendEvent::RequestAppQuitForUpdate)
        .expect("send quit for update");
    rt.state.drain_backend_events();
    assert!(rt.state.pending_quit_for_update);
}

#[test]
fn menubar_preview_app_update_row_fits_340pt_and_dispatches_ready_and_manual() {
    let release_url = "https://github.com/xxxxzb/meowoo/releases/tag/v0.3.0";

    let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
    app.app_update = AppUpdateStatus::Idle;
    let (mut rt, cmd_rx) = make_menubar_preview_runtime(app, (340.0, 820.0), true);
    assert!(
        rt.find("mb-app-update").is_none(),
        "mb-app-update must be hidden when Idle"
    );

    rt.update(|s, _| {
        s.app.app_update = AppUpdateStatus::ReadyToRestart {
            version: "0.3.0".into(),
            release_url: release_url.into(),
            notes: None,
        };
    });
    rt.frame(0.05);
    rt.frame(0.60);
    let ([x, _y, w, _h], _) = rt
        .presented("mb-app-update")
        .expect("mb-app-update presented in ready state");
    assert!(
        x + w <= 326.5,
        "mb-app-update overflows 340pt menubar preview inner margin: x={x}, w={w}"
    );
    click_key(&mut rt, "mb-app-update", 0.65);

    rt.update(|s, _| {
        s.app.app_update = AppUpdateStatus::ManualDownloadRequired {
            version: "0.3.0".into(),
            release_url: release_url.into(),
            reason: ManualUpdateReason::ReadOnlyDirectory,
            notes: None,
        };
    });
    rt.frame(0.70);
    rt.frame(1.25);
    let ([x, _y, w, _h], _) = rt
        .presented("mb-app-update")
        .expect("mb-app-update presented in manual state");
    assert!(
        x + w <= 326.5,
        "mb-app-update overflows 340pt menubar preview in manual state: x={x}, w={w}"
    );
    click_key(&mut rt, "mb-app-update", 1.30);

    let recorded: Vec<UiCommand> = std::iter::from_fn(|| cmd_rx.try_recv().ok()).collect();
    assert_eq!(
        recorded,
        vec![
            UiCommand::RestartToApplyAppUpdate,
            UiCommand::OpenAppReleasePage(release_url.into()),
        ]
    );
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
fn table_cards_separate_outer_shadow_and_1px_border_from_inner_clipped_content() {
    let sizes = [(960.0, 640.0), (1280.0, 820.0)];
    let themes = [ThemePreference::Light, ThemePreference::Dark];
    let pages: &[(Page, &str, &str)] = &[
        (Page::Connections, "conn-table-card", "conn-table-header"),
        (Page::Rules, "rule-table-card", "rule-table-header"),
        (Page::Dns, "dns-table-card", "dns-table-header"),
        (Page::Logs, "log-table-card", "log-list-scroll"),
    ];

    for theme in themes {
        for size in sizes {
            for &(page, card_key, first_child_key) in pages {
                let mut app = AppState::demo_fixture(theme, false);
                app.page = page;
                if page == Page::Connections {
                    // Also select the last connection row to verify selected fill stays inset.
                    app.selected_conn_id = app.connections.connections.last().map(|c| c.id.clone());
                }
                let mut rt = Runtime::new(
                    UiState::new(app, None),
                    shell::view,
                    size,
                    Env::new(theme == ThemePreference::Dark, 2.0),
                );
                rt.frame(0.0);

                let ([cx, cy, cw, ch], _) = rt
                    .presented(card_key)
                    .unwrap_or_else(|| panic!("{page:?} {theme:?} {size:?}: missing {card_key}"));
                let ([fx, fy, fw, _fh], _) = rt.presented(first_child_key).unwrap_or_else(|| {
                    panic!("{page:?} {theme:?} {size:?}: missing {first_child_key}")
                });

                // Outer card reserves 1px border on all sides via border_layout; inner content
                // starts strictly inside the 1px frame so filled headers/rows never overwrite it.
                assert!(
                    (fx - (cx + 1.0)).abs() <= 0.5,
                    "{page:?} {theme:?} {size:?}: {first_child_key} left ({fx}) must sit 1pt inside {card_key} ({cx})"
                );
                assert!(
                    (fy - (cy + 1.0)).abs() <= 0.5,
                    "{page:?} {theme:?} {size:?}: {first_child_key} top ({fy}) must sit 1pt inside {card_key} ({cy})"
                );
                assert!(
                    ((fx + fw) - (cx + cw - 1.0)).abs() <= 0.5,
                    "{page:?} {theme:?} {size:?}: {first_child_key} right ({}) must sit 1pt inside {card_key} ({})",
                    fx + fw,
                    cx + cw
                );

                // Verify the two-layer structure: card outer -> dedicated inner clip container -> header/scroll.
                let elements = rt.elements();
                let card_idx = elements
                    .iter()
                    .position(|e| e.key.as_deref() == Some(card_key))
                    .expect("card element present");
                let child_el = elements
                    .iter()
                    .find(|e| e.key.as_deref() == Some(first_child_key))
                    .expect("first child element present");
                let inner_idx = child_el.parent.expect("child has inner clip parent");
                assert_ne!(
                    inner_idx, card_idx,
                    "{page:?}: {first_child_key} must live inside inner clip container, not directly under outer {card_key}"
                );
                assert_eq!(
                    elements[inner_idx].parent,
                    Some(card_idx),
                    "{page:?}: inner clip container must be a direct child of outer {card_key}"
                );

                // In Latte light theme, the outer card shell must retain its unclipped outer drop shadow.
                let pose = rt
                    .presented_pose(card_key)
                    .expect("card pose should be present");
                if theme == ThemePreference::Light {
                    assert!(
                        pose.shadows().iter().any(|sh| !sh.inset),
                        "{page:?} {size:?}: Latte {card_key} must keep its outer box_shadow on outer shell"
                    );
                }

                // For Logs, confirm the first log row stays inset horizontally and inside the 1px frame.
                if page == Page::Logs {
                    let ([lx, ly, lw, _lh], _) =
                        rt.presented("log-1").expect("log-1 presented in Logs");
                    assert!(
                        (lx - (cx + 1.0)).abs() <= 0.5
                            && ((lx + lw) - (cx + cw - 1.0)).abs() <= 0.5
                            && ly >= cy + 1.0 - 0.5,
                        "Logs {theme:?} {size:?}: log-1 [{lx}, {ly}, {lw}] must remain inside 1pt card frame [{cx}, {cy}, {cw}, {ch}]"
                    );
                }

                // For Connections, verify the scroll viewport ends 1pt above the card bottom and
                // the selected last row stays strictly inside the 1px border frame.
                if page == Page::Connections {
                    let ([_sx, sy, _sw, sh], _) = rt
                        .presented("conn-list-scroll")
                        .expect("conn-list-scroll presented");
                    assert!(
                        ((sy + sh) - (cy + ch - 1.0)).abs() <= 0.5,
                        "{page:?} {theme:?} {size:?}: conn-list-scroll bottom ({}) must sit 1pt above {card_key} bottom ({})",
                        sy + sh,
                        cy + ch
                    );
                    let last_id = rt
                        .state
                        .app
                        .connections
                        .connections
                        .last()
                        .expect("demo connections non-empty")
                        .id
                        .clone();
                    let last_key = format!("conn-{last_id}");
                    let ([lx, ly, lw, lh], _) = rt
                        .presented(&last_key)
                        .unwrap_or_else(|| panic!("missing {last_key}"));
                    assert!(
                        (lx - (cx + 1.0)).abs() <= 0.5
                            && ((lx + lw) - (cx + cw - 1.0)).abs() <= 0.5
                            && ly + lh <= cy + ch - 1.0 + 0.5,
                        "{page:?} {theme:?} {size:?}: selected last row [{lx}, {ly}, {lw}, {lh}] must remain inside 1pt frame of {card_key} [{cx}, {cy}, {cw}, {ch}]"
                    );
                }
            }
        }
    }
}

fn rect_max_delta(a: [f32; 4], b: [f32; 4]) -> f32 {
    (0..4).map(|k| (a[k] - b[k]).abs()).fold(0.0_f32, f32::max)
}

fn find_rect_by_suffix<S: 'static>(rt: &Runtime<S>, suffix: &str) -> Option<([f32; 4], bool)> {
    rt.elements()
        .into_iter()
        .find(|e| e.path.ends_with(suffix))
        .map(|e| (e.rect, e.moving))
}

#[test]
fn sidebar_indicator_flies_smoothly_on_rapid_page_clicks_and_settles_at_rest() {
    let (mut rt, _cmd_rx) = make_runtime(Page::Overview);
    let initial_ind = rt
        .elements()
        .into_iter()
        .find(|e| e.path.ends_with("/nav-active-indicator"))
        .expect("initial persistent sidebar indicator");
    let initial_bg = rt
        .elements()
        .into_iter()
        .find(|e| e.path.ends_with("/nav-active-bg"))
        .expect("initial persistent sidebar active background");
    let expected_ind_path = initial_ind.path;
    let expected_bg_path = initial_bg.path;
    assert!(!initial_ind.moving, "initial frame must be settled");
    assert!(
        (initial_ind.rect[2] - 2.5).abs() < 0.5 && (initial_ind.rect[3] - 16.0).abs() < 0.5,
        "unexpected indicator size: {:?}",
        initial_ind.rect
    );

    let (ov_rect, _) = rt.presented("nav-Overview").expect("nav-Overview");
    let (set_rect, _) = rt.presented("nav-Settings").expect("nav-Settings");
    let min_y = ov_rect[1] + 9.0;
    let max_y = set_rect[1] + 9.0;

    let mut last_rect = initial_ind.rect;
    let mut saw_mid_flight = false;
    for (target_key, step_frames) in [
        ("nav-Proxies", 24usize),
        ("nav-Connections", 24usize),
        ("nav-Settings", 24usize),
        ("nav-Overview", 24usize),
        ("nav-Rules", 5usize),
        ("nav-Logs", 5usize),
        ("nav-Connections", 70usize),
    ] {
        let (x, y) = rt.find(target_key).expect("sidebar nav target present");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        for f in 0..step_frames {
            rt.frame(1.0 / 60.0);
            let els = rt.elements();
            let indicators: Vec<_> = els
                .iter()
                .filter(|e| e.path.ends_with("/nav-active-indicator"))
                .collect();
            assert_eq!(
                indicators.len(),
                1,
                "expected exactly one persistent nav-active-indicator on {target_key} frame {f}, found {}",
                indicators.len()
            );
            let ind = indicators[0];
            assert_eq!(
                ind.path, expected_ind_path,
                "nav-active-indicator remounted under a different path ({} -> {}) on {target_key} frame {f} (causes pop-out/pop-in/appear-then-jump)",
                expected_ind_path, ind.path
            );
            assert!(
                !ind.exiting && ind.opacity >= 0.99,
                "nav-active-indicator must stay continuously visible without pop-in/pop-out: exiting={}, opacity={}",
                ind.exiting,
                ind.opacity
            );

            let bg = els
                .iter()
                .find(|e| e.path == expected_bg_path)
                .unwrap_or_else(|| {
                    panic!("expected persistent {expected_bg_path} on {target_key} frame {f}")
                });
            assert!(
                (ind.rect[0] - bg.rect[0]).abs() < 0.5
                    && (ind.rect[1] - (bg.rect[1] + 9.0)).abs() < 0.5,
                "nav-active-indicator detached from nav-active-bg on {target_key} frame {f}: ind={:?}, bg={:?}",
                ind.rect,
                bg.rect
            );
            assert!(
                ind.rect[0] >= 0.0 && ind.rect[0] + ind.rect[2] <= SIDEBAR_WIDTH,
                "sidebar indicator overflowed sidebar horizontally: {:?}",
                ind.rect
            );
            assert!(
                ind.rect[1] >= min_y - 0.5 && ind.rect[1] <= max_y + 0.5,
                "sidebar indicator overshot vertical nav bounds [{min_y}, {max_y}]: {:?}",
                ind.rect
            );
            if (ind.rect[1] - last_rect[1]).abs() > 0.1 {
                saw_mid_flight = true;
            }
            saw_mid_flight |= ind.moving;
            last_rect = ind.rect;
        }
    }

    assert!(
        saw_mid_flight,
        "sidebar indicator must glide smoothly during 60fps page transitions"
    );

    let (nav_conn_rect, _) = rt
        .presented("nav-Connections")
        .expect("nav-Connections presented");
    let (final_rect, final_moving) = find_rect_by_suffix(&rt, "/nav-active-indicator")
        .expect("final persistent nav-active-indicator");
    assert!(
        !final_moving && !rt.animating,
        "sidebar indicator must settle cleanly with zero residual animation"
    );
    assert!(
        (final_rect[0] - nav_conn_rect[0]).abs() < 0.5
            && (final_rect[1] - (nav_conn_rect[1] + 9.0)).abs() < 0.5,
        "indicator did not land cleanly on nav-Connections: indicator={final_rect:?}, nav={nav_conn_rect:?}"
    );
}

#[test]
fn sidebar_indicator_60fps_cross_group_has_zero_motion_gate_findings_and_aligns_all_pages() {
    let (rt, _cmd_rx) = make_runtime(Page::Overview);
    let mut run = motion_gate::Run::new(rt, 60.0);
    run.idle(0.1);
    run.step();

    for (target_key, settle_secs) in [
        ("nav-Proxies", 0.40),
        ("nav-Connections", 0.40),
        ("nav-Settings", 0.45),
        ("nav-Overview", 0.45),
        ("nav-Rules", 0.12),
        ("nav-Logs", 0.12),
        ("nav-Dns", 0.40),
        ("nav-Overview", 0.55),
    ] {
        run.act(&format!("tap {target_key}"), |rt| {
            motion_gate::Run::tap(rt, target_key);
        });
        run.play(settle_secs);
    }
    run.quiet();
    run.play(0.25);

    // At 60fps, a 288pt critically damped spring launch has analytic acceleration ~21 pt/frame^2
    // (exceeding motion_gate's 120Hz-calibrated 10 pt/frame `jerk` threshold), so gate every
    // discontinuity / lifecycle / settle finding here (and verify zero findings at all at rest).
    let indicator_findings: Vec<_> = run
        .finish()
        .into_iter()
        .filter(|f| {
            (f.element.contains("nav-active-indicator") || f.element.contains("nav-active-bg"))
                && f.kind != "jerk"
        })
        .collect();
    assert!(
        indicator_findings.is_empty(),
        "60fps cross-group sidebar transitions must have zero motion_gate findings (appear-then-jump/pop-in/pop-out/jump/overshoot/reversal/wakes-after-end): {indicator_findings:#?}"
    );

    let (mut rt, _cmd_rx) = make_runtime(Page::Overview);
    for page in Page::ALL {
        let key = format!("nav-{page:?}");
        click_key(&mut rt, &key, 0.016);
        for _ in 0..60 {
            rt.frame(1.0 / 60.0);
        }
        let (nav_rect, _) = rt
            .presented(&key)
            .unwrap_or_else(|| panic!("missing {key}"));
        let (ind_rect, ind_moving) = find_rect_by_suffix(&rt, "/nav-active-indicator")
            .unwrap_or_else(|| panic!("missing nav-active-indicator on {page:?}"));
        let (bg_rect, bg_moving) = find_rect_by_suffix(&rt, "/nav-active-bg")
            .unwrap_or_else(|| panic!("missing nav-active-bg on {page:?}"));
        assert!(
            !ind_moving && !bg_moving && !rt.animating,
            "sidebar indicator failed to settle at rest on {page:?}"
        );
        assert!(
            (bg_rect[0] - nav_rect[0]).abs() < 0.5
                && (bg_rect[1] - nav_rect[1]).abs() < 0.5
                && (ind_rect[0] - nav_rect[0]).abs() < 0.5
                && (ind_rect[1] - (nav_rect[1] + 9.0)).abs() < 0.5,
            "sidebar indicator misaligned on {page:?}: nav={nav_rect:?}, bg={bg_rect:?}, ind={ind_rect:?}"
        );
    }
}

#[test]
fn mode_segmented_control_glides_on_rapid_clicks_and_isolates_main_and_popover_scopes() {
    let (mut rt, _cmd_rx) = make_runtime(Page::Overview);
    let (rule_rect, _) = rt.presented("tb-rule").expect("tb-rule presented");
    let (direct_rect, _) = rt.presented("tb-direct").expect("tb-direct presented");
    let min_x = rule_rect[0];
    let max_right = direct_rect[0] + direct_rect[2];

    let (mut last_pill, _) = find_rect_by_suffix(&rt, "/main:mode-seg/seg-indicator")
        .expect("initial main seg-indicator on tb-rule");
    let mut saw_moving = false;

    for (target, frames) in [
        ("tb-global", 6usize),
        ("tb-direct", 6usize),
        ("tb-rule", 6usize),
        ("tb-direct", 120usize),
    ] {
        let (x, y) = rt.find(target).expect("toolbar mode target present");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        for _ in 0..frames {
            rt.frame(1.0 / 120.0);
            let (rect, moving) = find_rect_by_suffix(&rt, "/main:mode-seg/seg-indicator")
                .expect("expected main seg-indicator while switching toolbar mode");
            assert!(
                rect[0] >= min_x - 0.5 && rect[0] + rect[2] <= max_right + 0.5,
                "main seg-indicator overshot/overflowed segmented container: pill={rect:?}, bounds=[{min_x}, {max_right}]"
            );
            assert!(
                rect_max_delta(rect, last_pill) < 20.0,
                "main seg-indicator jumped during rapid click retarget: {last_pill:?} -> {rect:?}"
            );
            saw_moving |= moving;
            last_pill = rect;
        }
    }
    assert!(
        saw_moving,
        "main mode segmented indicator must animate smoothly"
    );
    assert!(
        !rt.animating,
        "main mode segmented control must reach zero-redraw rest state"
    );
    assert!(
        (last_pill[0] - direct_rect[0]).abs() < 1.0,
        "main seg-indicator did not land on tb-direct: pill={last_pill:?}, tb-direct={direct_rect:?}"
    );

    let mut mb_state = UiState::new(AppState::demo_fixture(ThemePreference::Dark, false), None);
    mb_state.menubar_only = true;
    let mut pop_rt = Runtime::new(mb_state, shell::view, (340.0, 800.0), Env::new(true, 2.0));
    pop_rt.frame(0.0);
    let (mb_rule_rect, _) = pop_rt
        .presented("mb-mode-rule")
        .expect("mb-mode-rule presented");
    let (mb_direct_rect, _) = pop_rt
        .presented("mb-mode-direct")
        .expect("mb-mode-direct presented");
    let (mut pop_last, _) = find_rect_by_suffix(&pop_rt, "/menubar:mode-seg/seg-indicator")
        .expect("initial popover seg-indicator on mb-mode-rule");
    let mut pop_moving = false;

    for (target, frames) in [("mb-mode-global", 6usize), ("mb-mode-direct", 120usize)] {
        let (x, y) = pop_rt.find(target).expect("popover mode target present");
        pop_rt.pointer_down(x, y);
        pop_rt.pointer_up(x, y);
        for _ in 0..frames {
            pop_rt.frame(1.0 / 120.0);
            let (rect, moving) = find_rect_by_suffix(&pop_rt, "/menubar:mode-seg/seg-indicator")
                .expect("expected popover seg-indicator");
            assert!(
                rect[0] >= mb_rule_rect[0] - 0.5
                    && rect[0] + rect[2] <= mb_direct_rect[0] + mb_direct_rect[2] + 0.5,
                "popover seg-indicator overflowed container: {rect:?}"
            );
            assert!(
                rect_max_delta(rect, pop_last) < 20.0,
                "popover seg-indicator jumped during rapid retarget: {pop_last:?} -> {rect:?}"
            );
            pop_moving |= moving;
            pop_last = rect;
        }
    }
    assert!(
        pop_moving,
        "popover mode seg-indicator must animate smoothly"
    );
    assert!(
        !pop_rt.animating,
        "popover mode segmented control must settle cleanly at rest"
    );
    assert!(
        (pop_last[0] - mb_direct_rect[0]).abs() < 1.0,
        "popover seg-indicator did not land on mb-mode-direct: pill={pop_last:?}, target={mb_direct_rect:?}"
    );
}

#[test]
fn switch_knob_animates_without_overshoot_on_rapid_toggles_and_settles() {
    let (mut rt, _cmd_rx) = make_runtime(Page::Settings);
    rt.wheel(640.0, 400.0, -320.0);
    rt.frame(0.01);
    let (track, _) = rt.presented("set-lan").expect("set-lan switch rendered");
    let (initial_knob, _) =
        find_rect_by_suffix(&rt, "/set-lan/knob").expect("set-lan knob rendered");
    let knob_w = initial_knob[2];
    let min_x = track[0] + 2.0;
    let max_x = track[0] + track[2] - knob_w - 2.0;

    let mut saw_mid_position = false;
    let mut last_x = initial_knob[0];
    for frames in [5usize, 5usize, 120usize] {
        let (cx, cy) = rt.find("set-lan").expect("set-lan hit target");
        rt.pointer_down(cx, cy);
        rt.pointer_up(cx, cy);
        for _ in 0..frames {
            rt.frame(1.0 / 120.0);
            let (knob, _) = find_rect_by_suffix(&rt, "/set-lan/knob").expect("knob mounted");
            assert!(
                knob[0] >= min_x - 0.5 && knob[0] <= max_x + 0.5,
                "switch knob overshot track bounds: x={}, allowed=[{min_x}, {max_x}]",
                knob[0]
            );
            assert!(
                (knob[0] - last_x).abs() < 6.0,
                "switch knob jumped unexpectedly: {last_x} -> {}",
                knob[0]
            );
            if knob[0] > min_x + 1.0 && knob[0] < max_x - 1.0 {
                saw_mid_position = true;
            }
            last_x = knob[0];
        }
    }

    assert!(
        saw_mid_position,
        "switch knob should pass smoothly through intermediate positions"
    );
    assert!(
        !rt.animating,
        "switch animation must settle to zero-redraw rest state"
    );
    assert!(
        (last_x - max_x).abs() < 1.0,
        "switch knob did not land on right edge after 3 toggles: x={last_x}, max_x={max_x}"
    );
}

#[test]
fn menubar_scene_preview_renders_opaque_dual_theme_cards_without_native_glass_shell() {
    for (theme, dark) in [
        (ThemePreference::Dark, true),
        (ThemePreference::Light, false),
    ] {
        let mut state = UiState::new(AppState::demo_fixture(theme, false), None);
        state.menubar_only = true;
        let mut preview_rt = Runtime::new(state, shell::view, (480.0, 820.0), Env::new(dark, 2.0));
        preview_rt.frame(0.0);
        assert!(
            preview_rt.find("menubar-glass-shell").is_none(),
            "ScenePreview must keep opaque fallback without native glass shell"
        );
        assert!(preview_rt.find("menubar-flyout").is_some());
        assert!(!preview_rt.animating);
    }
}

#[test]
fn scrollable_lists_mount_bounded_clip_fade_viewports_and_stay_interactive() {
    for (page, page_key, scroll_key, first_row_key) in [
        (
            Page::Connections,
            "page-Connections",
            "conn-list-scroll",
            "conn-c2",
        ),
        (Page::Logs, "page-Logs", "log-list-scroll", "log-1"),
        (Page::Rules, "page-Rules", "rule-list-scroll", "rule-0"),
    ] {
        for size in [(1280.0, 820.0), (960.0, 640.0)] {
            let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
            app.page = page;
            // Expand lists so wheel scrolling actually exercises overflow across all three pages.
            if page == Page::Connections {
                let template = app.connections.connections[0].clone();
                for idx in 0..24 {
                    let mut extra = template.clone();
                    extra.id = format!("extra-conn-{idx}");
                    app.connections.connections.push(extra);
                }
            } else if page == Page::Logs {
                let template = app.logs[0].clone();
                for idx in 100..135 {
                    let mut extra = template.clone();
                    extra.id = idx;
                    app.logs.push_back(extra);
                }
            } else if page == Page::Rules {
                app.add_rule_open = size == (960.0, 640.0);
            }

            let mut rt = Runtime::new(
                UiState::new(app, None),
                shell::view,
                size,
                Env::new(true, 2.0),
            );
            rt.frame(0.0);

            // Page root fits strictly within the viewport with zero outer scroll overflow
            // (preventing nested vertical scroll trapping in Rune).
            let ([_px, py, _pw, ph], _) = rt
                .presented(page_key)
                .unwrap_or_else(|| panic!("{page:?} at {size:?}: missing {page_key}"));
            assert!(
                py + ph <= size.1 + 1.0,
                "{page:?} at {size:?}: {page_key} overflowed viewport (bottom={}, viewport_h={})",
                py + ph,
                size.1
            );

            let ([sx, sy, sw, sh], _) = rt
                .presented(scroll_key)
                .unwrap_or_else(|| panic!("{page:?} at {size:?}: missing {scroll_key}"));
            assert!(
                sw > 400.0 && sh >= 120.0 && sy + sh <= size.1 + 1.0,
                "{page:?} at {size:?}: {scroll_key} out of bounds rect=[{sx}, {sy}, {sw}, {sh}]"
            );
            let before_y = rt
                .presented(first_row_key)
                .unwrap_or_else(|| panic!("{page:?} at {size:?}: missing {first_row_key}"))
                .0[1];
            assert!(
                !rt.animating,
                "{page:?} at {size:?}: static list must settle with zero idle animation"
            );

            rt.wheel(sx + sw * 0.5, sy + sh * 0.5, -180.0);
            for _ in 0..45 {
                rt.frame(1.0 / 60.0);
            }
            let after_y = rt
                .presented(first_row_key)
                .map(|(r, _)| r[1])
                .unwrap_or(-1000.0);
            assert!(
                after_y < before_y - 20.0,
                "{page:?} at {size:?}: wheel scroll did not advance {scroll_key} (before_y={before_y}, after_y={after_y})"
            );

            rt.update(|s, _| match page {
                Page::Connections => s.app.conn_search = "__no_match_xyz__".into(),
                Page::Logs => s.app.log_search = "__no_match_xyz__".into(),
                Page::Rules => s.app.rule_search = "__no_match_xyz__".into(),
                _ => {}
            });
            rt.frame(1.0 / 60.0);
            if page == Page::Rules {
                assert!(
                    rt.find("rule-empty-state").is_some(),
                    "Rules page must show rule-empty-state when filter matches 0 rows"
                );
            }
        }
    }

    let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
    app.page = Page::Connections;
    app.selected_conn_id = Some("c2".into());
    let mut drawer_rt = Runtime::new(
        UiState::new(app, None),
        shell::view,
        (960.0, 640.0),
        Env::new(true, 2.0),
    );
    drawer_rt.frame(0.0);
    assert!(
        drawer_rt.find("drawer-body-scroll").is_some(),
        "conn-drawer must mount drawer-body-scroll"
    );
}

fn switch_checked<S: 'static>(rt: &Runtime<S>, key: &str) -> bool {
    let suffix = format!("/{key}");
    let elements = rt.elements();
    let (idx, sw) = elements
        .iter()
        .enumerate()
        .find(|(_, el)| el.path.ends_with(&suffix))
        .unwrap_or_else(|| panic!("expected switch element '{key}' in rendered tree"));
    assert_eq!(sw.role, "switch", "element '{key}' must have role 'switch'");
    let knob = elements
        .iter()
        .find(|el| el.parent == Some(idx))
        .unwrap_or_else(|| panic!("expected knob child under switch '{key}'"));
    let rel_x = knob.target[0] - sw.target[0];
    let on_x = sw.target[2] - knob.target[2] - 2.0;
    if (rel_x - on_x).abs() < 0.5 {
        true
    } else if (rel_x - 2.0).abs() < 0.5 {
        false
    } else {
        panic!("unexpected knob target offset for '{key}': rel_x={rel_x} (off=2.0, on={on_x})");
    }
}

#[test]
fn sysproxy_optimistic_toggle_syncs_ui_surfaces_within_one_frame_and_handles_rapid_clicks() {
    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
    let (_ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(32);
    let bridge = UiBridge {
        command_tx: cmd_tx,
        event_rx: ev_rx,
        on_waker_ready: None,
        on_ready: None,
        on_quit: None,
    };

    let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
    app.page = Page::Settings;
    app.active_port = Some(Port::try_new(17890).expect("valid port"));
    app.port_draft = "17890".into();
    app.system_proxy = SystemProxyState::Off;

    let mut main_rt = Runtime::new(
        UiState::new(app.clone(), Some(bridge)),
        shell::view,
        (1280.0, 820.0),
        Env::new(true, 2.0),
    );
    main_rt.frame(0.0);

    let (mut mb_rt, mb_cmd_rx) = make_menubar_preview_runtime(app, (340.0, 820.0), true);

    assert!(!switch_checked(&main_rt, "tb-sysproxy"));
    assert!(!switch_checked(&main_rt, "set-sysproxy"));
    assert!(!switch_checked(&mb_rt, "mb-sysproxy-sw"));

    // 1. Entry #1 (Toolbar switch): flips within 1 frame without waiting for backend event.
    let t0 = std::time::Instant::now();
    click_key(&mut main_rt, "tb-sysproxy", 0.016);
    assert!(
        t0.elapsed() < std::time::Duration::from_millis(50),
        "optimistic toolbar toggle must settle within 50ms"
    );
    assert_eq!(
        main_rt.state.app.system_proxy,
        SystemProxyState::Ours { port: 17890 }
    );
    assert!(switch_checked(&main_rt, "tb-sysproxy"));
    assert!(switch_checked(&main_rt, "set-sysproxy"));
    assert_eq!(
        cmd_rx.try_recv().expect("toolbar ToggleSystemProxy"),
        UiCommand::ToggleSystemProxy
    );
    let snap = main_rt.state.app.clone();
    mb_rt.update(|p, _| p.app = snap);
    mb_rt.frame(0.016);
    assert!(switch_checked(&mb_rt, "mb-sysproxy-sw"));

    // 2. Entry #2 (Settings switch): turns Off within 1 frame across toolbar and settings.
    click_key(&mut main_rt, "set-sysproxy", 0.032);
    assert_eq!(main_rt.state.app.system_proxy, SystemProxyState::Off);
    assert!(!switch_checked(&main_rt, "tb-sysproxy"));
    assert!(!switch_checked(&main_rt, "set-sysproxy"));
    assert_eq!(
        cmd_rx.try_recv().expect("settings ToggleSystemProxy"),
        UiCommand::ToggleSystemProxy
    );
    let snap = main_rt.state.app.clone();
    mb_rt.update(|p, _| p.app = snap);
    mb_rt.frame(0.032);
    assert!(!switch_checked(&mb_rt, "mb-sysproxy-sw"));

    // 3. Menubar preview tile + inner switch: flips immediately and emits once (no double-toggle bubble).
    click_key(&mut mb_rt, "mb-sysproxy", 0.048);
    assert_eq!(
        mb_rt.state.app.system_proxy,
        SystemProxyState::Ours { port: 17890 }
    );
    assert!(switch_checked(&mb_rt, "mb-sysproxy-sw"));
    assert_eq!(
        mb_cmd_rx
            .try_recv()
            .expect("menubar tile ToggleSystemProxy"),
        UiCommand::ToggleSystemProxy
    );
    assert!(mb_cmd_rx.try_recv().is_err());

    click_key(&mut mb_rt, "mb-sysproxy-sw", 0.064);
    assert_eq!(mb_rt.state.app.system_proxy, SystemProxyState::Off);
    assert!(!switch_checked(&mb_rt, "mb-sysproxy-sw"));
    assert_eq!(
        mb_cmd_rx
            .try_recv()
            .expect("menubar switch ToggleSystemProxy"),
        UiCommand::ToggleSystemProxy
    );
    assert!(
        mb_cmd_rx.try_recv().is_err(),
        "clicking mb-sysproxy-sw must emit ToggleSystemProxy exactly once"
    );

    click_key(&mut main_rt, "tb-sysproxy", 0.096);
    click_key(&mut main_rt, "tb-sysproxy", 0.112);
    click_key(&mut main_rt, "tb-sysproxy", 0.128);
    assert_eq!(
        main_rt.state.app.system_proxy,
        SystemProxyState::Ours { port: 17890 }
    );
    assert!(switch_checked(&main_rt, "tb-sysproxy"));
    assert!(switch_checked(&main_rt, "set-sysproxy"));
}

#[test]
fn sysproxy_optimistic_toggle_rolls_back_cleanly_on_conflict_and_failure() {
    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(32);
    let bridge = UiBridge {
        command_tx: cmd_tx,
        event_rx: ev_rx,
        on_waker_ready: None,
        on_ready: None,
        on_quit: None,
    };

    let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
    app.page = Page::Settings;
    app.active_port = Some(Port::try_new(17890).expect("valid port"));
    app.port_draft = "17890".into();
    app.system_proxy = SystemProxyState::OtherApp {
        endpoint: "127.0.0.1:7890".into(),
    };

    let mut rt = Runtime::new(
        UiState::new(app, Some(bridge)),
        shell::view,
        (1280.0, 820.0),
        Env::new(true, 2.0),
    );
    rt.frame(0.0);
    assert!(!switch_checked(&rt, "tb-sysproxy"));
    assert!(!switch_checked(&rt, "set-sysproxy"));

    // 1. Optimistic enable from OtherApp -> backend reports active conflict -> rolls back to OtherApp + takeover card.
    click_key(&mut rt, "tb-sysproxy", 0.016);
    assert_eq!(
        cmd_rx.try_recv().expect("ToggleSystemProxy dispatched"),
        UiCommand::ToggleSystemProxy
    );
    assert!(
        switch_checked(&rt, "tb-sysproxy") && switch_checked(&rt, "set-sysproxy"),
        "both switches must turn on optimistically within 1 frame"
    );

    ev_tx
        .send(BackendEvent::SystemProxy(SystemProxyState::OtherApp {
            endpoint: "127.0.0.1:7890".into(),
        }))
        .expect("send conflict state");
    ev_tx
        .send(BackendEvent::SystemProxyTakeoverRequired(
            SystemProxyTakeoverPrompt {
                endpoint: "127.0.0.1:7890".into(),
                our_port: 17890,
                kind: SystemProxyConflictKind::ActiveLocalProxy,
            },
        ))
        .expect("send takeover prompt");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    rt.frame(0.032);
    assert!(
        !switch_checked(&rt, "tb-sysproxy") && !switch_checked(&rt, "set-sysproxy"),
        "conflict must roll both switches cleanly back to off"
    );
    assert!(!rt.state.app.system_proxy.is_ours());
    assert!(rt.find("sysproxy-takeover-card").is_some());
    assert!(rt.find("tb-sysproxy-conflict-dot").is_some());
    assert!(rt.find("set-sysproxy-other-badge").is_some());

    // 2. Confirm takeover -> optimistic on -> backend force takeover fails -> rolls back to OtherApp + error toast.
    click_key(&mut rt, "sysproxy-takeover-confirm", 0.048);
    assert_eq!(
        cmd_rx
            .try_recv()
            .expect("ForceTakeoverSystemProxy dispatched"),
        UiCommand::ForceTakeoverSystemProxy
    );
    assert!(rt.find("sysproxy-takeover-card").is_none());
    assert!(switch_checked(&rt, "tb-sysproxy") && switch_checked(&rt, "set-sysproxy"));

    ev_tx
        .send(BackendEvent::SystemProxy(SystemProxyState::OtherApp {
            endpoint: "127.0.0.1:7890".into(),
        }))
        .expect("send rollback state");
    ev_tx
        .send(BackendEvent::Toast(ToastNotice::new(
            ToastLevel::Error,
            "接管系统代理失败",
            Some("无法读写 macOS 系统代理设置，请检查当前网络服务或系统权限后重试。".into()),
            None,
        )))
        .expect("send failure toast");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    rt.frame(0.064);
    assert!(!switch_checked(&rt, "tb-sysproxy") && !switch_checked(&rt, "set-sysproxy"));
    assert!(!rt.state.app.system_proxy.is_ours());
    assert!(rt.find("toast-card").is_some());

    // 3. Toggle Off -> On failure rolls back to Off + toast; Toggle Ours -> Off failure rolls back to Ours + toast.
    rt.update(|s, _| {
        s.app.system_proxy = SystemProxyState::Off;
        s.app.toast = None;
    });
    rt.frame(0.080);
    click_key(&mut rt, "set-sysproxy", 0.096);
    assert!(switch_checked(&rt, "tb-sysproxy") && switch_checked(&rt, "set-sysproxy"));
    assert_eq!(
        cmd_rx.try_recv().expect("ToggleSystemProxy dispatched"),
        UiCommand::ToggleSystemProxy
    );
    ev_tx
        .send(BackendEvent::SystemProxy(SystemProxyState::Off))
        .expect("send off rollback");
    ev_tx
        .send(BackendEvent::Toast(ToastNotice::new(
            ToastLevel::Error,
            "切换系统代理失败",
            Some("无法读写 macOS 系统代理设置，请检查当前网络服务或系统权限后重试。".into()),
            None,
        )))
        .expect("send toggle failure toast");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    rt.frame(0.112);
    assert!(!switch_checked(&rt, "tb-sysproxy") && !switch_checked(&rt, "set-sysproxy"));
    assert!(rt.find("toast-card").is_some());

    rt.update(|s, _| {
        s.app.system_proxy = SystemProxyState::Ours { port: 17890 };
        s.app.toast = None;
    });
    rt.frame(0.128);
    click_key(&mut rt, "tb-sysproxy", 0.144);
    assert!(!switch_checked(&rt, "tb-sysproxy") && !switch_checked(&rt, "set-sysproxy"));
    assert_eq!(
        cmd_rx.try_recv().expect("ToggleSystemProxy dispatched"),
        UiCommand::ToggleSystemProxy
    );
    ev_tx
        .send(BackendEvent::SystemProxy(SystemProxyState::Ours {
            port: 17890,
        }))
        .expect("send ours rollback");
    ev_tx
        .send(BackendEvent::Toast(ToastNotice::new(
            ToastLevel::Error,
            "切换系统代理失败",
            Some("无法读写 macOS 系统代理设置，请检查当前网络服务或系统权限后重试。".into()),
            None,
        )))
        .expect("send disable failure toast");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    rt.frame(0.160);
    assert!(switch_checked(&rt, "tb-sysproxy") && switch_checked(&rt, "set-sysproxy"));
    assert!(rt.state.app.system_proxy.is_ours());
    assert!(rt.find("toast-card").is_some());
}

#[test]
fn toolbar_and_settings_theme_toggle_syncs_without_removed_preset_popover() {
    let (mut rt, cmd_rx) = make_runtime(Page::Overview);
    rt.on_key = Some(on_key);

    assert_eq!(rt.state.app.settings.theme, ThemePreference::Dark);
    assert!(rt.find("tb-theme").is_some());
    assert!(
        rt.find("tb-theme-preset").is_none(),
        "toolbar color-preset picker must be removed under unified theme"
    );
    assert!(rt.find("theme-popover").is_none());

    click_key(&mut rt, "tb-theme", 0.05);
    assert_eq!(rt.state.app.settings.theme, ThemePreference::Light);
    assert!(matches!(
        cmd_rx
            .try_recv()
            .expect("SaveSettings dispatched for light toggle"),
        UiCommand::SetTheme(ThemePreference::Light)
    ));

    click_key(&mut rt, "nav-Settings", 0.10);
    assert!(rt.find("page-Settings").is_some());
    assert!(rt.find("theme-跟随系统").is_some());
    assert!(rt.find("theme-深色").is_some());
    assert!(rt.find("theme-浅色").is_some());
    for removed in [
        "set-color-theme-catppuccin",
        "set-color-theme-aurora-mist",
        "set-color-theme-cloud-iris",
        "set-color-theme-pastel-porcelain",
    ] {
        assert!(
            rt.find(removed).is_none(),
            "removed multi-theme preset card {removed} must stay absent"
        );
    }

    click_key(&mut rt, "theme-深色", 0.15);
    assert_eq!(rt.state.app.settings.theme, ThemePreference::Dark);
    assert!(matches!(
        cmd_rx
            .try_recv()
            .expect("SaveSettings dispatched for dark mode"),
        UiCommand::SetTheme(ThemePreference::Dark)
    ));
}

#[test]
fn dual_mode_palettes_render_all_pages_and_menubar_without_overflow_or_panic() {
    let win_sizes = [(1280.0, 820.0), (960.0, 640.0)];

    for mode in [ThemePreference::Dark, ThemePreference::Light] {
        let is_dark = mode == ThemePreference::Dark;

        for (w, h) in win_sizes {
            let app = AppState::demo_fixture(mode, false);
            let mut rt = Runtime::new(
                UiState::new(app, None),
                shell::view,
                (w, h),
                Env::new(is_dark, 2.0),
            );
            for (idx, page) in Page::ALL.into_iter().enumerate() {
                rt.update(|s, _| s.go(page));
                rt.frame(idx as f64 * 0.05);
                let page_key = format!("page-{page:?}");
                let ([px, _py, pw, _ph], _) = rt
                    .presented(&page_key)
                    .unwrap_or_else(|| panic!("{mode:?} {w}x{h} {page:?}: missing {page_key}"));
                assert!(
                    px + pw <= w + 0.5,
                    "{mode:?} {w}x{h} {page:?}: page right edge ({}) overflows window width ({w})",
                    px + pw
                );
            }
        }

        let mb_app = AppState::demo_fixture(mode, false);
        let mut mb_state = UiState::new(mb_app, None);
        mb_state.menubar_only = true;
        let mut mb_rt = Runtime::new(
            mb_state,
            shell::view,
            (340.0, 800.0),
            Env::new(is_dark, 2.0),
        );
        mb_rt.frame(0.0);
        let ([mx, _my, mw, mh], _) = mb_rt
            .presented("menubar-flyout")
            .unwrap_or_else(|| panic!("{mode:?}: missing menubar-flyout"));
        assert!(
            mx >= -0.5 && mx + mw <= 340.5 && mh > 300.0,
            "{mode:?}: menubar bounds [{mx}, {mw}, {mh}] invalid"
        );
    }
}

#[test]
fn settings_tun_and_helper_render_all_states_dispatch_commands_and_fit_dark_light_sizes() {
    for (theme, size, label) in [
        (ThemePreference::Dark, (1280.0, 820.0), "dark-1280x820"),
        (ThemePreference::Light, (960.0, 640.0), "light-960x640"),
    ] {
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
        let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(32);
        let bridge = UiBridge {
            command_tx: cmd_tx,
            event_rx: ev_rx,
            on_waker_ready: None,
            on_ready: None,
            on_quit: None,
        };
        let mut app = AppState::demo_fixture(theme, false);
        app.page = Page::Settings;
        let mut rt = Runtime::new(
            UiState::new(app, Some(bridge)),
            shell::view,
            size,
            Env::new(true, 2.0),
        );
        rt.frame(0.0);

        rt.wheel(size.0 * 0.6, size.1 * 0.5, -240.0);
        rt.frame(0.05);

        let ([trx, _, trw, _], _) = rt
            .presented("set-tun-row")
            .unwrap_or_else(|| panic!("{label}: set-tun-row missing"));
        let ([tx, _, tw, _], _) = rt
            .presented("set-tun")
            .unwrap_or_else(|| panic!("{label}: set-tun missing"));
        assert!(tx + tw <= trx + trw + 0.5, "{label}: set-tun overflows row");

        let ([hrx, _, hrw, _], _) = rt
            .presented("set-helper-row")
            .unwrap_or_else(|| panic!("{label}: set-helper-row missing"));
        let ([ix, _, iw, _], _) = rt
            .presented("set-helper-install")
            .unwrap_or_else(|| panic!("{label}: set-helper-install missing"));
        assert!(
            ix + iw <= hrx + hrw + 0.5,
            "{label}: set-helper-install overflows row"
        );

        click_key(&mut rt, "set-tun", 0.10);
        assert_eq!(
            cmd_rx.try_recv().expect("ToggleTun dispatched"),
            UiCommand::ToggleTun
        );
        click_key(&mut rt, "set-helper-install", 0.15);
        assert_eq!(
            cmd_rx.try_recv().expect("InstallHelper dispatched"),
            UiCommand::InstallHelper
        );

        ev_tx
            .send(BackendEvent::Tun(TunStatus::InstallingHelper))
            .expect("send installing tun");
        ev_tx
            .send(BackendEvent::HelperService(HelperServiceState::Installing))
            .expect("send installing helper");
        rt.update(|s, _| {
            s.drain_backend_events();
        });
        rt.frame(0.20);
        assert!(rt.find("set-tun-status-badge").is_some());
        assert!(rt.find("set-helper-busy").is_some());
        click_key(&mut rt, "set-tun", 0.25);
        assert!(
            cmd_rx.try_recv().is_err(),
            "{label}: busy InstallingHelper state must ignore duplicate ToggleTun click"
        );

        ev_tx
            .send(BackendEvent::CoreStatus(CoreStatus::Running {
                version: "0.30.0".into(),
                pid: Some(4242),
                started_at_unix: 100,
                under_helper: true,
            }))
            .expect("send under-helper core");
        ev_tx
            .send(BackendEvent::HelperService(HelperServiceState::Installed))
            .expect("send installed helper");
        ev_tx
            .send(BackendEvent::Tun(TunStatus::Running))
            .expect("send running tun");
        rt.update(|s, _| {
            s.drain_backend_events();
        });
        rt.frame(0.30);
        assert!(rt.find("set-tun-status-badge").is_some());
        let ([hrx, _, hrw, _], _) = rt
            .presented("set-helper-row")
            .expect("set-helper-row installed");
        let ([ux, _, uw, _], _) = rt
            .presented("set-helper-uninstall")
            .expect("set-helper-uninstall presented");
        assert!(
            ux + uw <= hrx + hrw + 0.5,
            "{label}: set-helper-uninstall overflows row"
        );
        click_key(&mut rt, "set-tun", 0.35);
        assert_eq!(
            cmd_rx.try_recv().expect("ToggleTun off dispatched"),
            UiCommand::ToggleTun
        );
        click_key(&mut rt, "set-helper-uninstall", 0.40);
        assert_eq!(
            cmd_rx.try_recv().expect("UninstallHelper dispatched"),
            UiCommand::UninstallHelper
        );

        ev_tx
            .send(BackendEvent::Tun(TunStatus::BlockedByOther {
                reason: "utun 已被其他代理占用".into(),
            }))
            .expect("send blocked tun");
        rt.update(|s, _| {
            s.drain_backend_events();
        });
        rt.frame(0.45);
        assert!(rt.find("set-tun-status-badge").is_some());
        let ([trx, _, trw, _], _) = rt.presented("set-tun-row").expect("set-tun-row blocked");
        let ([dx, _, dw, _], _) = rt
            .presented("set-tun-status-detail")
            .expect("set-tun-status-detail blocked");
        assert!(
            dx + dw <= trx + trw + 0.5,
            "{label}: blocked detail overflows set-tun-row"
        );

        ev_tx
            .send(BackendEvent::HelperService(
                HelperServiceState::VersionMismatch {
                    installed: 1,
                    expected: 2,
                },
            ))
            .expect("send mismatch helper");
        ev_tx
            .send(BackendEvent::Tun(TunStatus::HelperVersionMismatch {
                installed: 1,
                expected: 2,
            }))
            .expect("send mismatch tun");
        rt.update(|s, _| {
            s.drain_backend_events();
        });
        rt.frame(0.50);
        let ([hrx, _, hrw, _], _) = rt
            .presented("set-helper-row")
            .expect("set-helper-row mismatch");
        let ([rx, _, rw, _], _) = rt
            .presented("set-helper-repair")
            .expect("set-helper-repair presented");
        let ([ux, _, uw, _], _) = rt
            .presented("set-helper-uninstall")
            .expect("set-helper-uninstall mismatch presented");
        assert!(
            rx + rw <= hrx + hrw + 0.5 && ux + uw <= hrx + hrw + 0.5,
            "{label}: mismatch helper buttons overflow row"
        );
        click_key(&mut rt, "set-helper-repair", 0.55);
        assert_eq!(
            cmd_rx.try_recv().expect("InstallHelper repair dispatched"),
            UiCommand::InstallHelper
        );
        click_key(&mut rt, "set-helper-uninstall", 0.60);
        assert_eq!(
            cmd_rx
                .try_recv()
                .expect("UninstallHelper mismatch dispatched"),
            UiCommand::UninstallHelper
        );

        ev_tx
            .send(BackendEvent::Tun(TunStatus::Off))
            .expect("send tun off");
        ev_tx
            .send(BackendEvent::HelperService(
                HelperServiceState::Uninstalling,
            ))
            .expect("send uninstalling helper");
        rt.update(|s, _| {
            s.drain_backend_events();
        });
        rt.frame(0.65);
        assert!(rt.find("set-tun-status-badge").is_some());
        assert!(rt.find("set-helper-busy").is_some());
        click_key(&mut rt, "set-tun", 0.70);
        assert!(
            cmd_rx.try_recv().is_err(),
            "{label}: Uninstalling state must ignore ToggleTun click"
        );
    }
}

#[test]
fn menubar_preview_renders_all_tun_states_and_syncs_toggle() {
    let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
    app.system_proxy = SystemProxyState::Off;
    app.tun_status = TunStatus::Off;
    app.helper_service = HelperServiceState::NotInstalled;

    let (mut rt, cmd_rx) = make_menubar_preview_runtime(app, (340.0, 900.0), true);

    assert!(rt.find("mb-tun-notice").is_none());
    click_key(&mut rt, "mb-tun", 0.05);

    rt.update(|s, _| {
        s.app.tun_status = TunStatus::InstallingHelper;
        s.app.helper_service = HelperServiceState::Installing;
    });
    rt.frame(0.10);
    let ([nx, _, nw, _], _) = rt
        .presented("mb-tun-notice")
        .expect("mb-tun-notice rendered during install");
    assert!(
        nx + nw <= 326.5,
        "mb-tun-notice overflows 340pt menubar preview: x={nx}, w={nw}"
    );
    click_key(&mut rt, "mb-tun", 0.15);

    rt.update(|s, _| {
        s.app.tun_status = TunStatus::Running;
        s.app.helper_service = HelperServiceState::Installed;
    });
    rt.frame(0.20);
    assert!(
        rt.find("mb-tun-notice").is_none(),
        "active TUN should display speed/sparkline hero instead of notice"
    );
    click_key(&mut rt, "mb-tun", 0.25);

    rt.update(|s, _| {
        s.app.tun_status = TunStatus::BlockedByOther {
            reason: "检测到其他 VPN 冲突".into(),
        };
    });
    rt.frame(0.30);
    let ([nx, _, nw, _], _) = rt
        .presented("mb-tun-notice")
        .expect("mb-tun-notice rendered when blocked");
    assert!(
        nx + nw <= 326.5,
        "blocked notice overflows 340pt menubar preview"
    );

    rt.update(|s, _| {
        s.app.tun_status = TunStatus::HelperVersionMismatch {
            installed: 1,
            expected: 2,
        };
        s.app.helper_service = HelperServiceState::VersionMismatch {
            installed: 1,
            expected: 2,
        };
    });
    rt.frame(0.35);
    let ([nx, _, nw, _], _) = rt
        .presented("mb-tun-notice")
        .expect("mb-tun-notice rendered on mismatch");
    assert!(
        nx + nw <= 326.5,
        "mismatch notice overflows 340pt menubar preview"
    );
    click_key(&mut rt, "mb-tun", 0.40);

    rt.update(|s, _| {
        s.app.tun_status = TunStatus::Off;
        s.app.helper_service = HelperServiceState::Uninstalling;
    });
    rt.frame(0.45);
    assert!(rt.find("mb-tun-notice").is_some());
    click_key(&mut rt, "mb-tun", 0.50);

    let recorded: Vec<UiCommand> = std::iter::from_fn(|| cmd_rx.try_recv().ok()).collect();
    assert_eq!(
        recorded,
        vec![
            UiCommand::ToggleTun,
            UiCommand::ToggleTun,
            UiCommand::ToggleTun,
        ]
    );
}

fn rect_intersection_area(a: [f32; 4], b: [f32; 4]) -> f32 {
    let x0 = a[0].max(b[0]);
    let y0 = a[1].max(b[1]);
    let x1 = (a[0] + a[2]).min(b[0] + b[2]);
    let y1 = (a[1] + a[3]).min(b[1] + b[3]);
    (x1 - x0).max(0.0) * (y1 - y0).max(0.0)
}

fn replace_focused_input_via_keyboard(rt: &mut Runtime<UiState>, value: &str, t0: f64) {
    rt.key(KeyEvent {
        key: Key::Command('a'),
        mods: Mods::default(),
    });
    rt.frame(t0);
    rt.key(KeyEvent {
        key: Key::Text(value.into()),
        mods: Mods::default(),
    });
    rt.frame(t0 + 0.01);
}

#[test]
fn settings_port_validation_960x640_non_overlapping_and_direct_recovery() {
    for (theme, dark) in [
        (ThemePreference::Dark, true),
        (ThemePreference::Light, false),
    ] {
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
        let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(32);
        let bridge = UiBridge {
            command_tx: cmd_tx,
            event_rx: ev_rx,
            on_waker_ready: None,
            on_ready: None,
            on_quit: None,
        };

        let mut app = AppState::demo_fixture(theme, false);
        app.page = Page::Settings;
        let mut rt = Runtime::new(
            UiState::new(app, Some(bridge)),
            shell::view,
            (960.0, 640.0),
            Env::new(dark, 2.0),
        );
        rt.on_key = Some(on_key);
        rt.frame(0.0);

        // Scroll Network section so `set-port-in` sits in the lower-right area of the 960x640 viewport.
        rt.wheel(640.0, 400.0, -340.0);
        rt.frame(0.02);

        let (initial_port_rect, _) = rt
            .presented("set-port-in")
            .expect("set-port-in rendered at 960x640");
        assert!(
            initial_port_rect[0] >= SIDEBAR_WIDTH
                && initial_port_rect[0] + initial_port_rect[2] <= 960.0
                && initial_port_rect[1] >= 52.0
                && initial_port_rect[1] + initial_port_rect[3] <= 640.0,
            "set-port-in must be visible inside 960x640 content viewport: {initial_port_rect:?}"
        );

        // 1. Out-of-range (<1024 and >65535) and non-numeric submissions must show inline error
        //    with zero overlap against `set-port-in` and zero floating `toast-card`.
        let invalid_cases = [
            ("80", "超出范围", 0.05),
            ("70000", "超出范围", 0.15),
            ("abc", "格式不正确", 0.25),
        ];
        for (raw, expected_substr, t) in invalid_cases {
            click_key(&mut rt, "set-port-in", t);
            replace_focused_input_via_keyboard(&mut rt, raw, t + 0.02);
            rt.key(KeyEvent {
                key: Key::Enter,
                mods: Mods::default(),
            });
            rt.frame(t + 0.04);

            assert_eq!(
                rt.state.port_edit.text,
                Port::DEFAULT_MIXED.to_string(),
                "invalid port '{raw}' must revert to active mixed port"
            );
            assert!(
                cmd_rx.try_recv().is_err(),
                "invalid port '{raw}' must not dispatch SetMixedPort"
            );
            assert!(
                rt.find("toast-card").is_none(),
                "invalid port '{raw}' must not spawn a floating toast-card"
            );
            let err_texts = texts_under_key(&rt, "set-port-error");
            assert!(
                err_texts.iter().any(|s| s.contains(expected_substr)),
                "expected '{expected_substr}' in set-port-error for '{raw}', got {err_texts:?}"
            );

            let (port_rect, _) = rt
                .presented("set-port-in")
                .expect("set-port-in presented after invalid submit");
            let (err_rect, _) = rt
                .presented("set-port-error")
                .expect("set-port-error presented after invalid submit");
            assert_eq!(
                rect_intersection_area(port_rect, err_rect),
                0.0,
                "set-port-error ({err_rect:?}) must have zero intersection with set-port-in ({port_rect:?})"
            );
            assert!(
                err_rect[0] >= SIDEBAR_WIDTH
                    && err_rect[0] + err_rect[2] <= 960.0
                    && err_rect[1] >= 52.0
                    && err_rect[1] + err_rect[3] <= 640.0,
                "set-port-error must remain visible inside 960x640 content viewport: {err_rect:?}"
            );
        }

        // 2. Without closing any overlay, user directly clicks `set-port-in`, types a valid port,
        //    clears the inline error on edit, and submits cleanly.
        click_key(&mut rt, "set-port-in", 0.35);
        replace_focused_input_via_keyboard(&mut rt, "18080", 0.37);
        assert!(
            rt.find("set-port-error").is_none(),
            "typing a new port must clear inline set-port-error immediately"
        );
        rt.key(KeyEvent {
            key: Key::Enter,
            mods: Mods::default(),
        });
        rt.frame(0.40);
        assert_eq!(
            cmd_rx.try_recv().expect("SetMixedPort dispatched"),
            UiCommand::SetMixedPort(Port::try_new(18080).expect("valid port"))
        );
        assert!(rt.find("set-port-error").is_none());
        assert_eq!(rt.state.port_edit.text, "18080");

        // 3. Even when a persistent backend Error Toast is visible at 960x640 (e.g. port bind
        //    failure), bottom-center placement keeps `toast-card` strictly clear of `set-port-in`,
        //    toolbar, and macOS traffic lights, and `set-port-in` stays directly clickable.
        ev_tx
            .send(BackendEvent::Toast(ToastNotice::new(
                ToastLevel::Error,
                "修改代理端口失败（已回滚）",
                Some("端口 18080 已被其他进程占用".into()),
                None,
            )))
            .expect("send backend error toast");
        rt.update(|s, _| {
            assert!(s.drain_backend_events());
        });
        rt.frame(0.45);

        let (toast_rect, _) = rt
            .presented("toast-card")
            .expect("backend error toast-card rendered");
        let (port_rect, _) = rt
            .presented("set-port-in")
            .expect("set-port-in still presented with toast visible");
        assert_eq!(
            rect_intersection_area(toast_rect, port_rect),
            0.0,
            "bottom-center toast-card ({toast_rect:?}) must not overlap set-port-in ({port_rect:?})"
        );
        assert!(
            toast_rect[0] >= SIDEBAR_WIDTH
                && toast_rect[0] + toast_rect[2] <= 960.0
                && toast_rect[1] >= 52.0
                && toast_rect[1] + toast_rect[3] <= 640.0,
            "toast-card must stay inside main content bounds clear of traffic lights and toolbar: {toast_rect:?}"
        );

        // User can edit and re-submit `set-port-in` directly without closing `toast-card`.
        click_key(&mut rt, "set-port-in", 0.50);
        replace_focused_input_via_keyboard(&mut rt, "18090", 0.52);
        rt.key(KeyEvent {
            key: Key::Enter,
            mods: Mods::default(),
        });
        rt.frame(0.55);
        assert_eq!(
            cmd_rx
                .try_recv()
                .expect("SetMixedPort dispatched with toast still open"),
            UiCommand::SetMixedPort(Port::try_new(18090).expect("valid port"))
        );

        // 4. Takeover confirmation card still takes precedence over toast at bottom-right and
        //    stays clear of macOS traffic lights.
        ev_tx
            .send(BackendEvent::SystemProxyTakeoverRequired(
                SystemProxyTakeoverPrompt {
                    endpoint: "127.0.0.1:7890".into(),
                    our_port: 7890,
                    kind: SystemProxyConflictKind::ActiveLocalProxy,
                },
            ))
            .expect("send takeover prompt");
        rt.update(|s, _| {
            assert!(s.drain_backend_events());
        });
        rt.frame(0.60);
        assert!(rt.find("toast-card").is_none());
        let (takeover_rect, _) = rt
            .presented("sysproxy-takeover-card")
            .expect("sysproxy-takeover-card takes precedence over toast");
        assert!(
            takeover_rect[0] >= SIDEBAR_WIDTH
                && takeover_rect[0] + takeover_rect[2] <= 960.0
                && takeover_rect[1] >= 52.0
                && takeover_rect[1] + takeover_rect[3] <= 640.0,
            "sysproxy-takeover-card must fit within 960x640 main canvas: {takeover_rect:?}"
        );
    }
}

#[test]
fn settings_add_subscription_empty_shows_inline_error_and_clears_on_edit() {
    let (mut rt, cmd_rx) = make_runtime(Page::Settings);

    click_key(&mut rt, "sub-add-btn", 0.05);
    assert!(rt.find("sub-add-form").is_some());
    assert!(rt.find("sub-add-error").is_none());

    click_key(&mut rt, "sub-save", 0.10);
    assert!(rt.find("sub-add-error").is_some());
    assert!(
        rt.find("toast-card").is_none(),
        "empty subscription validation must stay inline"
    );
    assert!(cmd_rx.try_recv().is_err());

    let (input_rect, _) = rt.presented("sub-url-in").expect("sub-url-in presented");
    let (err_rect, _) = rt
        .presented("sub-add-error")
        .expect("sub-add-error presented");
    assert_eq!(
        rect_intersection_area(input_rect, err_rect),
        0.0,
        "sub-add-error ({err_rect:?}) must not overlap sub-url-in ({input_rect:?})"
    );

    click_key(&mut rt, "sub-url-in", 0.15);
    rt.key(KeyEvent {
        key: Key::Text("https://example.com/sub.yaml".into()),
        mods: Mods::default(),
    });
    rt.frame(0.17);
    assert!(rt.find("sub-add-error").is_none());

    click_key(&mut rt, "sub-cancel", 0.20);
    assert!(rt.find("sub-add-form").is_none());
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
        s.conn_search_edit.replace_text("chatgpt");
        s.app.conn_search = "chatgpt".into();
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
        s.conn_search_edit.replace_text("   ");
        s.app.conn_search = "   ".into();
    });
    rt.frame(0.02);
    assert!(rt.find("cx-filtered-count").is_none());
    assert!(rt.find("conn-empty-state").is_none());
    assert!(rt.find("conn-c2").is_some());

    rt.update(|s, _| {
        s.conn_search_edit.replace_text("no-such-domain");
        s.app.conn_search = "no-such-domain".into();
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
    assert_eq!(rt.state.app.conn_filter, ConnectionFilter::All);
    assert!(rt.state.app.conn_search.is_empty());
    assert!(rt.state.conn_search_edit.text.is_empty());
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
    assert_eq!(rt.state.app.conn_filter, ConnectionFilter::Direct);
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
        s.conn_search_edit.replace_text("chatgpt");
        s.app.conn_search = "chatgpt".into();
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
    assert_eq!(rt.state.app.conn_filter, ConnectionFilter::All);
    assert!(rt.state.app.conn_search.is_empty());
    assert!(rt.state.conn_search_edit.text.is_empty());
    assert!(rt.find("conn-empty-state").is_none());
    assert!(rt.find("cx-filtered-count").is_none());
    assert!(rt.find("conn-c2").is_some());

    // Long full-width CJK search query + segment filter truncates with ellipsis and keeps
    // every child inside conn-table-card bounds at 960x640.
    let long_query = "测".repeat(50);
    let mut narrow_app = AppState::demo_fixture(ThemePreference::Dark, false);
    narrow_app.page = Page::Connections;
    narrow_app.conn_filter = ConnectionFilter::Direct;
    narrow_app.conn_search = long_query.clone();
    let mut narrow_state = UiState::new(narrow_app, None);
    narrow_state.conn_search_edit.replace_text(long_query);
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
        s.rule_search_edit.replace_text("bilibili");
        s.app.rule_search = "bilibili".into();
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
    assert!(rt.state.app.rule_policy_filter.is_none());
    assert!(rt.state.app.rule_search.is_empty());
    assert!(rt.state.rule_search_edit.text.is_empty());
    assert!(rt.find("rule-empty-state").is_none());
    assert!(rt.find("rule-count-summary").is_none());
    assert!(rt.find("rule-0").is_some());
}

#[test]
fn logs_empty_vs_filtered_no_match_and_clear_filter() {
    let mut empty_app = AppState::default();
    empty_app.page = Page::Logs;
    let mut empty_rt = Runtime::new(
        UiState::new(empty_app, None),
        shell::view,
        (960.0, 640.0),
        Env::new(true, 2.0),
    );
    empty_rt.frame(0.0);
    assert_eq!(
        texts_under_key(&empty_rt, "log-count-summary"),
        vec!["显示 0 条 · 最新在上"]
    );
    assert!(empty_rt.find("log-empty-state").is_some());
    assert!(empty_rt.find("log-clear-filter").is_none());
    assert_eq!(
        texts_under_key(&empty_rt, "log-empty-state"),
        vec!["暂无日志输出"]
    );

    let (mut rt, _cmd_rx) = make_runtime(Page::Logs);
    let total = rt.state.app.logs.len();
    assert!(total > 0);
    let default_info_count = rt
        .state
        .app
        .logs
        .iter()
        .filter(|e| e.level >= LogLevel::Info)
        .count();
    assert_eq!(
        texts_under_key(&rt, "log-count-summary"),
        vec![format!("匹配 {default_info_count} / {total} 条 · 最新在上")]
    );

    click_key(&mut rt, "lv-all", 0.02);
    assert_eq!(
        texts_under_key(&rt, "log-count-summary"),
        vec![format!("显示 {total} 条 · 最新在上")]
    );

    rt.update(|s, _| {
        s.log_search_edit.replace_text("no-such-log");
        s.app.log_search = "no-such-log".into();
    });
    rt.frame(0.05);
    assert_eq!(
        texts_under_key(&rt, "log-count-summary"),
        vec![format!("匹配 0 / {total} 条 · 最新在上")]
    );
    let search_texts = texts_under_key(&rt, "log-empty-state");
    assert!(!search_texts.iter().any(|t| t == "暂无日志输出"));
    assert!(
        search_texts
            .iter()
            .any(|t| t == "没有符合 「no-such-log」 的日志"),
        "expected log search no-match headline, got: {search_texts:?}"
    );

    click_key(&mut rt, "log-clear-filter", 0.10);
    assert!(rt.state.app.log_level_filter.is_none());
    assert!(rt.state.app.log_search.is_empty());
    assert!(rt.state.log_search_edit.text.is_empty());
    assert!(rt.find("log-empty-state").is_none());
    assert!(rt.find("log-1").is_some());
    assert_eq!(
        texts_under_key(&rt, "log-count-summary"),
        vec![format!("显示 {total} 条 · 最新在上")]
    );

    rt.update(|s, _| {
        s.app.logs.retain(|entry| entry.level == LogLevel::Info);
    });
    rt.frame(0.15);
    let info_total = rt.state.app.logs.len();
    assert!(info_total > 0);

    click_key(&mut rt, "lv-err", 0.20);
    assert_eq!(
        texts_under_key(&rt, "log-count-summary"),
        vec![format!("匹配 0 / {info_total} 条 · 最新在上")]
    );
    let level_texts = texts_under_key(&rt, "log-empty-state");
    assert!(!level_texts.iter().any(|t| t == "暂无日志输出"));
    assert!(
        level_texts.iter().any(|t| t == "没有符合 错误 的日志"),
        "expected level no-match headline, got: {level_texts:?}"
    );
    assert!(
        level_texts
            .iter()
            .any(|t| t == &format!("当前共有 {info_total} 条日志")),
        "expected info total subtitle, got: {level_texts:?}"
    );

    click_key(&mut rt, "log-clear-filter", 0.25);
    assert!(rt.state.app.log_level_filter.is_none());
    assert!(rt.find("log-empty-state").is_none());
    assert_eq!(
        texts_under_key(&rt, "log-count-summary"),
        vec![format!("显示 {info_total} 条 · 最新在上")]
    );
}

#[test]
fn settings_local_file_subscription_shows_refresh_only_when_source_linked_and_dispatches_reload() {
    let (mut rt, cmd_rx) = make_runtime(Page::Settings);

    // 1. Active local file WITH linked external source -> renders `sub-ref-<id>` and dispatches RefreshSubscription.
    rt.update(|s, _| {
        s.app.settings.active_subscription_id = Some("local-linked".into());
        s.app.settings.subscriptions = vec![
            SubscriptionMeta {
                id: "local-linked".into(),
                name: "公司本地配置".into(),
                kind: SubscriptionKind::LocalFile,
                source_label: "office-proxy.yaml".into(),
                has_local_source: true,
                node_count: 3,
                used_bytes: None,
                total_bytes: None,
                expire_date: None,
                updated_label: Some("刚刚同步".into()),
                updated_at_unix: None,
                userinfo_synced_at_unix: None,
                usage_sync_error: None,
                display_number: None,
            },
            SubscriptionMeta {
                id: "local-snapshot".into(),
                name: "剪贴板节点".into(),
                kind: SubscriptionKind::LocalFile,
                source_label: "2 个导入节点".into(),
                has_local_source: false,
                node_count: 2,
                used_bytes: None,
                total_bytes: None,
                expire_date: None,
                updated_label: Some("本地导入".into()),
                updated_at_unix: None,
                userinfo_synced_at_unix: None,
                usage_sync_error: None,
                display_number: None,
            },
        ];
    });
    rt.frame(0.05);

    assert!(
        rt.find("sub-ref-local-linked").is_some(),
        "active linked local profile must render refresh button"
    );
    assert!(
        rt.find("sub-use-local-snapshot").is_some(),
        "inactive snapshot profile must render use button"
    );
    click_key(&mut rt, "sub-ref-local-linked", 0.10);
    assert_eq!(
        cmd_rx
            .try_recv()
            .expect("RefreshSubscription dispatched for linked local profile"),
        UiCommand::RefreshSubscription("local-linked".into())
    );

    // 2. Active local profile WITHOUT linked external source -> must NOT render `sub-ref-<id>`.
    rt.update(|s, _| {
        s.app.settings.active_subscription_id = Some("local-snapshot".into());
    });
    rt.frame(0.15);
    assert!(
        rt.find("sub-ref-local-snapshot").is_none(),
        "active local snapshot without external source must not render refresh button"
    );
    assert!(
        rt.find("sub-use-local-linked").is_some(),
        "inactive linked local profile must render use button"
    );

    rt.wheel(640.0, 400.0, -900.0);
    rt.frame(0.20);
    click_key(&mut rt, "set-reload-cfg", 0.25);
    assert_eq!(
        cmd_rx.try_recv().expect("ReloadConfig dispatched"),
        UiCommand::ReloadConfig
    );

    let mut app_small = AppState::demo_fixture(ThemePreference::Dark, false);
    app_small.page = Page::Settings;
    app_small.settings.active_subscription_id = Some("local-linked".into());
    app_small.settings.subscriptions = vec![SubscriptionMeta {
        id: "local-linked".into(),
        name: "公司本地配置".into(),
        kind: SubscriptionKind::LocalFile,
        source_label: "office-proxy.yaml".into(),
        has_local_source: true,
        node_count: 3,
        used_bytes: None,
        total_bytes: None,
        expire_date: None,
        updated_label: Some("刚刚同步".into()),
        updated_at_unix: None,
        userinfo_synced_at_unix: None,
        usage_sync_error: None,
        display_number: None,
    }];
    let mut rt_small = Runtime::new(
        UiState::new(app_small, None),
        shell::view,
        (960.0, 640.0),
        Env::new(true, 2.0),
    );
    rt_small.frame(0.0);
    let ([rx, _, rw, _], _) = rt_small
        .presented("sub-row-local-linked")
        .expect("sub-row-local-linked rendered at 960x640");
    assert!(
        rx + rw <= 960.5,
        "local subscription row overflows 960pt viewport: x={rx}, w={rw}"
    );
    assert!(
        rt_small.find("sub-ref-local-linked").is_some(),
        "sub-ref-local-linked must stay visible at 960x640"
    );
}

fn assert_card_bounds_invariant(
    rt: &Runtime<UiState>,
    card_key: &str,
    label: &str,
) -> ([f32; 4], [f32; 4]) {
    let elements = rt.elements();
    let outer_idx = elements
        .iter()
        .position(|e| !e.exiting && e.key.as_deref() == Some(card_key))
        .unwrap_or_else(|| panic!("{label}: missing card outer key '{card_key}'"));
    let [ox, oy, ow, oh] = elements[outer_idx].rect;
    assert!(
        ow > 2.0 && oh > 2.0,
        "{label}: card '{card_key}' outer collapsed to [{ox}, {oy}, {ow}, {oh}]"
    );

    let direct_children: Vec<usize> = elements
        .iter()
        .enumerate()
        .filter(|(_, e)| !e.exiting && e.parent == Some(outer_idx))
        .map(|(i, _)| i)
        .collect();
    assert_eq!(
        direct_children.len(),
        1,
        "{label}: card '{card_key}' must have exactly 1 inner clip container, got {}",
        direct_children.len()
    );
    let inner_idx = direct_children[0];
    let [ix, iy, iw, ih] = elements[inner_idx].rect;

    assert!(
        (ix - (ox + 1.0)).abs() <= 0.5 && (iy - (oy + 1.0)).abs() <= 0.5,
        "{label}: card '{card_key}' inner origin [{ix}, {iy}] must sit 1pt inside outer [{ox}, {oy}]"
    );
    assert!(
        (iw - (ow - 2.0)).abs() <= 0.5 && (ih - (oh - 2.0)).abs() <= 0.5,
        "{label}: card '{card_key}' inner size [{iw}, {ih}] must match outer [{ow}, {oh}] minus 1pt border on all sides"
    );

    let inner_children: Vec<&rune::ElementInfo> = elements
        .iter()
        .filter(|e| !e.exiting && e.parent == Some(inner_idx))
        .collect();
    assert!(
        !inner_children.is_empty(),
        "{label}: card '{card_key}' inner container should contain rendered children"
    );

    let mut max_child_bottom = iy;
    for child in &inner_children {
        let [cx, cy, cw, ch] = child.rect;
        assert!(
            cx >= ix - 0.5 && cy >= iy - 0.5,
            "{label}: card '{card_key}' child {:?} origin [{cx}, {cy}] overflows inner top-left [{ix}, {iy}]",
            child.path
        );
        assert!(
            cx + cw <= ix + iw + 0.5 && cy + ch <= iy + ih + 0.5,
            "{label}: card '{card_key}' child {:?} bounds [{cx}, {cy}, {cw}, {ch}] overflow inner [{ix}, {iy}, {iw}, {ih}] (outer [{ox}, {oy}, {ow}, {oh}])",
            child.path
        );
        max_child_bottom = max_child_bottom.max(cy + ch);
    }

    assert!(
        oh >= (max_child_bottom - iy) + 2.0 - 0.5,
        "{label}: card '{card_key}' outer height ({oh}) collapsed below inner content extent ({})",
        max_child_bottom - iy
    );

    ([ox, oy, ow, oh], [ix, iy, iw, ih])
}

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
    preview.set_proxy_mode(OutboundMode::Global);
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
        s.app.proxy_search = "旧搜索".into();
        s.proxy_search_edit.replace_text("旧搜索");
        s.app.proxy_region = meowoo_model::RegionFilter::Region(meowoo_model::RegionCode::Us);
        s.go_to_proxy_group(None);
    });
    for i in 1..=30 {
        rt.frame(f64::from(i) / 60.0);
    }
    assert_eq!(rt.state.app.page, Page::Proxies);
    assert_eq!(rt.state.app.selected_group.as_deref(), Some("GLOBAL"));
    assert!(rt.state.proxy_search_edit.text.is_empty());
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
    assert_eq!(rt.state.app.selected_group.as_deref(), Some("GLOBAL"));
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
    assert_eq!(rt.state.app.selected_group.as_deref(), Some("OpenAI"));
    click_key(&mut rt, "grp-GLOBAL", 0.8);
    assert_eq!(rt.state.app.selected_group.as_deref(), Some("GLOBAL"));
    rt.update(|s, _| {
        s.app.set_proxy_mode(OutboundMode::Rule);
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
    app.selected_group = Some(group.clone());
    let mut rt = Runtime::new(
        UiState::new(app, None),
        shell::view,
        (960.0, 640.0),
        Env::new(false, 2.0),
    );
    for i in 0..=60 {
        rt.frame(f64::from(i) / 60.0);
    }
    let node_key = format!("node-{group}-{name}");
    let height = |rt: &Runtime<UiState>, key: &str| rt.presented(key).unwrap().0[3];
    let title_h = height(&rt, "px-group-title");
    let node_h = height(&rt, &node_key);
    for expanded in [false, true] {
        assert_eq!(rt.state.proxy_names_expanded, expanded);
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
    let selected_before = rt.state.app.selected_group.clone();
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
    let drag = rt.state.group_drag.expect("drag in progress");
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
        rt.state.app.selected_group, selected_before,
        "a drag must not select the dragged group"
    );
    assert!(rt.state.group_drag.is_none());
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
        rt.state.app.selected_group.as_deref(),
        Some(expected[1].as_str())
    );
    assert!(rt.state.group_drag.is_none());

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
        assert!(rt.state.group_drag.is_some_and(|d| d.dragging));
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
    assert!(rt.state.group_drag.is_none());
    assert!(!rt.state.group_drop_swallows_press);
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
    assert!(rt.state.group_drag.is_none());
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
        app.selected_group = Some("策略组-00".into());

        let mut rt = Runtime::new(
            UiState::new(app, None),
            shell::view,
            (960.0, 640.0),
            Env::new(true, 2.0),
        );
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
fn every_page_has_dark_and_light_scenes() {
    let names: std::collections::BTreeSet<&str> =
        crate::SCENES.iter().map(|(name, _)| *name).collect();
    for page in Page::ALL {
        let dark_scene = page.scene_name();
        let light_scene = format!("{dark_scene}-light");
        assert!(
            names.contains(dark_scene),
            "Page::{page:?} is missing dark scene `{dark_scene}` in crates/meowoo-ui/src/lib.rs::SCENES"
        );
        assert!(
            names.contains(light_scene.as_str()),
            "Page::{page:?} is missing light scene `{light_scene}` in crates/meowoo-ui/src/lib.rs::SCENES"
        );
    }
}

#[test]
fn all_pages_cards_hold_bounds_and_stretch_invariants_at_960x640() {
    let size = (960.0, 640.0);
    let max_right = size.0 - 24.0 + 0.5;
    let max_bottom = size.1 - 24.0 + 0.5;

    for theme in [ThemePreference::Dark, ThemePreference::Light] {
        let dark = theme == ThemePreference::Dark;

        for page in Page::ALL {
            match page {
                Page::Overview => {
                    for empty_connections in [false, true] {
                        let label = format!("overview-{theme:?}-emptyconn-{empty_connections}");
                        let mut app = AppState::demo_fixture(theme, false);
                        app.page = Page::Overview;
                        if empty_connections {
                            app.connections.connections.clear();
                            app.stats.split_by_range.clear();
                        }
                        let mut rt = Runtime::new(
                            UiState::new(app, None),
                            shell::view,
                            size,
                            Env::new(dark, 2.0),
                        );
                        rt.frame(0.0);

                        let (traffic, _) =
                            assert_card_bounds_invariant(&rt, "ov-traffic-card", &label);
                        let (exit, _) = assert_card_bounds_invariant(&rt, "ov-exit-card", &label);
                        let (usage, _) = assert_card_bounds_invariant(&rt, "ov-usage-card", &label);
                        let (hosts, _) =
                            assert_card_bounds_invariant(&rt, "ov-top-hosts-card", &label);
                        let (hits, _) =
                            assert_card_bounds_invariant(&rt, "ov-rule-hits-card", &label);
                        for (k, r) in [
                            ("ov-traffic-card", traffic),
                            ("ov-exit-card", exit),
                            ("ov-usage-card", usage),
                            ("ov-top-hosts-card", hosts),
                            ("ov-rule-hits-card", hits),
                        ] {
                            assert!(
                                r[0] + r[2] <= max_right,
                                "{label}: {k} right ({}) exceeds 960pt content margin ({max_right})",
                                r[0] + r[2]
                            );
                        }
                        assert!(
                            (exit[3] - usage[3]).abs() <= 0.5,
                            "{label}: overview Row 2 cards must remain equal height (exit={}, usage={})",
                            exit[3],
                            usage[3]
                        );
                        assert!(
                            (hosts[3] - hits[3]).abs() <= 0.5,
                            "{label}: overview Row 3 cards must remain equal height (hosts={}, hits={})",
                            hosts[3],
                            hits[3]
                        );
                    }
                }
                Page::Proxies => {
                    let label = format!("proxies-{theme:?}-960x640");
                    let mut app = AppState::demo_fixture(theme, false);
                    app.page = Page::Proxies;
                    let mut rt = Runtime::new(
                        UiState::new(app, None),
                        shell::view,
                        size,
                        Env::new(dark, 2.0),
                    );
                    rt.frame(0.0);
                    let (groups, _) = assert_card_bounds_invariant(&rt, "px-groups-card", &label);
                    assert!(groups[0] + groups[2] <= max_right);
                }
                Page::Connections => {
                    let label = format!("connections-{theme:?}-960x640");
                    let mut app = AppState::demo_fixture(theme, false);
                    app.page = Page::Connections;
                    let sample = app.connections.connections[0].clone();
                    for i in 0..35 {
                        let mut c = sample.clone();
                        c.id = format!("extra-{i}");
                        app.connections.connections.push(c);
                    }
                    let mut rt = Runtime::new(
                        UiState::new(app, None),
                        shell::view,
                        size,
                        Env::new(dark, 2.0),
                    );
                    rt.frame(0.0);
                    let (table, inner) =
                        assert_card_bounds_invariant(&rt, "conn-table-card", &label);
                    assert!(table[0] + table[2] <= max_right);
                    assert!(
                        table[1] + table[3] <= max_bottom,
                        "{label}: conn-table-card bottom ({}) must stay bounded inside 640pt window",
                        table[1] + table[3]
                    );
                    let ([sx, sy, sw, sh], _) = rt
                        .presented("conn-list-scroll")
                        .expect("conn-list-scroll presented");
                    assert!(sh > 150.0, "{label}: conn-list-scroll collapsed to {sh}");
                    assert!(
                        ((sy + sh) - (inner[1] + inner[3])).abs() <= 0.5,
                        "{label}: conn-list-scroll bottom ({}) must align with inner bottom ({})",
                        sy + sh,
                        inner[1] + inner[3]
                    );
                    let first_before = rt.presented("conn-c1").expect("conn-c1 before scroll").0[1];
                    rt.wheel(sx + sw * 0.5, sy + sh * 0.5, -240.0);
                    rt.frame(0.05);
                    let first_after = rt.presented("conn-c1").expect("conn-c1 after scroll").0[1];
                    assert!(
                        first_after < first_before - 10.0,
                        "{label}: conn-list-scroll failed to scroll (before={first_before}, after={first_after})"
                    );
                }
                Page::Stats => {
                    let split_label = format!("stats-split-{theme:?}-960x640");
                    let mut app = AppState::demo_fixture(theme, false);
                    app.page = Page::Stats;
                    app.stats.tab = StatsTab::Split;
                    let mut rt = Runtime::new(
                        UiState::new(app, None),
                        shell::view,
                        size,
                        Env::new(dark, 2.0),
                    );
                    rt.frame(0.0);

                    let kpi_keys = [
                        "stats-kpi-total",
                        "stats-kpi-proxy",
                        "stats-kpi-direct",
                        "stats-kpi-unclassified",
                    ];
                    let mut first_kpi_h: Option<f32> = None;
                    for key in kpi_keys {
                        let (rect, _) = assert_card_bounds_invariant(&rt, key, &split_label);
                        assert!(
                            rect[0] + rect[2] <= max_right,
                            "{split_label}: {key} right ({}) exceeds 960pt content margin ({max_right})",
                            rect[0] + rect[2]
                        );
                        if let Some(h0) = first_kpi_h {
                            assert!(
                                (rect[3] - h0).abs() <= 0.5,
                                "{split_label}: KPI card '{key}' height ({}) != {h0}",
                                rect[3]
                            );
                        } else {
                            first_kpi_h = Some(rect[3]);
                        }
                    }
                    let (bar, _) =
                        assert_card_bounds_invariant(&rt, "stats-split-bar-card", &split_label);
                    let (donut, _) =
                        assert_card_bounds_invariant(&rt, "stats-split-donut-card", &split_label);
                    let (rank, _) =
                        assert_card_bounds_invariant(&rt, "stats-split-rank-card", &split_label);
                    for (k, r) in [
                        ("stats-split-bar-card", bar),
                        ("stats-split-donut-card", donut),
                        ("stats-split-rank-card", rank),
                    ] {
                        assert!(
                            r[0] + r[2] <= max_right,
                            "{split_label}: {k} right ({}) exceeds 960pt content margin ({max_right})",
                            r[0] + r[2]
                        );
                    }
                    assert!(
                        (bar[3] - donut[3]).abs() <= 0.5,
                        "{split_label}: stats charts row cards must remain equal height (bar={}, donut={})",
                        bar[3],
                        donut[3]
                    );

                    let usage_label = format!("stats-usage-{theme:?}-960x640");
                    let mut usage_app = AppState::demo_fixture(theme, false);
                    usage_app.page = Page::Stats;
                    usage_app.stats.tab = StatsTab::Usage;
                    let mut usage_rt = Runtime::new(
                        UiState::new(usage_app, None),
                        shell::view,
                        size,
                        Env::new(dark, 2.0),
                    );
                    usage_rt.frame(0.0);
                    for key in [
                        "stats-usage-hero-card",
                        "stats-usage-curve-card",
                        "stats-usage-breakdown-card",
                    ] {
                        let (rect, _) = assert_card_bounds_invariant(&usage_rt, key, &usage_label);
                        assert!(
                            rect[0] + rect[2] <= max_right,
                            "{usage_label}: {key} right ({}) exceeds 960pt content margin ({max_right})",
                            rect[0] + rect[2]
                        );
                    }
                }
                Page::Rules => {
                    let label = format!("rules-{theme:?}-960x640");
                    let mut app = AppState::demo_fixture(theme, false);
                    app.page = Page::Rules;
                    app.add_rule_open = true;
                    let prov_keys: Vec<String> = app
                        .rule_providers
                        .providers
                        .keys()
                        .map(|name| format!("rp-card-{name}"))
                        .collect();
                    let mut rt = Runtime::new(
                        UiState::new(app, None),
                        shell::view,
                        size,
                        Env::new(dark, 2.0),
                    );
                    rt.frame(0.0);

                    let mut first_prov_h: Option<f32> = None;
                    for key in &prov_keys {
                        let (rect, _) = assert_card_bounds_invariant(&rt, key, &label);
                        assert!(rect[0] + rect[2] <= max_right);
                        if let Some(h0) = first_prov_h {
                            assert!(
                                (rect[3] - h0).abs() <= 0.5,
                                "{label}: rule provider card '{key}' height ({}) != {h0}",
                                rect[3]
                            );
                        } else {
                            first_prov_h = Some(rect[3]);
                        }
                    }
                    let (form, _) = assert_card_bounds_invariant(&rt, "rule-add-form", &label);
                    assert!(form[0] + form[2] <= max_right);

                    let (table, inner) =
                        assert_card_bounds_invariant(&rt, "rule-table-card", &label);
                    assert!(table[0] + table[2] <= max_right);
                    assert!(table[1] + table[3] <= max_bottom);
                    let ([_, sy, _, sh], _) = rt
                        .presented("rule-list-scroll")
                        .expect("rule-list-scroll presented");
                    assert!(sh > 100.0, "{label}: rule-list-scroll collapsed to {sh}");
                    assert!(((sy + sh) - (inner[1] + inner[3])).abs() <= 0.5);
                }
                Page::Dns => {
                    let label = format!("dns-{theme:?}-960x640");
                    let mut app = AppState::demo_fixture(theme, false);
                    app.page = Page::Dns;
                    let mut rt = Runtime::new(
                        UiState::new(app, None),
                        shell::view,
                        size,
                        Env::new(dark, 2.0),
                    );
                    rt.frame(0.0);
                    let (query, _) = assert_card_bounds_invariant(&rt, "dns-query-card", &label);
                    let (cache, _) = assert_card_bounds_invariant(&rt, "dns-cache-card", &label);
                    let (table, _) = assert_card_bounds_invariant(&rt, "dns-table-card", &label);
                    for rect in [query, cache, table] {
                        assert!(rect[0] + rect[2] <= max_right);
                    }
                    assert!(
                        (query[3] - cache[3]).abs() <= 0.5,
                        "{label}: dns top cards must stay equal height (query={}, cache={})",
                        query[3],
                        cache[3]
                    );
                }
                Page::Logs => {
                    let label = format!("logs-{theme:?}-960x640");
                    let mut app = AppState::demo_fixture(theme, false);
                    app.page = Page::Logs;
                    let mut rt = Runtime::new(
                        UiState::new(app, None),
                        shell::view,
                        size,
                        Env::new(dark, 2.0),
                    );
                    rt.frame(0.0);
                    let (table, inner) =
                        assert_card_bounds_invariant(&rt, "log-table-card", &label);
                    assert!(table[0] + table[2] <= max_right);
                    assert!(table[1] + table[3] <= max_bottom);
                    let ([_, sy, _, sh], _) = rt
                        .presented("log-list-scroll")
                        .expect("log-list-scroll presented");
                    assert!(sh > 150.0 && ((sy + sh) - (inner[1] + inner[3])).abs() <= 0.5);
                }
                Page::Settings => {
                    let label = format!("settings-{theme:?}-960x640");
                    let mut app = AppState::demo_fixture(theme, false);
                    app.page = Page::Settings;
                    app.add_sub_open = true;
                    app.core_status = CoreStatus::GaveUp {
                        reason: "mock crash limit reached".into(),
                    };
                    let mut rt = Runtime::new(
                        UiState::new(app, None),
                        shell::view,
                        size,
                        Env::new(dark, 2.0),
                    );
                    rt.frame(0.0);
                    assert!(
                        rt.find("set-core-card").is_none(),
                        "{label}: set-core-card must remain merged into set-app-update-card"
                    );
                    for key in [
                        "set-appearance-card",
                        "set-subscriptions-card",
                        "set-network-card",
                        "set-dns-card",
                        "set-app-update-card",
                        "set-general-card",
                        "set-core-gaveup-card",
                    ] {
                        let (rect, _) = assert_card_bounds_invariant(&rt, key, &label);
                        assert!(
                            rect[0] + rect[2] <= max_right,
                            "{label}: {key} right ({}) exceeds 960pt content margin ({max_right})",
                            rect[0] + rect[2]
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn toast_long_title_wraps_inside_card_at_960x640() {
    let mut app = AppState::demo_fixture(ThemePreference::Light, false);
    app.page = Page::Overview;
    // The pre-fix port-fallback toast: one long title, no summary.
    app.toast = Some(ToastNotice::new(
        ToastLevel::Info,
        "本地监听端口 7890 已被其他程序占用，Meowoo 本次临时使用端口 17890",
        None,
        None,
    ));
    let mut rt = Runtime::new(
        UiState::new(app, None),
        shell::view,
        (960.0, 640.0),
        Env::new(false, 2.0),
    );
    for i in 0..=30 {
        rt.frame(f64::from(i) / 60.0);
    }
    let ([cx, cy, cw, ch], _) = rt.presented("toast-card").expect("toast card");
    let ([tx, ty, tw, th], _) = rt.presented("toast-title").expect("toast title");
    assert!(
        tx >= cx && ty >= cy && tx + tw <= cx + cw - 13.0 && ty + th <= cy + ch - 13.0,
        "toast title [{tx}, {ty}, {tw}, {th}] must stay inside toast-card [{cx}, {cy}, {cw}, {ch}]"
    );
    assert!(th > 20.0, "long title must wrap onto a second line, h={th}");
}

#[test]
fn toast_card_hides_raw_diagnostic_until_expanded_copies_and_allows_retry() {
    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(32);
    let bridge = UiBridge {
        command_tx: cmd_tx,
        event_rx: ev_rx,
        on_waker_ready: None,
        on_ready: None,
        on_quit: None,
    };
    let mut app = AppState::default();
    app.page = Page::Proxies;
    let clip = rune::clipboard::memory();
    let mut rt = Runtime::new(
        UiState::new(app, Some(bridge)),
        shell::view,
        (1280.0, 820.0),
        Env::new(true, 2.0),
    );
    rt.use_clipboard(&clip);
    rt.frame(0.0);

    rt.update(|s, _| {
        s.sub_source_edit
            .replace_text("http://127.0.0.1:19999/api/v1/subscribe?token=top-secret-42");
    });
    rt.frame(0.02);
    click_key(&mut rt, "pe-add-btn", 0.04);
    let UiCommand::PreviewSubscription { request_id, source } = cmd_rx.try_recv().unwrap() else {
        panic!("expected URL preview");
    };
    assert_eq!(source, rt.state.sub_source_edit.text);

    let summary =
        "无法连接到订阅服务器（http://127.0.0.1:19999），目标地址拒绝连接，请检查链接或服务状态。";
    let detail = "target: http://127.0.0.1:19999\nkind: ConnectionRefused\nerror: error sending request: tcp connect error: Connection refused";
    ev_tx
        .send(BackendEvent::Toast(ToastNotice::new(
            ToastLevel::Error,
            "下载订阅失败",
            Some(summary.into()),
            Some(detail.into()),
        )))
        .expect("send toast");
    ev_tx
        .send(BackendEvent::SubscriptionPreview {
            request_id,
            result: Err(summary.into()),
        })
        .expect("send import finished");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    rt.frame(0.08);

    assert!(rt.find("toast-card").is_some());
    assert!(rt.find("toast-summary").is_some());
    assert!(rt.find("toast-more").is_some());
    assert!(rt.find("toast-detail-box").is_none());
    assert!(rt.find("toast-detail-text").is_none());
    assert!(rt.find("toast-copy").is_none());
    assert!(rt.find("toast-collapse").is_none());
    assert_eq!(rt.state.app.empty_sub_error.as_deref(), Some(summary));

    click_key(&mut rt, "toast-more", 0.12);
    assert!(rt.state.app.toast_details_open);
    assert!(rt.find("toast-more").is_none());
    assert!(rt.find("toast-detail-box").is_some());
    assert!(rt.find("toast-detail-text").is_some());
    assert!(rt.find("toast-copy").is_some());
    assert!(rt.find("toast-collapse").is_some());

    click_key(&mut rt, "toast-copy", 0.16);
    let copied = clip.text().expect("copied diagnostic detail");
    assert_eq!(copied.as_str(), detail);
    assert!(!copied.contains("top-secret-42"));

    click_key(&mut rt, "toast-collapse", 0.20);
    assert!(!rt.state.app.toast_details_open);
    assert!(rt.find("toast-detail-box").is_none());
    assert!(rt.find("toast-more").is_some());

    // Retry clicking "添加订阅" while toast is still visible works without dismissing toast first,
    // and a new failure resets expanded details back to collapsed.
    click_key(&mut rt, "toast-more", 0.24);
    assert!(rt.state.app.toast_details_open);
    click_key(&mut rt, "pe-add-btn", 0.28);
    let UiCommand::PreviewSubscription {
        request_id: retry,
        source: retry_source,
    } = cmd_rx.try_recv().unwrap()
    else {
        panic!("expected retry while toast visible");
    };
    assert_ne!(request_id, retry);
    assert_eq!(retry_source, source);
    let request_id = retry;
    ev_tx
        .send(BackendEvent::Toast(ToastNotice::new(
            ToastLevel::Error,
            "下载订阅失败",
            Some(summary.into()),
            Some(detail.into()),
        )))
        .expect("send retry toast");
    ev_tx
        .send(BackendEvent::SubscriptionPreview {
            request_id,
            result: Err(summary.into()),
        })
        .expect("send retry finished");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    rt.frame(0.32);
    assert!(!rt.state.app.toast_details_open);
    assert!(rt.find("toast-detail-box").is_none());
    assert!(rt.find("toast-more").is_some());

    ev_tx
        .send(BackendEvent::Toast(ToastNotice::new(
            ToastLevel::Success,
            "已接管系统代理",
            Some("macOS 系统代理已切换至当前监听端口。".into()),
            None,
        )))
        .expect("send summary-only toast");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    rt.frame(0.36);
    assert!(rt.find("toast-summary").is_some());
    assert!(rt.find("toast-more").is_none());
    assert!(rt.find("toast-detail-box").is_none());

    ev_tx
        .send(BackendEvent::Toast(ToastNotice::new(
            ToastLevel::Error,
            "操作失败",
            None,
            Some("raw diagnostic stack trace".into()),
        )))
        .expect("send detail-only toast");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    rt.frame(0.40);
    assert!(rt.find("toast-summary").is_none());
    assert!(rt.find("toast-more").is_some());
    assert!(rt.find("toast-detail-box").is_none());
    click_key(&mut rt, "toast-more", 0.44);
    assert!(rt.find("toast-detail-box").is_some());
    assert!(rt.find("toast-detail-text").is_some());
}

fn premul_matches(actual: [f32; 4], expected: [f32; 4]) -> bool {
    (0..4).all(|i| (actual[i] - expected[i]).abs() < 1e-3)
}

fn instance_inside_rect(inst_rect_px: [f32; 4], target_pt: [f32; 4], scale: f32) -> bool {
    let x = inst_rect_px[0] / scale;
    let y = inst_rect_px[1] / scale;
    let w = inst_rect_px[2] / scale;
    let h = inst_rect_px[3] / scale;
    if w <= 0.0 || h <= 0.0 {
        return false;
    }
    let cx = x + w * 0.5;
    let cy = y + h * 0.5;
    let pad = 2.0;
    cx >= target_pt[0] - pad
        && cx <= target_pt[0] + target_pt[2] + pad
        && cy >= target_pt[1] - pad
        && cy <= target_pt[1] + target_pt[3] + pad
}

#[test]
fn window_views_set_foreground_fallback_across_all_themes_and_modes() {
    fn probe_shell_view(s: &UiState, cx: &mut Cx<UiState>) -> El {
        let root = shell::view(s, cx);
        root.child(text("fg-probe").key("fg-probe"))
    }

    for (pref, dark) in [
        (ThemePreference::Dark, true),
        (ThemePreference::Light, false),
    ] {
        let expected = Palette::for_mode(dark).ink;

        for menubar_only in [false, true] {
            let app = AppState::demo_fixture(pref, false);
            let mut ui = UiState::new(app, None);
            ui.menubar_only = menubar_only;
            let mut rt = Runtime::new(ui, probe_shell_view, (1280.0, 820.0), Env::new(dark, 2.0));
            rt.frame(0.0);
            let probe = rt
                .elements()
                .into_iter()
                .find(|el| el.key.as_deref() == Some("fg-probe"))
                .expect("shell fg-probe element rendered");
            assert_eq!(
                probe.text_color,
                Some(expected),
                "shell::view (dark={dark}, menubar_only={menubar_only}) must set cx.foreground(p.ink)"
            );
        }
    }
}

fn ui_source_files(root: &Path) -> Vec<PathBuf> {
    fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).expect("read meowoo-ui/src dir") {
            let path = entry.expect("dir entry").path();
            if path.is_dir() {
                collect_rs_files(&path, out);
            } else if path.extension().and_then(|s| s.to_str()) == Some("rs") {
                out.push(path);
            }
        }
    }

    let mut files = Vec::new();
    collect_rs_files(root, &mut files);
    files.retain(|path| {
        path.file_name().and_then(|s| s.to_str()) != Some("page_regression_tests.rs")
    });
    files.sort();
    files
}

#[test]
fn no_bare_text_input_without_themed_caret_in_ui_crate() {
    /// Strips line/block comments and string/char literals while preserving newlines so
    /// subsequent token and brace scanning never gets fooled by `"https://..."` or comments.
    fn strip_comments_and_strings(src: &str) -> String {
        let bytes = src.as_bytes();
        let len = bytes.len();
        let mut out = String::with_capacity(len);
        let mut i = 0;
        while i < len {
            if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'/' {
                while i < len && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                let mut depth = 1usize;
                i += 2;
                while i < len && depth > 0 {
                    if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                        depth += 1;
                        i += 2;
                    } else if i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                        depth -= 1;
                        i += 2;
                    } else {
                        if bytes[i] == b'\n' {
                            out.push('\n');
                        }
                        i += 1;
                    }
                }
                continue;
            }
            if bytes[i] == b'r'
                && (i == 0
                    || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_')
                    || (bytes[i - 1] == b'b'
                        && (i == 1
                            || !(bytes[i - 2].is_ascii_alphanumeric() || bytes[i - 2] == b'_'))))
            {
                let mut j = i + 1;
                let mut hashes = 0usize;
                while j < len && bytes[j] == b'#' {
                    hashes += 1;
                    j += 1;
                }
                if j < len && bytes[j] == b'"' {
                    j += 1;
                    out.push(' ');
                    while j < len {
                        if bytes[j] == b'"' {
                            let mut k = j + 1;
                            let mut end_hashes = 0usize;
                            while end_hashes < hashes && k < len && bytes[k] == b'#' {
                                end_hashes += 1;
                                k += 1;
                            }
                            if end_hashes == hashes {
                                j = k;
                                break;
                            }
                        }
                        if bytes[j] == b'\n' {
                            out.push('\n');
                        }
                        j += 1;
                    }
                    i = j;
                    continue;
                }
            }
            if bytes[i] == b'"' {
                i += 1;
                out.push(' ');
                while i < len {
                    if bytes[i] == b'\\' && i + 1 < len {
                        i += 2;
                    } else if bytes[i] == b'"' {
                        i += 1;
                        break;
                    } else {
                        if bytes[i] == b'\n' {
                            out.push('\n');
                        }
                        i += 1;
                    }
                }
                continue;
            }
            if bytes[i] == b'\'' {
                if i + 2 < len && bytes[i + 1] != b'\\' && bytes[i + 2] == b'\'' {
                    out.push(' ');
                    i += 3;
                    continue;
                }
                if i + 2 < len && bytes[i + 1] == b'\\' {
                    let mut j = i + 2;
                    while j < len && bytes[j] != b'\'' && bytes[j] != b'\n' {
                        j += 1;
                    }
                    if j < len && bytes[j] == b'\'' {
                        out.push(' ');
                        i = j + 1;
                        continue;
                    }
                }
            }

            let ch = src[i..].chars().next().expect("valid utf-8 char");
            out.push(ch);
            i += ch.len_utf8();
        }
        out
    }

    /// Removes only the single item annotated with `#[cfg(test)]` (either `;`-terminated like
    /// `mod page_regression_tests;` or brace-delimited like `mod tests { ... }` / `fn foo() { ... }`),
    /// instead of truncating the rest of the file.
    fn strip_cfg_test_items(code: &str) -> String {
        let bytes = code.as_bytes();
        let len = bytes.len();
        let mut out = String::with_capacity(len);
        let mut i = 0;

        while i < len {
            if bytes[i] == b'#' && i + 1 < len && bytes[i + 1] == b'[' {
                let attr_start = i;
                let mut j = i + 2;
                let mut bracket_depth = 1usize;
                while j < len && bracket_depth > 0 {
                    match bytes[j] {
                        b'[' => bracket_depth += 1,
                        b']' => bracket_depth -= 1,
                        _ => {}
                    }
                    j += 1;
                }
                let attr_compact: String = code[attr_start..j]
                    .chars()
                    .filter(|c| !c.is_whitespace())
                    .collect();
                if attr_compact == "#[cfg(test)]" {
                    let mut k = j;
                    loop {
                        while k < len && bytes[k].is_ascii_whitespace() {
                            k += 1;
                        }
                        if k + 1 < len && bytes[k] == b'#' && bytes[k + 1] == b'[' {
                            k += 2;
                            let mut bd = 1usize;
                            while k < len && bd > 0 {
                                match bytes[k] {
                                    b'[' => bd += 1,
                                    b']' => bd -= 1,
                                    _ => {}
                                }
                                k += 1;
                            }
                            continue;
                        }
                        break;
                    }
                    let mut brace_depth = 0usize;
                    let mut saw_brace = false;
                    while k < len {
                        match bytes[k] {
                            b'{' => {
                                saw_brace = true;
                                brace_depth += 1;
                                k += 1;
                            }
                            b'}' if saw_brace => {
                                brace_depth -= 1;
                                k += 1;
                                if brace_depth == 0 {
                                    break;
                                }
                            }
                            b';' if !saw_brace => {
                                k += 1;
                                break;
                            }
                            _ => k += 1,
                        }
                    }
                    out.push('\n');
                    i = k;
                    continue;
                }
            }

            let ch = code[i..].chars().next().expect("valid utf-8 char");
            out.push(ch);
            i += ch.len_utf8();
        }
        out
    }

    fn count_ident_calls(code: &str, ident: &str) -> usize {
        let bytes = code.as_bytes();
        let needle = ident.as_bytes();
        let mut count = 0;
        let mut i = 0;
        while i + needle.len() <= bytes.len() {
            if &bytes[i..i + needle.len()] == needle {
                let prev_is_ident =
                    i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
                let after = i + needle.len();
                let next_is_ident = after < bytes.len()
                    && (bytes[after].is_ascii_alphanumeric() || bytes[after] == b'_');
                if !prev_is_ident && !next_is_ident {
                    let mut k = after;
                    while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                        k += 1;
                    }
                    if k < bytes.len() && bytes[k] == b'(' {
                        count += 1;
                    }
                }
                i += needle.len();
            } else {
                i += 1;
            }
        }
        count
    }

    fn contains_bare_ident(code: &str, ident: &str) -> bool {
        let bytes = code.as_bytes();
        let needle = ident.as_bytes();
        let mut i = 0;
        while i + needle.len() <= bytes.len() {
            if &bytes[i..i + needle.len()] == needle {
                let prev_is_ident =
                    i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
                let after = i + needle.len();
                let next_is_ident = after < bytes.len()
                    && (bytes[after].is_ascii_alphanumeric() || bytes[after] == b'_');
                if !prev_is_ident && !next_is_ident {
                    return true;
                }
                i += needle.len();
            } else {
                i += 1;
            }
        }
        false
    }

    fn extract_fn_body<'a>(code: &'a str, fn_sig: &str) -> Option<&'a str> {
        let start = code.find(fn_sig)?;
        let rest = &code[start..];
        let open = rest.find('{')?;
        let bytes = rest.as_bytes();
        let mut depth = 0usize;
        for (idx, &b) in bytes.iter().enumerate().skip(open) {
            match b {
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(&rest[open..=idx]);
                    }
                }
                _ => {}
            }
        }
        None
    }

    let src_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");

    let mut bare_calls = Vec::new();
    let mut bare_mentions = Vec::new();
    let mut themed_calls = 0usize;
    let mut scanned_lib_rs_past_cfg_test = false;

    for path in ui_source_files(&src_root) {
        let rel = path
            .strip_prefix(&src_root)
            .expect("strip src root")
            .to_string_lossy()
            .into_owned();
        let raw = std::fs::read_to_string(path).expect("read ui source file");
        let code = strip_cfg_test_items(&strip_comments_and_strings(&raw));

        if rel == "lib.rs" && code.contains("pub fn run_window_app_with_args") {
            scanned_lib_rs_past_cfg_test = true;
        }

        let bare = count_ident_calls(&code, "text_input");
        if bare > 0 {
            bare_calls.push((rel.clone(), bare));
        }
        if rel != "widgets.rs" && contains_bare_ident(&code, "text_input") {
            bare_mentions.push(rel.clone());
        }

        let total_themed = count_ident_calls(&code, "themed_text_input");
        let defs_themed = usize::from(code.contains("pub fn themed_text_input("));
        themed_calls += total_themed.saturating_sub(defs_themed);

        if rel == "widgets.rs" {
            let fn_body = extract_fn_body(&code, "pub fn themed_text_input(")
                .expect("widgets::themed_text_input body must exist");
            assert!(
                fn_body.contains("text_input(")
                    && fn_body.contains(".color(p.ink)")
                    && fn_body.contains(".caret(p.input_caret(), p.input_selection())"),
                "widgets::themed_text_input body must call text_input(...).color(p.ink).caret(p.input_caret(), p.input_selection())"
            );
        }
    }

    assert!(
        scanned_lib_rs_past_cfg_test,
        "guard must continue scanning lib.rs production code past `#[cfg(test)] mod page_regression_tests;`"
    );
    assert_eq!(
        bare_calls,
        vec![("widgets.rs".to_string(), 1)],
        "bare rune::text_input( must only exist once inside widgets::themed_text_input; found: {bare_calls:?}"
    );
    assert!(
        bare_mentions.is_empty(),
        "no file outside widgets.rs may import or alias rune::text_input; found: {bare_mentions:?}"
    );
    assert!(
        themed_calls >= 7,
        "expected at least 7 themed_text_input call sites across meowoo-ui, found {themed_calls}"
    );
}

#[test]
fn no_translucent_accent_ink_breaking_wcag_aa_in_ui_crate() {
    fn find_translucent_accent_ink(rel: &str, src: &str) -> Vec<String> {
        let mut stripped = String::with_capacity(src.len());
        for raw_line in src.lines() {
            stripped.push_str(raw_line.split("//").next().unwrap_or(""));
            stripped.push('\n');
        }
        let compact: String = stripped.chars().filter(|c| !c.is_whitespace()).collect();
        if compact.contains("accent_ink.alpha(") {
            let line_no = stripped
                .lines()
                .position(|l| l.contains("accent_ink"))
                .map_or(1, |idx| idx + 1);
            return vec![format!(
                "{rel}:{line_no}: use opaque `p.accent_ink` instead of `accent_ink.alpha(...)` to preserve WCAG 2.1 AA contrast"
            )];
        }
        Vec::new()
    }

    // Prove the guard catches both single-line and multiline PR #9 menubar regressions.
    for sample in [
        "text(\"⌘Q\").group_color(p.accent_ink.alpha(0.75))",
        "text(\"⌘Q\").group_color(\n    p.accent_ink\n        .alpha(0.75)\n)",
    ] {
        let past_mistake = find_translucent_accent_ink("menubar.rs", sample);
        assert_eq!(past_mistake.len(), 1, "{past_mistake:?}");
        assert!(past_mistake[0].contains("p.accent_ink"));
    }

    let src_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");

    let mut violations = Vec::new();
    for path in ui_source_files(&src_root) {
        let rel = path
            .strip_prefix(&src_root)
            .expect("strip src root")
            .to_string_lossy()
            .into_owned();
        let raw = std::fs::read_to_string(&path).expect("read ui source file");
        let prod = raw.split("\n#[cfg(test)]").next().unwrap_or(&raw);
        violations.extend(find_translucent_accent_ink(&rel, prod));
    }

    assert!(
        violations.is_empty(),
        "translucent `accent_ink.alpha(...)` breaks WCAG 2.1 AA contrast on accented surfaces:\n{}",
        violations.join("\n")
    );
}

#[test]
fn light_mode_inputs_render_themed_caret_and_selection_highlight_instances() {
    let scale = 2.0f32;
    let white_caret = Color::WHITE.premul(1.0);
    let default_white_sel = Color::WHITE.alpha(0.2).premul(1.0);

    let assert_input_caret_and_selection_painted =
        |rt: &mut Runtime<UiState>, key: &str, dark: bool, t_base: f64| {
            let p = Palette::for_mode(dark);
            let expected_caret = p.input_caret().premul(1.0);
            let expected_selection = p.input_selection().premul(1.0);

            click_key(rt, key, t_base);
            let (rect, _) = rt
                .presented(key)
                .unwrap_or_else(|| panic!("expected presented rect for '{key}'"));

            let has_themed_caret = rt.instances.iter().any(|inst| {
                inst.params[1] == 0.0
                    && instance_inside_rect(inst.rect, rect, scale)
                    && premul_matches(inst.fill, expected_caret)
                    && inst.rect[2] / scale <= 4.0
                    && inst.rect[3] / scale >= 8.0
            });
            assert!(
                has_themed_caret,
                "'{key}' (dark={dark}) must paint an accent-colored caret rect inside {rect:?}"
            );
            let has_white_caret = rt.instances.iter().any(|inst| {
                inst.params[1] == 0.0
                    && instance_inside_rect(inst.rect, rect, scale)
                    && premul_matches(inst.fill, white_caret)
                    && inst.rect[2] / scale <= 4.0
                    && inst.rect[3] / scale >= 8.0
            });
            assert!(
                !has_white_caret,
                "'{key}' (dark={dark}) must never paint default white caret"
            );

            rt.key(KeyEvent {
                key: Key::Command('a'),
                mods: Mods::default(),
            });
            rt.frame(t_base + 0.05);

            let has_themed_selection = rt.instances.iter().any(|inst| {
                inst.params[1] == 0.0
                    && instance_inside_rect(inst.rect, rect, scale)
                    && premul_matches(inst.fill, expected_selection)
                    && inst.rect[2] / scale >= 6.0
                    && inst.rect[3] / scale >= 8.0
            });
            assert!(
                has_themed_selection,
                "'{key}' (dark={dark}) Cmd+A must paint themed selection highlight inside {rect:?}"
            );
            let has_default_white_sel = rt.instances.iter().any(|inst| {
                inst.params[1] == 0.0
                    && instance_inside_rect(inst.rect, rect, scale)
                    && premul_matches(inst.fill, default_white_sel)
                    && inst.rect[2] / scale >= 6.0
            });
            assert!(
                !has_default_white_sel,
                "'{key}' (dark={dark}) must never fall back to WHITE@0.2 selection"
            );
        };

    for (pref, dark) in [
        (ThemePreference::Light, false),
        (ThemePreference::Dark, true),
    ] {
        let mut app = AppState::demo_fixture(pref, false);
        app.page = Page::Settings;
        app.add_sub_open = true;
        let mut ui = UiState::new(app, None);
        ui.sub_name_edit.replace_text("星云机场");
        ui.sub_source_edit
            .replace_text("https://sub.example.com/profile");
        let mut rt = Runtime::new(ui, shell::view, (1280.0, 820.0), Env::new(dark, scale));
        rt.frame(0.0);

        assert_input_caret_and_selection_painted(&mut rt, "sub-name-in", dark, 0.05);
        assert_input_caret_and_selection_painted(&mut rt, "sub-url-in", dark, 0.15);

        rt.wheel(640.0, 400.0, -340.0);
        rt.frame(0.25);
        assert_input_caret_and_selection_painted(&mut rt, "set-port-in", dark, 0.30);

        rt.update(|s, _| s.open_sysproxy_bypass_edit());
        rt.frame(0.40);
        assert_input_caret_and_selection_painted(&mut rt, "set-sysproxy-bypass-in", dark, 0.45);
    }

    {
        let mut app = AppState::demo_fixture(ThemePreference::Light, false);
        app.page = Page::Proxies;
        let mut ui = UiState::new(app, None);
        ui.proxy_search_edit.replace_text("日本");
        let mut rt = Runtime::new(ui, shell::view, (1280.0, 820.0), Env::new(false, scale));
        rt.frame(0.0);
        assert_input_caret_and_selection_painted(&mut rt, "px-search", false, 0.05);
    }
    {
        let mut app = AppState::demo_fixture(ThemePreference::Light, false);
        app.page = Page::Proxies;
        app.proxies = ProxiesSnapshot::default();
        let mut ui = UiState::new(app, None);
        ui.sub_source_edit
            .replace_text("https://sub.example.com/demo");
        let mut rt = Runtime::new(ui, shell::view, (1280.0, 820.0), Env::new(false, scale));
        rt.frame(0.0);
        assert_input_caret_and_selection_painted(&mut rt, "pe-url-in", false, 0.05);
    }
    {
        let mut app = AppState::demo_fixture(ThemePreference::Light, false);
        app.page = Page::Dns;
        let mut ui = UiState::new(app, None);
        ui.dns_query_edit.replace_text("chatgpt.com");
        let mut rt = Runtime::new(ui, shell::view, (1280.0, 820.0), Env::new(false, scale));
        rt.frame(0.0);
        assert_input_caret_and_selection_painted(&mut rt, "dns-query-input", false, 0.05);
    }
    {
        let mut app = AppState::demo_fixture(ThemePreference::Light, false);
        app.page = Page::Rules;
        app.add_rule_open = true;
        let mut ui = UiState::new(app, None);
        ui.add_rule_edit
            .replace_text("DOMAIN-SUFFIX,example.com,节点选择");
        let mut rt = Runtime::new(ui, shell::view, (1280.0, 820.0), Env::new(false, scale));
        rt.frame(0.0);
        assert_input_caret_and_selection_painted(&mut rt, "add-rule-input", false, 0.05);
    }
}

#[test]
fn toolbar_tun_switch_renders_all_states_guards_busy_dispatches_and_syncs_with_settings_and_menubar()
 {
    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(32);
    let bridge = UiBridge {
        command_tx: cmd_tx,
        event_rx: ev_rx,
        on_waker_ready: None,
        on_ready: None,
        on_quit: None,
    };

    let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
    app.page = Page::Settings;
    app.system_proxy = SystemProxyState::Off;
    app.tun_status = TunStatus::Off;
    app.helper_service = HelperServiceState::NotInstalled;

    let mut main_rt = Runtime::new(
        UiState::new(app.clone(), Some(bridge)),
        shell::view,
        (1280.0, 820.0),
        Env::new(true, 2.0),
    );
    main_rt.frame(0.0);
    // Scroll Settings so `set-tun` is mounted & visible alongside toolbar `tb-tun`.
    main_rt.wheel(760.0, 410.0, -240.0);
    main_rt.frame(0.05);

    let mut mb_state = UiState::new(app.popover_snapshot(), None);
    mb_state.menubar_only = true;
    let mut popover_rt = Runtime::new(mb_state, shell::view, (340.0, 900.0), Env::new(true, 2.0));
    popover_rt.frame(0.0);

    let sync_and_render =
        |main_rt: &mut Runtime<UiState>, popover_rt: &mut Runtime<UiState>, t: f64| {
            main_rt.update(|s, _| {
                s.drain_backend_events();
            });
            main_rt.frame(t);
            let snap = main_rt.state.app.popover_snapshot();
            popover_rt.update(|p, _| {
                p.app = snap;
            });
            popover_rt.frame(t);
        };

    let has_tun_label = main_rt.elements().iter().any(|el| {
        !el.exiting && el.path.contains("/tb-tun-cluster/") && el.text.as_deref() == Some("TUN")
    });
    assert!(has_tun_label, "toolbar TUN cluster must render label 'TUN'");

    assert!(!switch_checked(&main_rt, "tb-tun"));
    assert!(!switch_checked(&main_rt, "set-tun"));
    assert!(!switch_checked(&popover_rt, "mb-tun-sw"));
    assert!(main_rt.find("tb-tun-warn-dot").is_none());
    assert!(main_rt.find("tb-tun-busy-dot").is_none());

    click_key(&mut main_rt, "tb-tun", 0.10);
    assert_eq!(
        cmd_rx.try_recv().expect("toolbar ToggleTun in Off state"),
        UiCommand::ToggleTun
    );

    ev_tx
        .send(BackendEvent::Tun(TunStatus::InstallingHelper))
        .expect("send InstallingHelper");
    ev_tx
        .send(BackendEvent::HelperService(HelperServiceState::Installing))
        .expect("send Installing");
    sync_and_render(&mut main_rt, &mut popover_rt, 0.15);

    assert!(!switch_checked(&main_rt, "tb-tun"));
    assert!(!switch_checked(&main_rt, "set-tun"));
    assert!(!switch_checked(&popover_rt, "mb-tun-sw"));
    let ([_, _, bw, bh], _) = main_rt
        .presented("tb-tun-busy-dot")
        .expect("tb-tun-busy-dot rendered during InstallingHelper");
    assert!((bw - 6.0).abs() < 0.5 && (bh - 6.0).abs() < 0.5);
    assert!(main_rt.find("tb-tun-warn-dot").is_none());

    click_key(&mut main_rt, "tb-tun", 0.20);
    assert!(
        cmd_rx.try_recv().is_err(),
        "InstallingHelper must suppress duplicate ToggleTun clicks"
    );

    ev_tx
        .send(BackendEvent::CoreStatus(CoreStatus::Running {
            version: "0.30.0".into(),
            pid: Some(4242),
            started_at_unix: 100,
            under_helper: true,
        }))
        .expect("send under-helper core");
    ev_tx
        .send(BackendEvent::HelperService(HelperServiceState::Installed))
        .expect("send Installed");
    ev_tx
        .send(BackendEvent::Tun(TunStatus::Running))
        .expect("send Running");
    sync_and_render(&mut main_rt, &mut popover_rt, 0.25);

    assert!(switch_checked(&main_rt, "tb-tun"));
    assert!(switch_checked(&main_rt, "set-tun"));
    assert!(switch_checked(&popover_rt, "mb-tun-sw"));
    assert!(main_rt.find("tb-tun-warn-dot").is_none());
    assert!(main_rt.find("tb-tun-busy-dot").is_none());

    click_key(&mut main_rt, "tb-tun", 0.30);
    assert_eq!(
        cmd_rx
            .try_recv()
            .expect("toolbar ToggleTun in Running state"),
        UiCommand::ToggleTun
    );

    ev_tx
        .send(BackendEvent::HelperService(
            HelperServiceState::Uninstalling,
        ))
        .expect("send Uninstalling while Running");
    sync_and_render(&mut main_rt, &mut popover_rt, 0.35);

    assert!(switch_checked(&main_rt, "tb-tun"));
    assert!(main_rt.find("tb-tun-busy-dot").is_some());
    assert!(main_rt.find("tb-tun-warn-dot").is_none());

    click_key(&mut main_rt, "tb-tun", 0.40);
    assert!(
        cmd_rx.try_recv().is_err(),
        "helper_service.is_busy() must suppress ToggleTun even while TunStatus::Running"
    );

    ev_tx
        .send(BackendEvent::HelperService(HelperServiceState::Installed))
        .expect("send Installed");
    ev_tx
        .send(BackendEvent::Tun(TunStatus::BlockedByOther {
            reason: "检测到其他 VPN / TUN 虚拟网卡冲突（utun4 已被占用）".into(),
        }))
        .expect("send BlockedByOther");
    sync_and_render(&mut main_rt, &mut popover_rt, 0.45);

    assert!(!switch_checked(&main_rt, "tb-tun"));
    assert!(!switch_checked(&main_rt, "set-tun"));
    assert!(!switch_checked(&popover_rt, "mb-tun-sw"));
    let ([_, _, ww, wh], _) = main_rt
        .presented("tb-tun-warn-dot")
        .expect("tb-tun-warn-dot rendered on BlockedByOther");
    assert!((ww - 6.0).abs() < 0.5 && (wh - 6.0).abs() < 0.5);
    assert!(main_rt.find("tb-tun-busy-dot").is_none());

    click_key(&mut main_rt, "tb-tun", 0.50);
    assert_eq!(
        cmd_rx
            .try_recv()
            .expect("toolbar ToggleTun retry in BlockedByOther state"),
        UiCommand::ToggleTun
    );

    ev_tx
        .send(BackendEvent::HelperService(
            HelperServiceState::VersionMismatch {
                installed: 1,
                expected: 2,
            },
        ))
        .expect("send VersionMismatch helper");
    ev_tx
        .send(BackendEvent::Tun(TunStatus::HelperVersionMismatch {
            installed: 1,
            expected: 2,
        }))
        .expect("send HelperVersionMismatch tun");
    sync_and_render(&mut main_rt, &mut popover_rt, 0.55);

    assert!(!switch_checked(&main_rt, "tb-tun"));
    assert!(!switch_checked(&main_rt, "set-tun"));
    assert!(!switch_checked(&popover_rt, "mb-tun-sw"));
    let ([_, _, ww, wh], _) = main_rt
        .presented("tb-tun-warn-dot")
        .expect("tb-tun-warn-dot rendered on HelperVersionMismatch");
    assert!((ww - 6.0).abs() < 0.5 && (wh - 6.0).abs() < 0.5);
    assert!(main_rt.find("tb-tun-busy-dot").is_none());

    click_key(&mut main_rt, "tb-tun", 0.60);
    assert_eq!(
        cmd_rx
            .try_recv()
            .expect("toolbar ToggleTun repair in HelperVersionMismatch state"),
        UiCommand::ToggleTun
    );

    // HelperVersionMismatch + Installing (Warn + Busy concurrency): busy dot takes precedence
    // over warn dot and suppresses duplicate ToggleTun clicks.
    ev_tx
        .send(BackendEvent::HelperService(HelperServiceState::Installing))
        .expect("send Installing while HelperVersionMismatch");
    sync_and_render(&mut main_rt, &mut popover_rt, 0.62);

    assert!(!switch_checked(&main_rt, "tb-tun"));
    assert!(main_rt.find("tb-tun-busy-dot").is_some());
    assert!(main_rt.find("tb-tun-warn-dot").is_none());

    click_key(&mut main_rt, "tb-tun", 0.63);
    assert!(
        cmd_rx.try_recv().is_err(),
        "HelperVersionMismatch + Installing must prioritize busy guard and suppress ToggleTun"
    );

    ev_tx
        .send(BackendEvent::Tun(TunStatus::Off))
        .expect("send Off");
    ev_tx
        .send(BackendEvent::HelperService(
            HelperServiceState::Uninstalling,
        ))
        .expect("send Uninstalling");
    sync_and_render(&mut main_rt, &mut popover_rt, 0.65);

    assert!(!switch_checked(&main_rt, "tb-tun"));
    assert!(!switch_checked(&main_rt, "set-tun"));
    assert!(!switch_checked(&popover_rt, "mb-tun-sw"));
    assert!(main_rt.find("tb-tun-busy-dot").is_some());
    assert!(main_rt.find("tb-tun-warn-dot").is_none());

    click_key(&mut main_rt, "tb-tun", 0.70);
    assert!(
        cmd_rx.try_recv().is_err(),
        "Off + Uninstalling must suppress ToggleTun click"
    );

    ev_tx
        .send(BackendEvent::HelperService(
            HelperServiceState::NotInstalled,
        ))
        .expect("send NotInstalled");
    sync_and_render(&mut main_rt, &mut popover_rt, 0.75);

    assert!(main_rt.find("tb-tun-busy-dot").is_none());
    assert!(main_rt.find("tb-tun-warn-dot").is_none());
    click_key(&mut main_rt, "tb-tun", 0.80);
    assert_eq!(
        cmd_rx
            .try_recv()
            .expect("toolbar ToggleTun recovered after Uninstalling"),
        UiCommand::ToggleTun
    );
}

#[test]
fn toolbar_with_tun_switch_fits_without_overlap_squeeze_or_overflow_across_all_pages_sizes_and_themes()
 {
    let pages = [
        (Page::Overview, false),
        (Page::Proxies, false),
        (Page::Proxies, true), // empty proxies has long subtitle "尚未添加节点 · 流量全部直连"
        (Page::Connections, false),
        (Page::Rules, false), // longest static subtitle "自上而下匹配，命中第一条即停止"
        (Page::Dns, false),
        (Page::Logs, false),
        (Page::Settings, false),
    ];

    let tun_variants: [(&str, TunStatus, HelperServiceState, Option<&str>); 4] = [
        (
            "warn-blocked",
            TunStatus::BlockedByOther {
                reason: "utun4 已被占用".into(),
            },
            HelperServiceState::Installed,
            Some("tb-tun-warn-dot"),
        ),
        (
            "warn-mismatch",
            TunStatus::HelperVersionMismatch {
                installed: 1,
                expected: 2,
            },
            HelperServiceState::VersionMismatch {
                installed: 1,
                expected: 2,
            },
            Some("tb-tun-warn-dot"),
        ),
        (
            "busy-installing",
            TunStatus::InstallingHelper,
            HelperServiceState::Installing,
            Some("tb-tun-busy-dot"),
        ),
        (
            "running",
            TunStatus::Running,
            HelperServiceState::Installed,
            None,
        ),
    ];

    for (win_w, win_h) in [(960.0_f32, 640.0_f32), (1280.0_f32, 820.0_f32)] {
        let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
        // Keep system proxy conflict dot active simultaneously to test worst-case width.
        app.system_proxy = SystemProxyState::OtherApp {
            endpoint: "127.0.0.1:7890".into(),
        };
        let full_proxies = app.proxies.clone();

        let mut rt = Runtime::new(
            UiState::new(app, None),
            shell::view,
            (win_w, win_h),
            Env::new(true, 2.0),
        );
        let dt_60fps = 1.0_f64 / 60.0;

        for pref in [ThemePreference::Dark, ThemePreference::Light] {
            for (variant_name, tun_status, helper_service, expected_dot_key) in &tun_variants {
                for (page, empty_proxies) in pages {
                    rt.update(|s, _| {
                        s.app.settings.theme = pref;
                        s.app.page = page;
                        s.app.tun_status = tun_status.clone();
                        s.app.helper_service = *helper_service;
                        s.app.proxies = if empty_proxies {
                            ProxiesSnapshot::default()
                        } else {
                            full_proxies.clone()
                        };
                    });
                    // Step at real 60fps dt so transient spring layout mismatches are caught.
                    rt.frame(dt_60fps);

                    let ctx = format!(
                        "{win_w:.0}x{win_h:.0} {pref:?} {variant_name} {page:?} (empty_proxies={empty_proxies})"
                    );

                    let (tb_rect, _) = rt
                        .presented("toolbar")
                        .unwrap_or_else(|| panic!("{ctx}: toolbar missing"));
                    assert!(
                        (tb_rect[0] - SIDEBAR_WIDTH).abs() < 0.5
                            && tb_rect[1].abs() < 0.5
                            && (tb_rect[2] - (win_w - SIDEBAR_WIDTH)).abs() < 0.5
                            && (tb_rect[3] - TOOLBAR_HEIGHT).abs() < 0.5,
                        "{ctx}: unexpected toolbar rect {tb_rect:?}"
                    );

                    let assert_inside_toolbar = |name: &str, r: [f32; 4]| {
                        assert!(
                            r[2] > 0.0 && r[3] > 0.0,
                            "{ctx}: {name} collapsed to zero size: {r:?}"
                        );
                        assert!(
                            r[0] >= tb_rect[0] - 0.5
                                && r[0] + r[2] <= tb_rect[0] + tb_rect[2] + 0.5
                                && r[0] + r[2] <= win_w + 0.5
                                && r[1] >= tb_rect[1] - 0.5
                                && r[1] + r[3] <= tb_rect[1] + tb_rect[3] + 0.5,
                            "{ctx}: {name} overflows toolbar/window bounds: rect={r:?}, toolbar={tb_rect:?}"
                        );
                    };

                    let (hdr_rect, _) = rt
                        .presented("tb-header")
                        .unwrap_or_else(|| panic!("{ctx}: tb-header missing"));
                    let (title_rect, _) = rt
                        .presented("tb-title")
                        .unwrap_or_else(|| panic!("{ctx}: tb-title missing"));
                    let (mode_rect, _) = rt
                        .presented("main:mode-seg")
                        .unwrap_or_else(|| panic!("{ctx}: main:mode-seg missing"));
                    let (sys_cluster_rect, _) = rt
                        .presented("tb-sysproxy-cluster")
                        .unwrap_or_else(|| panic!("{ctx}: tb-sysproxy-cluster missing"));
                    let (sys_dot_rect, _) = rt
                        .presented("tb-sysproxy-conflict-dot")
                        .unwrap_or_else(|| panic!("{ctx}: tb-sysproxy-conflict-dot missing"));
                    let (sys_sw_rect, _) = rt
                        .presented("tb-sysproxy")
                        .unwrap_or_else(|| panic!("{ctx}: tb-sysproxy missing"));
                    let (tun_cluster_rect, _) = rt
                        .presented("tb-tun-cluster")
                        .unwrap_or_else(|| panic!("{ctx}: tb-tun-cluster missing"));
                    let (tun_sw_rect, _) = rt
                        .presented("tb-tun")
                        .unwrap_or_else(|| panic!("{ctx}: tb-tun missing"));
                    let (app_rect, _) = rt
                        .presented("tb-appearance")
                        .unwrap_or_else(|| panic!("{ctx}: tb-appearance missing"));
                    let (theme_rect, _) = rt
                        .presented("tb-theme")
                        .unwrap_or_else(|| panic!("{ctx}: tb-theme missing"));

                    for (name, r) in [
                        ("tb-header", hdr_rect),
                        ("tb-title", title_rect),
                        ("main:mode-seg", mode_rect),
                        ("tb-sysproxy-cluster", sys_cluster_rect),
                        ("tb-sysproxy-conflict-dot", sys_dot_rect),
                        ("tb-sysproxy", sys_sw_rect),
                        ("tb-tun-cluster", tun_cluster_rect),
                        ("tb-tun", tun_sw_rect),
                        ("tb-appearance", app_rect),
                        ("tb-theme", theme_rect),
                    ] {
                        assert_inside_toolbar(name, r);
                    }

                    // Fixed interactive controls must never be squeezed below their canonical geometry.
                    assert!(
                        (sys_sw_rect[2] - 32.0).abs() < 0.5 && (sys_sw_rect[3] - 18.0).abs() < 0.5,
                        "{ctx}: tb-sysproxy squeezed: {sys_sw_rect:?}"
                    );
                    assert!(
                        (tun_sw_rect[2] - 32.0).abs() < 0.5 && (tun_sw_rect[3] - 18.0).abs() < 0.5,
                        "{ctx}: tb-tun squeezed: {tun_sw_rect:?}"
                    );
                    assert!(
                        (theme_rect[2] - 28.0).abs() < 0.5,
                        "{ctx}: appearance button squeezed: theme={theme_rect:?}"
                    );
                    assert!(
                        title_rect[2] >= 24.0,
                        "{ctx}: tb-title squeezed: {title_rect:?}"
                    );

                    // Subtitle must sit strictly to the right of title inside tb-header without overlap.
                    if page != Page::Settings {
                        let (sub_rect, _) = rt
                            .presented("tb-subtitle")
                            .unwrap_or_else(|| panic!("{ctx}: tb-subtitle missing"));
                        assert_inside_toolbar("tb-subtitle", sub_rect);
                        assert_eq!(
                            rect_intersection_area(title_rect, sub_rect),
                            0.0,
                            "{ctx}: tb-title and tb-subtitle overlap: {title_rect:?} vs {sub_rect:?}"
                        );
                        assert!(
                            title_rect[0] + title_rect[2] <= sub_rect[0] + 0.5,
                            "{ctx}: tb-subtitle not to the right of tb-title: {title_rect:?} vs {sub_rect:?}"
                        );
                        assert!(
                            sub_rect[0] + sub_rect[2] <= hdr_rect[0] + hdr_rect[2] + 0.5,
                            "{ctx}: tb-subtitle overflows tb-header: {sub_rect:?} vs {hdr_rect:?}"
                        );
                        if page == Page::Rules {
                            assert!(
                                sub_rect[2] >= 160.0,
                                "{ctx}: Rules longest subtitle squeezed too narrow: {sub_rect:?}"
                            );
                        }
                    }

                    if let Some(dot_key) = expected_dot_key {
                        let (dot_rect, _) = rt
                            .presented(dot_key)
                            .unwrap_or_else(|| panic!("{ctx}: {dot_key} missing"));
                        assert_inside_toolbar(dot_key, dot_rect);
                        assert!(
                            (dot_rect[2] - 6.0).abs() < 0.5 && (dot_rect[3] - 6.0).abs() < 0.5,
                            "{ctx}: {dot_key} not 6x6: {dot_rect:?}"
                        );
                        assert!(
                            dot_rect[0] + dot_rect[2] < tun_sw_rect[0],
                            "{ctx}: {dot_key} overlaps or sits right of tb-tun: {dot_rect:?} vs {tun_sw_rect:?}"
                        );
                    }

                    let ordered_groups = [
                        ("tb-header", hdr_rect),
                        ("main:mode-seg", mode_rect),
                        ("tb-sysproxy-cluster", sys_cluster_rect),
                        ("tb-tun-cluster", tun_cluster_rect),
                        ("tb-appearance", app_rect),
                    ];
                    for pair in ordered_groups.windows(2) {
                        let (left_name, left_r) = pair[0];
                        let (right_name, right_r) = pair[1];
                        assert_eq!(
                            rect_intersection_area(left_r, right_r),
                            0.0,
                            "{ctx}: {left_name} overlaps {right_name}: {left_r:?} vs {right_r:?}"
                        );
                        assert!(
                            left_r[0] + left_r[2] <= right_r[0] + 0.5,
                            "{ctx}: {left_name} intrudes into {right_name}: {left_r:?} vs {right_r:?}"
                        );
                    }
                }
            }
        }

        // Verify 60fps dot appear/disappear transitions on Rules (worst-case subtitle) produce
        // zero transient overlap, zero horizontal wobble, zero unmount/remount (`path` stability,
        // no `exiting` ghosts, full opacity), and preserve smooth `tb-tun/knob` sliding motion.
        rt.update(|s, _| {
            s.app.page = Page::Rules;
            s.app.system_proxy = SystemProxyState::OtherApp {
                endpoint: "127.0.0.1:7890".into(),
            };
            s.app.tun_status = TunStatus::InstallingHelper;
            s.app.helper_service = HelperServiceState::Installing;
        });
        for _ in 0..20 {
            rt.frame(dt_60fps);
        }
        let find_path = |rt: &Runtime<UiState>, suffix: &str| -> String {
            rt.elements()
                .into_iter()
                .find(|e| !e.exiting && e.path.ends_with(suffix))
                .unwrap_or_else(|| panic!("expected active element ending with '{suffix}'"))
                .path
        };
        let baseline_tun_path = find_path(&rt, "/tb-tun");
        let baseline_sys_path = find_path(&rt, "/tb-sysproxy");
        let baseline_tun_label_path = find_path(&rt, "/tb-tun-label");
        let baseline_sys_label_path = find_path(&rt, "/tb-sysproxy-label");
        let (baseline_tun_sw, _) = rt.presented("tb-tun").expect("baseline tb-tun");
        let mut saw_midflight_knob = false;

        rt.update(|s, _| {
            s.app.system_proxy = SystemProxyState::Off;
            s.app.tun_status = TunStatus::Running;
            s.app.helper_service = HelperServiceState::Installed;
        });
        for frame_idx in 0..30 {
            rt.frame(dt_60fps);
            let (hdr_r, _) = rt.presented("tb-header").expect("tb-header frame");
            let (mode_r, _) = rt.presented("main:mode-seg").expect("mode-seg frame");
            let (sys_r, _) = rt
                .presented("tb-sysproxy-cluster")
                .expect("sysproxy-cluster frame");
            let (tun_r, _) = rt.presented("tb-tun-cluster").expect("tun-cluster frame");
            let (app_r, _) = rt.presented("tb-appearance").expect("appearance frame");
            let (tun_sw_r, tun_opacity) = rt.presented("tb-tun").expect("tb-tun frame");
            let (_, sys_opacity) = rt.presented("tb-sysproxy").expect("tb-sysproxy frame");

            assert!(
                tun_opacity > 0.99 && sys_opacity > 0.99,
                "{win_w:.0}x{win_h:.0} frame {frame_idx}: switch faded/remounted on dot toggle (tb-tun={tun_opacity}, tb-sysproxy={sys_opacity})"
            );
            assert!(
                (tun_sw_r[0] - baseline_tun_sw[0]).abs() < 0.5,
                "{win_w:.0}x{win_h:.0} frame {frame_idx}: tb-tun wobbled horizontally during dot toggle ({} vs {})",
                tun_sw_r[0],
                baseline_tun_sw[0]
            );

            let elements = rt.elements();
            for (expected_path, suffix) in [
                (&baseline_tun_path, "/tb-tun"),
                (&baseline_sys_path, "/tb-sysproxy"),
                (&baseline_tun_label_path, "/tb-tun-label"),
                (&baseline_sys_label_path, "/tb-sysproxy-label"),
            ] {
                assert!(
                    !elements
                        .iter()
                        .any(|e| e.exiting && e.path.ends_with(suffix)),
                    "{win_w:.0}x{win_h:.0} frame {frame_idx}: exiting ghost detected for '{suffix}'"
                );
                let active_path = elements
                    .iter()
                    .find(|e| !e.exiting && e.path.ends_with(suffix))
                    .map(|e| e.path.as_str());
                assert_eq!(
                    active_path,
                    Some(expected_path.as_str()),
                    "{win_w:.0}x{win_h:.0} frame {frame_idx}: path drifted for '{suffix}'"
                );
            }

            if let Some(tun_idx) = elements
                .iter()
                .position(|e| !e.exiting && e.path == baseline_tun_path)
                && let Some(knob) = elements.iter().find(|e| e.parent == Some(tun_idx))
            {
                let rel_x = knob.rect[0] - elements[tun_idx].rect[0];
                if rel_x > 2.5 && rel_x < 15.5 {
                    saw_midflight_knob = true;
                }
            }

            for pair in [hdr_r, mode_r, sys_r, tun_r, app_r].windows(2) {
                assert_eq!(
                    rect_intersection_area(pair[0], pair[1]),
                    0.0,
                    "{win_w:.0}x{win_h:.0} frame {frame_idx}: transient toolbar overlap {:?} vs {:?}",
                    pair[0],
                    pair[1]
                );
            }
        }
        assert!(
            saw_midflight_knob,
            "{win_w:.0}x{win_h:.0}: tb-tun knob must glide smoothly from OFF to ON during dot toggle"
        );
        assert!(
            switch_checked(&rt, "tb-tun"),
            "{win_w:.0}x{win_h:.0}: tb-tun must settle checked after Running transition"
        );
    }
}

#[test]
fn overview_minutes5_chart_primitives_stay_bounded_across_catppuccin_and_multi_pastel() {
    use std::time::Instant;

    const KIND_SEGMENT: f32 = 5.0;
    const KIND_TRIANGLE: f32 = 6.0;

    for (mode_label, pref, is_dark) in [
        ("dark", ThemePreference::Dark, true),
        ("light", ThemePreference::Light, false),
    ] {
        for (win_label, window) in [
            ("60s", meowoo_model::TrafficWindow::Seconds60),
            ("5m(300pts)", meowoo_model::TrafficWindow::Minutes5),
        ] {
            let mut app = AppState::demo_fixture(pref, false);
            app.traffic_window = window;
            assert_eq!(
                app.down_history.len(),
                meowoo_model::TrafficWindow::Minutes5.sample_count(),
                "demo_fixture must carry 300 samples for Minutes5 coverage"
            );

            let mut rt = Runtime::new(
                UiState::new(app, None),
                shell::view,
                (1280.0, 820.0),
                Env::new(is_dark, 2.0),
            );
            rt.frame(0.0);

            let tris = rt
                .instances
                .iter()
                .filter(|i| (i.params[1] - KIND_TRIANGLE).abs() < 0.01)
                .count();
            let segs = rt
                .instances
                .iter()
                .filter(|i| (i.params[1] - KIND_SEGMENT).abs() < 0.01)
                .count();
            let total = rt.instances.len();

            rt.update(|s, _| {
                s.app
                    .apply_event(BackendEvent::Traffic(meowoo_model::TrafficSample {
                        down: 42,
                        up: 18,
                        down_total: s.app.session_down_bytes,
                        up_total: s.app.session_up_bytes,
                    }));
            });
            rt.frame(1.0 / 60.0);

            rt.update(|s, _| {
                s.app
                    .apply_event(BackendEvent::Traffic(meowoo_model::TrafficSample {
                        down: 134_637_158,
                        up: 966_656,
                        down_total: s.app.session_down_bytes,
                        up_total: s.app.session_up_bytes,
                    }));
            });
            let mut anim_frames = 0usize;
            let mut frame_ms = Vec::new();
            for _ in 0..30 {
                let tf = Instant::now();
                let active = rt.frame(1.0 / 60.0);
                frame_ms.push(tf.elapsed().as_secs_f64() * 1000.0);
                if active {
                    anim_frames += 1;
                } else {
                    break;
                }
            }
            let max_frame_ms = frame_ms.iter().copied().fold(0.0_f64, f64::max);
            eprintln!(
                "[AFTER] {mode_label:16} | {win_label:10} | tris={tris:5} segs={segs:4} total_inst={total:5} | max_frame={max_frame_ms:6.3}ms anim_frames={anim_frames}"
            );

            assert!(
                tris > 40,
                "{mode_label}/{win_label}: area fill must render triangles"
            );
            assert!(
                segs > 40,
                "{mode_label}/{win_label}: curves must render segments"
            );
            assert!(
                tris <= 2_200,
                "{mode_label}/{win_label}: triangle count {tris} regressed above budget (old baseline was ~13,085–13,356)"
            );
            assert!(
                segs <= 900,
                "{mode_label}/{win_label}: segment count {segs} regressed above budget (old baseline was ~2,204–2,856)"
            );
            assert_eq!(
                anim_frames, 0,
                "{mode_label}/{win_label}: rate digit jump must not start layout-spring frames"
            );
        }
    }
}

#[test]
fn overview_rate_jumps_stay_tight_stable_and_decoupled_from_chart_rebuilds() {
    for (size_label, size) in [("1280x820", (1280.0, 820.0)), ("960x640", (960.0, 640.0))] {
        let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
        app.traffic_window = meowoo_model::TrafficWindow::Minutes5;

        let mut rt = Runtime::new(
            UiState::new(app, None),
            shell::view,
            size,
            Env::new(true, 2.0),
        );
        crate::chart::reset_traffic_chart_build_count();
        rt.frame(0.0);
        assert_eq!(
            crate::chart::traffic_chart_build_count(),
            1,
            "{size_label}: initial Overview render should build chart once"
        );

        // Decoupling proof: high-frequency rate text & non-history updates must hit rune::memo
        // and perform ZERO traffic_chart rebuilds.
        crate::chart::reset_traffic_chart_build_count();
        for (proxy_bps, direct_bps) in [
            (8_u64, 4_u64),
            (42, 18),
            (966_656, 65_536),
            (13_002_342, 840_704),
            (134_637_158, 10_328_474),
        ] {
            rt.update(|s, _| {
                s.app.current_proxy_bps = proxy_bps;
                s.app.current_direct_bps = direct_bps;
                s.app.uptime_secs = s.app.uptime_secs.saturating_add(1);
                s.app.session_down_bytes = s.app.session_down_bytes.saturating_add(proxy_bps);
            });
            let active = rt.frame(1.0 / 60.0);
            assert!(
                !active,
                "{size_label}: rate text change ({proxy_bps} / {direct_bps}) must land instantly with 0 spring frames"
            );
        }
        assert_eq!(
            crate::chart::traffic_chart_build_count(),
            0,
            "{size_label}: high-frequency rate text / uptime updates must not rebuild traffic_chart"
        );

        let (x60, y60) = rt.find("win-60s").expect("win-60s present");
        rt.pointer_down(x60, y60);
        rt.pointer_up(x60, y60);
        for _ in 0..30 {
            if !rt.frame(1.0 / 60.0) {
                break;
            }
        }
        assert_eq!(
            rt.state.app.traffic_window,
            meowoo_model::TrafficWindow::Seconds60
        );
        assert!(
            crate::chart::traffic_chart_build_count() >= 1,
            "{size_label}: switching to 60s must rebuild chart"
        );

        crate::chart::reset_traffic_chart_build_count();
        let (x5m, y5m) = rt.find("win-5m").expect("win-5m present");
        rt.pointer_down(x5m, y5m);
        rt.pointer_up(x5m, y5m);
        for _ in 0..30 {
            if !rt.frame(1.0 / 60.0) {
                break;
            }
        }
        assert_eq!(
            rt.state.app.traffic_window,
            meowoo_model::TrafficWindow::Minutes5
        );
        assert_eq!(
            crate::chart::traffic_chart_build_count(),
            1,
            "{size_label}: switching back to 5m should rebuild chart exactly once (even while seg indicator animates)"
        );

        // Measure direct column anchor & unit gaps across full BackendEvent::Traffic B/s <-> KB/s <-> MB/s jumps.
        let find_rect = |rt: &Runtime<UiState>, key: &str| -> [f32; 4] {
            rt.elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some(key))
                .unwrap_or_else(|| panic!("{size_label}: missing element key '{key}'"))
                .rect
        };
        let card_rect = find_rect(&rt, "ov-traffic-card");
        let baseline_direct_x = find_rect(&rt, "ov-direct-col")[0];

        let samples: &[(u64, u64)] = &[
            (8, 5),
            (42, 512),
            (966_656, 65_536),
            (13_002_342, 840_704),
            (134_637_158, 10_328_474),
            (900_000_000, 120_000_000),
            (655_360, 49_152),
            (3_586_130, 319_488),
        ];

        for &(down_bps, up_bps) in samples {
            rt.update(|s, _| {
                s.app
                    .apply_event(BackendEvent::Traffic(meowoo_model::TrafficSample {
                        down: down_bps,
                        up: up_bps,
                        down_total: s.app.session_down_bytes.saturating_add(down_bps),
                        up_total: s.app.session_up_bytes.saturating_add(up_bps),
                    }));
            });
            // Check IMMEDIATELY on the very first 60fps frame (no settle loop!).
            let active = rt.frame(1.0 / 60.0);
            assert!(
                !active,
                "{size_label}: Traffic sample ({down_bps}/{up_bps}) must land without triggering layout springs"
            );

            let p_num = find_rect(&rt, "ov-proxy-num");
            let p_unit = find_rect(&rt, "ov-proxy-unit");
            let d_col = find_rect(&rt, "ov-direct-col");
            let d_num = find_rect(&rt, "ov-direct-num");
            let d_unit = find_rect(&rt, "ov-direct-unit");

            let p_gap = p_unit[0] - (p_num[0] + p_num[2]);
            let d_gap = d_unit[0] - (d_num[0] + d_num[2]);
            assert!(
                (p_gap - 6.0).abs() <= 1.2,
                "{size_label} ({down_bps}): proxy num->unit gap drifted to {p_gap:.2}pt (num={p_num:?}, unit={p_unit:?})"
            );
            assert!(
                (d_gap - 6.0).abs() <= 1.2,
                "{size_label} ({up_bps}): direct num->unit gap drifted to {d_gap:.2}pt (num={d_num:?}, unit={d_unit:?})"
            );
            assert!(
                (d_col[0] - baseline_direct_x).abs() <= 0.5,
                "{size_label} ({down_bps}/{up_bps}): direct column jumped horizontally from {baseline_direct_x:.2} to {:.2}",
                d_col[0]
            );
            assert!(
                d_unit[0] + d_unit[2] <= card_rect[0] + card_rect[2] - 292.0,
                "{size_label} ({down_bps}/{up_bps}): direct rate ({d_unit:?}) overflowed into right stats column (card={card_rect:?})"
            );
        }
    }
}

#[test]
fn stats_split_keeps_sampled_totals_after_close_and_marks_live_domain_scope() {
    use meowoo_model::{
        CivilDate, ConnectionEntry, ConnectionsSnapshot, OutboundMode, TrafficLedger,
        TrafficSampler, WeightedConnectionSampleOutcome,
    };
    let (mut rt, _) = make_runtime(Page::Stats);
    let ts = CivilDate::try_new(2026, 12, 25).unwrap().start_local_secs() as u64 - 8 * 3600 + 60;
    let mut conn = ConnectionEntry {
        id: "open".into(),
        chains: vec!["DIRECT".into()],
        download: 2 * 1024 * 1024,
        ..Default::default()
    };
    conn.metadata.process = "LocalBrowser".into();
    conn.metadata.host = "active.example".into();
    let snap = ConnectionsSnapshot {
        download_total: conn.download,
        connections: vec![
            conn,
            ConnectionEntry {
                id: "block".into(),
                chains: vec!["REJECT".into()],
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let mut sampler = TrafficSampler::new();
    let WeightedConnectionSampleOutcome::Complete(sample) =
        sampler.sample_connections_weighted(&snap, OutboundMode::Rule, None)
    else {
        panic!("sample should be attributable");
    };
    let mut ledger = TrafficLedger::default();
    ledger.record_sample(ts, sample, None, 1, Default::default(), 8 * 3600);
    rt.update(|s, _| {
        s.app.stats.split_by_range.clear();
        s.app.traffic_accounting =
            ledger.summarize_with_local_time(ts, &s.app.settings, |_| 8 * 3600);
        s.app.connections = snap;
    });
    rt.frame(0.1);
    assert!(
        texts_under_key(&rt, "stats-retention-note")
            .join("")
            .contains("UTC+08:00")
    );
    assert!(texts_under_key(&rt, "stats-split-bar-chart").contains(&"12/25".to_owned()));
    let active = texts_under_key(&rt, "stats-active-connections").join("");
    assert!(active.contains("当前活跃连接 2 条") && active.contains("拦截标记 1 条"));
    assert!(active.contains("未记录"));
    click_key(&mut rt, "stats-rank-domain", 0.2);
    let title = texts_under_key(&rt, "stats-rank-scope").join("");
    assert!(title.contains("域名仅实时显示"));
    click_key(&mut rt, "stats-range-30d", 0.3);
    assert_eq!(texts_under_key(&rt, "stats-rank-scope").join(""), title);
    assert_eq!(
        texts_under_key(&rt, "stats-active-connections").join(""),
        active
    );
    assert!(texts_under_key(&rt, "stats-split-rank-card").contains(&"active.example".to_owned()));
    let total = texts_under_key(&rt, "stats-kpi-total");
    assert!(!total.join("").contains("新建"));
    rt.update(|s, _| s.app.connections.connections.clear());
    rt.frame(0.4);
    assert_eq!(texts_under_key(&rt, "stats-kpi-total"), total);
    assert!(
        texts_under_key(&rt, "stats-rank-empty")
            .join("")
            .contains("没有活跃连接")
    );
    assert!(
        !texts_under_key(&rt, "stats-split-rank-card")
            .join("")
            .contains("前 0 项")
    );
    click_key(&mut rt, "stats-rank-history", 0.5);
    assert!(texts_under_key(&rt, "stats-rank-row-0").contains(&"LocalBrowser".to_owned()));
    assert!(
        texts_under_key(&rt, "stats-rank-scope")
            .join("")
            .contains("采样覆盖 1 个本地日")
    );
    assert!(
        !texts_under_key(&rt, "stats-rank-row-0")
            .join("")
            .contains("连接")
    );
}

#[test]
fn stats_domain_consent_is_explicit_and_follows_confirmed_ledger_state() {
    let (mut rt, commands) = make_runtime(Page::Stats);
    click_key(&mut rt, "stats-rank-domain", 0.1);
    assert!(
        texts_under_key(&rt, "stats-domain-history")
            .join("")
            .contains("开启域名历史")
    );
    click_key(&mut rt, "stats-domain-history", 0.2);
    assert!(
        commands
            .try_iter()
            .any(|c| c == UiCommand::SetDomainHistory(true))
    );
    assert!(!rt.state.app.traffic_accounting.domain_history_enabled);
    rt.update(|s, _| s.app.traffic_accounting.domain_history_enabled = true);
    rt.frame(0.3);
    assert!(
        texts_under_key(&rt, "stats-domain-history")
            .join("")
            .contains("关闭并清空")
    );
    click_key(&mut rt, "stats-rank-live", 0.4);
    click_key(&mut rt, "stats-rank-history", 0.5);
    assert_eq!(rt.state.app.stats.rank_dim, StatsRankDimension::Domain);
    click_key(&mut rt, "stats-domain-history", 0.6);
    assert!(
        commands
            .try_iter()
            .any(|c| c == UiCommand::SetDomainHistory(false))
    );
}

#[test]
fn stats_domain_rank_admits_a_late_large_host_and_marks_only_truncated_history() {
    use meowoo_model::{
        SECS_PER_DAY, TrafficLedger, TrafficSampler, WeightedConnectionSampleOutcome,
    };

    let now = 20_000 * SECS_PER_DAY;
    let snap = ConnectionsSnapshot {
        download_total: 10_064,
        connections: (0..=64)
            .map(|i| ConnectionEntry {
                id: format!("{i:02}"),
                metadata: ConnectionMetadata {
                    host: format!("site{i}.example"),
                    process: "Browser".into(),
                    ..Default::default()
                },
                chains: vec!["DIRECT".into()],
                download: if i == 64 { 10_000 } else { 1 },
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    };
    let mut ledger = TrafficLedger::default();
    ledger.set_domain_history(true);
    let WeightedConnectionSampleOutcome::Complete(sample) =
        TrafficSampler::new().sample_with_history(&snap, OutboundMode::Rule, None, true)
    else {
        panic!("unexpected fallback");
    };
    ledger.record_sample(now, sample, None, 1, Default::default(), 0);
    let summary = ledger.summarize(now + SECS_PER_DAY, &[], None);
    let ranks = &summary.sampled_rankings[&StatsRange::Days7];
    assert_eq!(ranks.domains.sampled_bytes, 10_063);
    assert_eq!(ranks.domains.items[0].bytes, 10_000);
    assert_eq!(ranks.apps.sampled_bytes, 10_064);
    assert_eq!(summary.last_7d.direct_down, 10_064);
    let (mut rt, _) = make_runtime(Page::Stats);
    rt.update(|s, _| {
        s.app.stats.split_by_range.clear();
        s.app.stats.range = StatsRange::Days7;
        s.app.traffic_accounting = summary;
    });
    rt.frame(0.1);
    let scope = |rt: &Runtime<UiState>| texts_under_key(rt, "stats-rank-scope").join("");
    assert!(!scope(&rt).contains("截断"));
    click_key(&mut rt, "stats-rank-domain", 0.2);
    assert!(texts_under_key(&rt, "stats-rank-row-0").contains(&"site64.example".to_owned()));
    assert!(scope(&rt).contains("每日最多 64 项，排行已截断"));
    click_key(&mut rt, "stats-range-today", 0.3);
    assert!(!scope(&rt).contains("截断"));
    click_key(&mut rt, "stats-range-7d", 0.4);
    click_key(&mut rt, "stats-rank-live", 0.5);
    assert!(!scope(&rt).contains("截断"));
}

#[test]
fn stats_dense_ranges_group_equal_local_day_spans_and_label_each_start() {
    use meowoo_model::{CivilDate, TrafficLedger, TrafficSplitBytes};
    let (mut rt, _) = make_runtime(Page::Stats);
    let mut ledger = TrafficLedger::default();
    let local = 8 * 3600;
    let first = CivilDate::try_new(2026, 12, 2).unwrap().start_local_secs() as u64 - local + 60;
    for day in [0, 1, 2, 3, 4, 5, 6, 7, 29] {
        ledger.record_delta(
            first + day * 86400,
            TrafficSplitBytes {
                direct_up: 2,
                proxy_down: 1,
                ..Default::default()
            },
            None,
        );
    }
    rt.update(|s, _| {
        s.app.stats.split_by_range.clear();
        s.app.traffic_accounting =
            ledger.summarize_with_local_time(first + 29 * 86400, &s.app.settings, |_| local as i32);
    });
    rt.frame(0.1);
    click_key(&mut rt, "stats-range-30d", 0.2);
    let period = rt.state.app.resolved_split_period();
    assert_eq!(period.total_bytes, 27);
    assert_eq!(
        period
            .buckets
            .iter()
            .map(|b| b.proxy_bytes)
            .collect::<Vec<_>>(),
        [5, 3, 0, 0, 0, 1]
    );
    assert_eq!(period.buckets[0].label, "12/02");
    assert_eq!(period.buckets[5].label, "12/27");
    assert!(
        texts_under_key(&rt, "stats-split-bar-card")
            .join("")
            .contains("每柱 5 天，标首日")
    );
    click_key(&mut rt, "stats-range-90d", 0.3);
    let period = rt.state.app.resolved_split_period();
    assert_eq!(
        period
            .buckets
            .iter()
            .map(|b| b.direct_bytes)
            .collect::<Vec<_>>(),
        [0, 0, 0, 0, 16, 2]
    );
    assert_eq!(period.buckets[4].label, "12/02");
    assert!(
        texts_under_key(&rt, "stats-split-bar-card")
            .join("")
            .contains("每柱 15 天，标首日")
    );
}

#[test]
fn stats_reset_zone_is_validated_pinned_persisted_and_visible_at_month_end() {
    use meowoo_model::{CivilDate, TrafficLedger};
    let (mut rt, commands, events) = make_event_runtime(Page::Stats);
    click_key(&mut rt, "stats-tab-usage", 0.1);
    click_key(&mut rt, "stats-sub-backup-local", 0.2);
    click_key(&mut rt, "stats-usage-settings-btn", 0.3);
    assert!(rt.find("stats-modal-zone-in").is_some());
    assert_eq!(rt.state.stats_modal_zone_edit.text, "+00:00");
    rt.update(|s, _| s.stats_modal_zone_edit.replace_text("+14:15"));
    rt.frame(0.4);
    click_key(&mut rt, "stats-modal-save", 0.5);
    assert!(rt.state.stats_config_modal_open);
    assert!(
        texts_under_key(&rt, "stats-modal-error")
            .join("")
            .contains("时区")
    );
    assert!(commands.try_recv().is_err());
    rt.update(|s, _| {
        s.stats_modal_zone_edit.replace_text("+05:45");
        s.stats_modal_reset_edit.replace_text("31");
    });
    rt.frame(0.6);
    click_key(&mut rt, "stats-modal-save", 0.7);
    rt.update(|s, _| confirm_usage_save(s, &commands, &events, "backup-local", false));
    let saved = rt.state.app.settings.clone();
    let cfg = saved.usage_estimate_for(Some("backup-local"));
    assert_eq!(cfg.reset_offset.to_string(), "UTC+05:45");
    assert_eq!(
        saved
            .usage_estimate_for(Some("nebula"))
            .reset_offset
            .to_string(),
        "UTC+00:00"
    );
    let now = CivilDate::try_new(2026, 2, 28).unwrap().start_local_secs() as u64 - 345 * 60 + 60;
    rt.update(|s, _| {
        s.app.stats.usage_telemetry_by_sub.clear();
        s.app.traffic_accounting = TrafficLedger::default().summarize_with_settings(now, &saved);
    });
    rt.frame(0.8);
    assert!(
        texts_under_key(&rt, "stats-cycle-meta")
            .join("")
            .contains("UTC+05:45")
    );
    assert_eq!(
        texts_under_key(&rt, "stats-curve-today-axis"),
        ["今天 02/28 · 第 1 天"]
    );
    assert_eq!(
        texts_under_key(&rt, "stats-curve-range-axis")[1],
        "下次重置 03/31 · UTC+05:45"
    );
    click_key(&mut rt, "stats-usage-settings-btn", 0.9);
    assert_eq!(rt.state.stats_modal_zone_edit.text, "+05:45");
}

#[test]
fn page_shortcuts_follow_sidebar_order_and_keep_aliases() {
    let (mut rt, _commands) = make_runtime(Page::Settings);
    for (key, page) in [
        ('1', Page::Overview),
        ('2', Page::Proxies),
        ('3', Page::Connections),
        ('4', Page::Stats),
        ('5', Page::Rules),
        ('6', Page::Dns),
        ('7', Page::Logs),
        ('8', Page::Settings),
        ('o', Page::Overview),
        (',', Page::Settings),
    ] {
        rt.update(|s, tx| {
            let event = KeyEvent {
                key: Key::Command(key),
                mods: Mods::default(),
            };
            assert!(on_key(s, &event, tx));
            assert_eq!(s.app.page, page);
        });
    }
}

#[test]
fn stats_page_split_tab_ranges_ranks_retention_no_export_and_empty_state() {
    let (mut rt, _cmd_rx) = make_runtime(Page::Overview);

    click_key(&mut rt, "nav-Stats", 0.05);
    assert_eq!(rt.state.app.page, Page::Stats);
    assert!(rt.find("page-Stats").is_some());

    rt.update(|s, _| s.go(Page::Overview));
    rt.frame(0.10);
    rt.update(|s, tx| {
        let handled = on_key(
            s,
            &KeyEvent {
                key: Key::Command('4'),
                mods: Mods::default(),
            },
            tx,
        );
        assert!(handled);
    });
    rt.frame(0.15);
    assert_eq!(rt.state.app.page, Page::Stats);

    for required in [
        "stats-tab-split",
        "stats-tab-usage",
        "stats-retention-note",
        "stats-kpi-total",
        "stats-kpi-proxy",
        "stats-kpi-direct",
        "stats-kpi-unclassified",
        "stats-split-bar-chart",
        "stats-split-donut-chart",
        "stats-donut-proxy",
        "stats-donut-direct",
        "stats-donut-unclassified",
        "stats-split-rank-card",
        "stats-rank-row-0",
    ] {
        assert!(
            rt.find(required).is_some(),
            "expected split-tab element '{required}' to render"
        );
    }

    assert!(rt.find("stats-export").is_none());
    assert!(rt.find("stats-export-btn").is_none());

    for (idx, (key, expected)) in [
        ("stats-range-today", StatsRange::Today),
        ("stats-range-30d", StatsRange::Days30),
        ("stats-range-90d", StatsRange::Days90),
        ("stats-range-7d", StatsRange::Days7),
    ]
    .into_iter()
    .enumerate()
    {
        click_key(&mut rt, key, 0.20 + idx as f64 * 0.05);
        assert_eq!(rt.state.app.stats.range, expected);
        assert!(rt.find("stats-split-bar-chart").is_some());
    }

    rt.wheel(640.0, 420.0, -240.0);
    rt.frame(0.45);
    for (idx, (key, expected)) in [
        ("stats-rank-domain", StatsRankDimension::Domain),
        ("stats-rank-rule", StatsRankDimension::Rule),
        ("stats-rank-node", StatsRankDimension::Node),
        ("stats-rank-app", StatsRankDimension::App),
    ]
    .into_iter()
    .enumerate()
    {
        click_key(&mut rt, key, 0.50 + idx as f64 * 0.05);
        assert_eq!(rt.state.app.stats.rank_dim, expected);
        assert!(rt.find("stats-rank-row-0").is_some());
    }

    rt.update(|s, _| {
        s.app.stats.split_by_range.clear();
        s.app.traffic_accounting = Default::default();
        s.app.connections.connections.clear();
    });
    rt.frame(0.75);
    assert!(rt.find("stats-split-empty").is_some());
    assert!(rt.find("stats-kpi-row").is_none());
}

#[test]
fn stats_usage_compares_same_name_plans_without_switching_the_active_subscription() {
    let (mut rt, commands) = make_runtime(Page::Stats);
    rt.update(|s, _| {
        for sub in &mut s.app.settings.subscriptions {
            sub.name = "同名套餐".into();
        }
    });
    rt.frame(0.01);
    click_key(&mut rt, "stats-tab-usage", 0.05);
    click_key(&mut rt, "stats-sub-backup-local", 0.10);
    assert!(commands.try_recv().is_err());
    assert_eq!(rt.state.app.active_subscription().unwrap().id, "nebula");
    assert_eq!(
        rt.state.app.stats_target_subscription().unwrap().id,
        "backup-local"
    );
    let active = texts_under_key(&rt, "stats-sub-nebula");
    let backup = texts_under_key(&rt, "stats-sub-backup-local");
    assert!(active.iter().any(|text| text == "同名套餐 · 1"));
    assert!(active.iter().any(|text| text == "使用中"));
    assert!(!active.iter().any(|text| text == "正在查看"));
    assert!(backup.iter().any(|text| text == "同名套餐 · 2"));
    assert!(backup.iter().any(|text| text == "正在查看"));
    assert!(!backup.iter().any(|text| text == "使用中"));
    assert_eq!(
        texts_under_key(&rt, "stats-plan-balance-backup-local"),
        ["剩余 36.00 GB"]
    );
    assert_eq!(
        rt.state
            .app
            .resolved_stats_usage()
            .budget_label()
            .as_deref(),
        Some("约 4 天用完 · 3 GB/天")
    );
    assert_eq!(
        rt.state
            .app
            .popover_snapshot()
            .resolved_active_subscription_usage()
            .budget_label(),
        rt.state
            .app
            .resolved_active_subscription_usage()
            .budget_label()
    );
    let primary_bytes = rt
        .state
        .app
        .resolved_active_subscription_usage()
        .remaining_bytes
        .unwrap();
    assert_eq!(
        texts_under_key(&rt, "stats-plan-balance-nebula"),
        [format!(
            "剩余 {}",
            meowoo_model::format::format_bytes(primary_bytes)
        )]
    );
    let advice = texts_under_key(&rt, "stats-usage-budget").join("");
    assert!(
        advice.contains("约 4 天用完")
            && advice.contains("余下 12 天")
            && advice.contains("每天可用约 3 GB")
    );
    let note = texts_under_key(&rt, "stats-usage-budget-note").join("");
    assert!(note.contains("本机估算") && note.contains("其他设备"));
    click_key(&mut rt, "stats-usage-settings-btn", 0.2);
    assert!(
        texts_under_key(&rt, "stats-usage-modal")
            .join("")
            .contains("同名套餐 · 2")
    );
    assert!(commands.try_recv().is_err());
}

#[test]
fn stats_demo_calibration_previews_each_crossing_only_once_without_a_backend() {
    let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
    app.page = Page::Stats;
    app.stats.tab = StatsTab::Usage;
    app.stats.selected_subscription_id = Some("backup-local".into());
    let mut rt = Runtime::new(
        UiState::new(app, None),
        shell::view,
        (1280.0, 820.0),
        Env::new(true, 2.0),
    );
    rt.frame(0.0);
    for (i, (amount, level, message)) in [
        ("184", ToastLevel::Warning, "90%"),
        ("188", ToastLevel::Success, "已校准"),
        ("206", ToastLevel::Error, "超出"),
    ]
    .into_iter()
    .enumerate()
    {
        rt.update(|s, _| {
            s.app.toast = None;
            s.stats_calibrate_edit.replace_text(amount);
        });
        rt.frame(i as f64 + 0.1);
        click_key(&mut rt, "stats-calibrate-btn", i as f64 + 0.2);
        let notice = rt.state.app.toast.as_ref().expect("calibration notice");
        assert_eq!(notice.level, level);
        assert!(notice.title.contains(message));
    }
    assert!(
        texts_under_key(&rt, "stats-usage-budget")
            .join("")
            .contains("已超额")
    );
}

fn confirm_usage_save(
    ui: &mut UiState,
    commands: &mpsc::Receiver<UiCommand>,
    events: &mpsc::SyncSender<BackendEvent>,
    target: &str,
    clear: bool,
) {
    let UiCommand::SaveUsagePreferences {
        request_id,
        subscription_id,
        preferences,
    } = commands.try_recv().unwrap()
    else {
        panic!("usage preferences")
    };
    assert!(commands.try_recv().is_err());
    assert_eq!(subscription_id, target);
    assert_eq!(preferences.is_none(), clear);
    let mut settings = ui.app.settings.clone();
    let cfg = settings.usage_estimate_mut(Some(target));
    if let Some(prefs) = preferences {
        prefs
            .apply_to(cfg, ui.app.traffic_accounting.as_of_unix)
            .unwrap();
    } else {
        cfg.quota_bytes = None;
        cfg.calibration = None;
        settings.prune_default_usage_estimate(Some(target));
    }
    events
        .send(BackendEvent::Settings(Box::new(settings)))
        .unwrap();
    events
        .send(BackendEvent::UsagePreferencesSaved {
            request_id,
            subscription_id,
            result: Ok(()),
        })
        .unwrap();
    assert!(ui.drain_backend_events());
}

#[test]
fn usage_save_failure_preserves_draft_and_ignores_late_receipts() {
    let (mut rt, commands, events) = make_event_runtime(Page::Stats);
    let ui = &mut rt.state;
    ui.open_stats_usage_modal();
    let before = ui.app.settings.clone();
    ui.stats_modal_quota_edit.replace_text("777");
    ui.save_stats_usage_modal();
    let UiCommand::SaveUsagePreferences {
        request_id,
        subscription_id,
        ..
    } = commands.try_recv().unwrap()
    else {
        panic!("missing usage save")
    };
    assert_eq!(ui.app.settings, before);
    events
        .send(BackendEvent::UsagePreferencesSaved {
            request_id,
            subscription_id: subscription_id.clone(),
            result: Err("磁盘满".into()),
        })
        .unwrap();
    ui.drain_backend_events();
    assert_eq!(ui.stats_modal_error.as_deref(), Some("磁盘满"));
    assert_eq!(ui.stats_modal_quota_edit.text, "777");
    ui.save_stats_usage_modal();
    events
        .send(BackendEvent::UsagePreferencesSaved {
            request_id,
            subscription_id,
            result: Ok(()),
        })
        .unwrap();
    ui.drain_backend_events();
    assert!(ui.stats_config_modal_open && ui.saving_usage());
    assert_eq!(ui.app.settings, before);
}

fn confirm_usage_calibration(rt: &mut Runtime<UiState>, id: &str, gb: u64, time: f64) {
    rt.update(|s, _| {
        let now = s.app.traffic_accounting.as_of_unix.max(1_796_390_400);
        let mut ledger = meowoo_model::TrafficLedger::default();
        ledger.calibrate_subscription(id, gb << 30, now);
        let summary = ledger.summarize_with_settings(now, &s.app.settings);
        s.app
            .apply_event(BackendEvent::TrafficAccounting(Box::new(summary)));
    });
    rt.frame(time);
}

#[test]
fn stats_page_usage_three_states_calibration_modal_and_once_per_cycle_alerts() {
    let (mut rt, cmd_rx, events) = make_event_runtime(Page::Stats);

    click_key(&mut rt, "stats-tab-usage", 0.05);
    assert_eq!(rt.state.app.stats.tab, StatsTab::Usage);

    assert_eq!(
        rt.state.app.resolved_stats_usage().source_state,
        UsageSourceState::ProviderData
    );
    assert!(rt.find("stats-usage-hero-card").is_some());
    assert!(rt.find("stats-usage-projection-chart").is_some());
    assert!(rt.find("stats-usage-breakdown-card").is_some());

    // One-click provider calibration dispatches a real remote sync probe (never fakes local success).
    rt.update(|s, _| {
        s.app.toast = None;
    });
    click_key(&mut rt, "stats-calibrate-btn", 0.10);
    assert_eq!(
        cmd_rx
            .try_recv()
            .expect("SyncSubscriptionUsage after provider calibration"),
        UiCommand::SyncSubscriptionUsage {
            request_id: rt.state.usage_sync.as_ref().unwrap().0,
            subscription_id: "nebula".into()
        }
    );
    assert!(
        cmd_rx.try_recv().is_err(),
        "provider calibration must not optimistically dispatch SaveUsagePreferences or CalibrateSubscriptionUsage"
    );
    assert!(
        rt.state.app.toast.is_none(),
        "provider calibration must not emit a fake local success toast before backend reply"
    );

    click_key(&mut rt, "stats-sub-backup-local", 0.15);
    let est = rt.state.app.resolved_stats_usage();
    assert_eq!(est.source_state, UsageSourceState::LocalEstimate);
    assert_eq!(
        est.alert_level,
        UsageAlertLevel::Warning { threshold_pct: 80 }
    );
    assert!(rt.find("stats-usage-alert-badge").is_some());
    assert!(rt.find("stats-calibrate-in").is_some());

    rt.update(|s, _| {
        s.stats_calibrate_edit.replace_text("-5");
        s.app.toast = None;
    });
    rt.frame(0.20);
    click_key(&mut rt, "stats-calibrate-btn", 0.25);
    assert!(rt.state.stats_calibrate_error.is_some());
    assert!(rt.find("stats-calibrate-err").is_some());
    assert!(cmd_rx.try_recv().is_err());

    // Only the backend can claim thresholds when the window is connected.
    rt.update(|s, _| {
        s.stats_calibrate_edit.replace_text("184");
    });
    rt.frame(0.30);
    click_key(&mut rt, "stats-calibrate-btn", 0.35);
    assert!(rt.state.stats_calibrate_error.is_none());
    assert_eq!(
        cmd_rx.try_recv().unwrap(),
        UiCommand::CalibrateSubscriptionUsage {
            subscription_id: "backup-local".into(),
            used_bytes: 184 << 30
        }
    );
    assert!(cmd_rx.try_recv().is_err());
    assert_eq!(rt.state.app.toast.as_ref().unwrap().level, ToastLevel::Info);
    assert_eq!(rt.state.app.toast.as_ref().unwrap().title, "校准请求已提交");
    assert_ne!(rt.state.app.resolved_stats_usage().used_bytes, 184 << 30);
    confirm_usage_calibration(&mut rt, "backup-local", 184, 0.36);
    assert_eq!(
        rt.state.app.resolved_stats_usage().alert_level,
        UsageAlertLevel::Warning { threshold_pct: 90 }
    );

    // Re-calibrating to 188 GB (94%) in the SAME cycle must NOT re-fire 80% or 90% alert toast.
    rt.update(|s, _| {
        s.app.toast = None;
        s.stats_calibrate_edit.replace_text("188");
    });
    rt.frame(0.40);
    click_key(&mut rt, "stats-calibrate-btn", 0.45);
    assert_eq!(
        cmd_rx.try_recv().unwrap(),
        UiCommand::CalibrateSubscriptionUsage {
            subscription_id: "backup-local".into(),
            used_bytes: 188 << 30
        }
    );
    assert!(cmd_rx.try_recv().is_err());
    confirm_usage_calibration(&mut rt, "backup-local", 188, 0.46);
    assert_eq!(rt.state.app.resolved_stats_usage().used_bytes, 188 << 30);

    rt.update(|s, _| {
        s.app.toast = None;
        s.stats_calibrate_edit.replace_text("206");
    });
    rt.frame(0.50);
    click_key(&mut rt, "stats-calibrate-btn", 0.55);
    assert_eq!(
        cmd_rx.try_recv().unwrap(),
        UiCommand::CalibrateSubscriptionUsage {
            subscription_id: "backup-local".into(),
            used_bytes: 206 << 30
        }
    );
    assert!(cmd_rx.try_recv().is_err());
    confirm_usage_calibration(&mut rt, "backup-local", 206, 0.56);
    assert!(
        texts_under_key(&rt, "stats-usage-remaining")
            .join("")
            .contains("已超出")
    );
    assert_eq!(
        rt.state.app.resolved_stats_usage().alert_level,
        UsageAlertLevel::Critical { threshold_pct: 100 }
    );

    click_key(&mut rt, "stats-usage-settings-btn", 0.60);
    assert!(rt.state.stats_config_modal_open);
    assert!(rt.find("stats-usage-modal").is_some());
    assert!(!switch_checked(&rt, "stats-modal-system-notifications"));
    click_key(&mut rt, "stats-modal-system-notifications", 0.61);
    click_key(&mut rt, "stats-thresh-80", 0.62);
    click_key(&mut rt, "stats-modal-alerts", 0.63);
    assert!(rt.find("stats-modal-system-notifications").is_none());
    click_key(&mut rt, "stats-modal-alerts", 0.64);
    assert!(switch_checked(&rt, "stats-modal-system-notifications"));

    rt.update(|s, _| {
        s.stats_modal_reset_edit.replace_text("35");
    });
    rt.frame(0.65);
    click_key(&mut rt, "stats-modal-save", 0.70);
    assert!(rt.state.stats_modal_error.is_some());
    assert!(rt.find("stats-modal-error").is_some());
    assert!(rt.state.stats_config_modal_open);

    rt.update(|s, _| {
        s.stats_modal_reset_edit.replace_text("15");
    });
    rt.frame(0.75);
    click_key(&mut rt, "stats-quota-preset-500", 0.80);
    click_key(&mut rt, "stats-modal-auto-mult", 0.85);
    click_key(&mut rt, "stats-modal-save", 0.90);
    assert!(rt.state.stats_config_modal_open);
    rt.update(|s, _| confirm_usage_save(s, &cmd_rx, &events, "backup-local", false));
    rt.frame(0.92);
    assert!(!rt.state.stats_config_modal_open);
    let saved_cfg = rt.state.app.settings.clone();
    let saved_est = saved_cfg.usage_estimate_for(Some("backup-local"));
    assert_eq!(saved_est.reset_day, 15);
    assert_eq!(saved_est.quota_bytes, Some(500 * 1_073_741_824));
    assert!(!saved_est.auto_parse_multiplier);
    assert!(saved_est.system_notifications_enabled);
    assert_eq!(saved_est.alert_thresholds_pct, vec![90, 100]);
    assert!(
        !saved_cfg
            .usage_estimate_for(Some("nebula"))
            .system_notifications_enabled
    );

    click_key(&mut rt, "stats-usage-settings-btn", 0.95);
    assert!(rt.state.stats_config_modal_open);
    assert!(switch_checked(&rt, "stats-modal-system-notifications"));
    rt.update(|s, tx| {
        let handled = on_key(
            s,
            &KeyEvent {
                key: Key::Escape,
                mods: Mods::default(),
            },
            tx,
        );
        assert!(handled);
    });
    rt.frame(1.0);
    assert!(!rt.state.stats_config_modal_open);

    click_key(&mut rt, "stats-usage-settings-btn", 1.05);
    click_key(&mut rt, "stats-modal-clear", 1.10);
    rt.update(|s, _| confirm_usage_save(s, &cmd_rx, &events, "backup-local", true));
    rt.frame(1.12);
    assert_eq!(
        rt.state.app.resolved_stats_usage().source_state,
        UsageSourceState::Unconfigured
    );
    assert!(rt.find("stats-usage-unset-card").is_some());
    assert!(rt.find("stats-unset-config-btn").is_some());
}

#[test]
fn stats_page_dark_light_and_sizes_have_no_overflow_clip_or_traffic_light_overlap() {
    for mode in [ThemePreference::Dark, ThemePreference::Light] {
        let is_dark = mode == ThemePreference::Dark;
        for (w, h) in [(1280.0, 820.0), (960.0, 640.0)] {
            let mut app = AppState::demo_fixture(mode, false);
            app.page = Page::Stats;
            let mut rt = Runtime::new(
                UiState::new(app, None),
                shell::view,
                (w, h),
                Env::new(is_dark, 2.0),
            );
            rt.frame(0.0);

            for key in [
                "page-Stats",
                "stats-kpi-total",
                "stats-kpi-unclassified",
                "stats-split-bar-card",
                "stats-split-donut-card",
                "stats-split-rank-card",
            ] {
                let ([x, _y, cw, ch], _) = rt
                    .presented(key)
                    .unwrap_or_else(|| panic!("{mode:?} {w}x{h}: missing {key}"));
                assert!(
                    x >= -0.5 && x + cw <= w + 0.5 && ch > 20.0,
                    "{mode:?} {w}x{h} {key}: invalid bounds [{x}, {cw}, {ch}]"
                );
            }

            rt.update(|s, _| {
                s.app.stats.tab = StatsTab::Usage;
                s.app.stats.selected_subscription_id = Some("backup-local".into());
            });
            rt.frame(0.05);
            for key in [
                "stats-usage-hero-card",
                "stats-usage-curve-card",
                "stats-usage-breakdown-card",
            ] {
                let ([x, _y, cw, ch], _) = rt
                    .presented(key)
                    .unwrap_or_else(|| panic!("{mode:?} {w}x{h}: missing {key}"));
                assert!(
                    x >= -0.5 && x + cw <= w + 0.5 && ch > 40.0,
                    "{mode:?} {w}x{h} {key}: invalid bounds [{x}, {cw}, {ch}]"
                );
            }

            rt.update(|s, _| s.open_stats_usage_modal());
            rt.frame(0.10);
            let ([mx, my, mw, mh], _) = rt
                .presented("stats-usage-modal")
                .unwrap_or_else(|| panic!("{mode:?} {w}x{h}: missing stats-usage-modal"));
            assert!(
                mx >= 0.0 && my >= 46.0 && mx + mw <= w + 0.5 && my + mh <= h + 0.5,
                "{mode:?} {w}x{h}: modal bounds [{mx}, {my}, {mw}, {mh}] overflow or collide with traffic lights"
            );
        }
    }
}

#[test]
fn stats_inactive_subscription_excludes_active_nodes_and_global_history() {
    use meowoo_model::{StatsUsageConfig, TrafficLedger, TrafficSplitBytes};
    let mut app = AppState::default();
    app.page = Page::Stats;
    app.stats.tab = StatsTab::Usage;
    app.settings.active_subscription_id = Some("active".into());
    app.stats.selected_subscription_id = Some("other".into());
    for id in ["active", "other"] {
        app.settings.subscriptions.push(SubscriptionMeta {
            id: id.into(),
            name: id.into(),
            kind: SubscriptionKind::LocalFile,
            ..Default::default()
        });
        *app.settings.usage_estimate_mut(Some(id)) = StatsUsageConfig {
            quota_bytes: Some(1 << 30),
            ..Default::default()
        };
    }
    let mut ledger = TrafficLedger::default();
    ledger.record_delta(
        1_796_390_400,
        TrafficSplitBytes {
            proxy_down: 1 << 29,
            ..Default::default()
        },
        Some("active"),
    );
    app.traffic_accounting = ledger.summarize_with_settings(1_796_390_400, &app.settings);
    app.connections.connections.push(ConnectionEntry {
        chains: vec!["Tokyo".into()],
        download: 1 << 28,
        ..Default::default()
    });
    assert_eq!(app.resolved_active_subscription_usage().used_bytes, 1 << 29);
    assert_eq!(app.resolved_stats_usage().used_bytes, 0);
    assert!(app.resolved_stats_usage().node_breakdown.is_empty());
    let mut runtime = Runtime::new(
        UiState::new(app, None),
        shell::view,
        (1280.0, 820.0),
        Env::new(true, 2.0),
    );
    runtime.frame(0.0);
    assert_eq!(texts_under_key(&runtime, "stats-usage-used-val"), ["0"]);
    ledger.calibrate_subscription("active", 900 * 1024 * 1024, 1_796_390_401);
    runtime.update(|s, _| {
        s.app.traffic_accounting = ledger.summarize_with_settings(1_796_390_401, &s.app.settings);
        let active = s.app.resolved_active_subscription_usage();
        let (threshold, notice) = active
            .take_usage_alert(s.app.settings.usage_estimate_mut(Some("active")))
            .expect("80% on the active plan");
        assert_eq!(threshold, 80);
        s.app.apply_event(BackendEvent::Toast(notice));
    });
    assert!(
        runtime
            .state
            .app
            .toast
            .as_ref()
            .is_some_and(|toast| toast.title.contains("80%"))
    );
    assert_eq!(runtime.state.app.resolved_stats_usage().used_bytes, 0);
}

#[test]
fn stats_live_traffic_accounting_drives_split_usage_and_once_per_cycle_backend_alerts() {
    use meowoo_model::{
        CivilDate, DailyTrafficBucket, SECS_PER_DAY, StatsUsageConfig, TrafficAccountingSummary,
        TrafficSplitBytes,
    };

    const GIB: u64 = 1_073_741_824;

    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(32);
    let bridge = UiBridge {
        command_tx: cmd_tx,
        event_rx: ev_rx,
        on_waker_ready: None,
        on_ready: None,
        on_quit: None,
    };

    let mut app = AppState::default();
    app.page = Page::Stats;
    app.settings.active_subscription_id = Some("live-sub".into());
    app.settings.subscriptions = vec![SubscriptionMeta {
        id: "live-sub".into(),
        name: "Live Self-Hosted".into(),
        kind: SubscriptionKind::LocalFile,
        ..SubscriptionMeta::default()
    }];
    *app.settings.usage_estimate_mut(Some("live-sub")) = StatsUsageConfig {
        quota_bytes: Some(100 * GIB),
        reset_day: 1,
        alerts_enabled: true,
        alert_thresholds_pct: vec![80, 90, 100],
        ..StatsUsageConfig::default()
    };

    let mut rt = Runtime::new(
        UiState::new(app, Some(bridge)),
        shell::view,
        (1280.0, 820.0),
        Env::new(true, 2.0),
    );
    rt.frame(0.0);
    assert!(rt.find("stats-split-empty").is_some());

    let dec18 = CivilDate::try_new(2026, 12, 18).expect("valid date");
    let dec18_epoch = dec18.to_unix_days() as u64;
    let acc_82 = TrafficAccountingSummary {
        as_of_unix: dec18_epoch * SECS_PER_DAY + 43_200,
        today: TrafficSplitBytes {
            proxy_up: 2 * GIB,
            proxy_down: 10 * GIB,
            direct_up: GIB,
            direct_down: 3 * GIB,
        },
        last_7d: TrafficSplitBytes {
            proxy_up: 12 * GIB,
            proxy_down: 70 * GIB,
            direct_up: 4 * GIB,
            direct_down: 16 * GIB,
        },
        daily_history: vec![DailyTrafficBucket {
            day_epoch: dec18_epoch,
            date: "2026-12-18".into(),
            split: TrafficSplitBytes {
                proxy_up: 12 * GIB,
                proxy_down: 70 * GIB,
                direct_up: 4 * GIB,
                direct_down: 16 * GIB,
            },
        }],
        ..TrafficAccountingSummary::default()
    };
    ev_tx
        .send(BackendEvent::TrafficAccounting(Box::new(acc_82.clone())))
        .expect("send live accounting");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    rt.frame(0.05);

    // Split tab now renders live backend traffic (no longer stuck on empty state).
    assert!(rt.find("stats-split-empty").is_none());
    assert!(rt.find("stats-kpi-total").is_some());
    assert!(rt.find("stats-split-bar-chart").is_some());

    // Only the resident claims thresholds. A raw snapshot never writes settings or replays a toast.
    assert!(rt.state.app.toast.is_none());
    assert!(cmd_rx.try_recv().is_err());
    let send_alert = |rt: &mut Runtime<UiState>| {
        let usage = rt.state.app.resolved_active_subscription_usage();
        let mut saved = rt.state.app.settings.clone();
        if let Some((_, toast)) = usage.take_usage_alert(saved.usage_estimate_mut(Some("live-sub")))
        {
            ev_tx.send(BackendEvent::Settings(Box::new(saved))).unwrap();
            ev_tx.send(BackendEvent::Toast(toast)).unwrap();
            rt.update(|s, _| assert!(s.drain_backend_events()));
        }
    };
    send_alert(&mut rt);
    let t80 = rt.state.app.toast.clone().expect("80% live alert toast");
    assert_eq!(t80.level, ToastLevel::Warning);
    assert!(t80.title.contains("80%"));
    assert!(cmd_rx.try_recv().is_err());
    assert_eq!(
        rt.state
            .app
            .settings
            .usage_estimate("live-sub")
            .unwrap()
            .fired_alerts_by_cycle["2026-12-01"],
        vec![80]
    );

    // Real billing cycle computed from as_of_unix (Dec 18 / 31 days -> NOT hardcoded elapsed=1 30x blowup!).
    let usage = rt.state.app.resolved_stats_usage();
    assert_eq!(usage.cycle_key, "2026-12-01");
    assert_eq!(usage.cycle_days, 31);
    assert_eq!(usage.elapsed_days, 18);
    assert_eq!(usage.used_bytes, 82 * GIB);
    assert!(
        usage.projected_end_bytes < 160 * GIB,
        "extrapolation must use real elapsed_days=18, got {}",
        usage.projected_end_bytes
    );

    // Second live update at 85% in the SAME cycle must NOT re-emit 80% toast.
    rt.update(|s, _| {
        s.app.toast = None;
    });
    let mut acc_85 = acc_82;
    acc_85.daily_history[0].split.proxy_down = 73 * GIB;
    ev_tx
        .send(BackendEvent::TrafficAccounting(Box::new(acc_85)))
        .expect("send second live accounting");
    rt.update(|s, _| {
        s.drain_backend_events();
    });
    send_alert(&mut rt);
    assert!(rt.state.app.toast.is_none());
    assert!(cmd_rx.try_recv().is_err());

    // Rolling into a new billing cycle (2027-01-05) allows 80% threshold to fire once again.
    let jan5_epoch = CivilDate::try_new(2027, 1, 5)
        .expect("valid date")
        .to_unix_days() as u64;
    let acc_next_cycle = TrafficAccountingSummary {
        as_of_unix: jan5_epoch * SECS_PER_DAY + 43_200,
        daily_history: vec![DailyTrafficBucket {
            day_epoch: jan5_epoch,
            date: "2027-01-05".into(),
            split: TrafficSplitBytes {
                proxy_up: 10 * GIB,
                proxy_down: 71 * GIB,
                ..TrafficSplitBytes::default()
            },
        }],
        ..TrafficAccountingSummary::default()
    };
    ev_tx
        .send(BackendEvent::TrafficAccounting(Box::new(acc_next_cycle)))
        .expect("send next cycle accounting");
    rt.update(|s, _| {
        s.drain_backend_events();
    });
    assert!(rt.state.app.toast.is_none());
    send_alert(&mut rt);
    assert!(cmd_rx.try_recv().is_err());
    let next_toast = rt
        .state
        .app
        .toast
        .clone()
        .expect("new cycle 80% alert fires once");
    assert_eq!(next_toast.level, ToastLevel::Warning);
    assert!(next_toast.title.contains("80%"));
}

#[test]
fn stats_toggling_auto_multiplier_after_calibration_preserves_used_and_future_delta() {
    const GIB: u64 = 1_073_741_824;

    let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
    app.page = Page::Stats;
    let mut rt = Runtime::new(
        UiState::new(app, None),
        shell::view,
        (1280.0, 820.0),
        Env::new(true, 2.0),
    );
    rt.frame(0.0);
    click_key(&mut rt, "stats-tab-usage", 0.05);
    click_key(&mut rt, "stats-sub-backup-local", 0.10);

    rt.update(|s, _| {
        s.stats_calibrate_edit.replace_text("170");
    });
    rt.frame(0.15);
    click_key(&mut rt, "stats-calibrate-btn", 0.20);
    assert_eq!(rt.state.app.resolved_stats_usage().used_bytes, 170 * GIB);

    // Toggle auto_parse_multiplier OFF via modal -> used_bytes must remain 170 GB (no jump/drop).
    click_key(&mut rt, "stats-usage-settings-btn", 0.25);
    click_key(&mut rt, "stats-modal-auto-mult", 0.30);
    click_key(&mut rt, "stats-modal-save", 0.35);
    assert_eq!(
        rt.state.app.resolved_stats_usage().used_bytes,
        170 * GIB,
        "toggling auto_parse_multiplier after calibration must not jump or drop used_bytes"
    );

    // Add 5 GB raw traffic on a 2x node (now billed at 1x because auto-parse is OFF) -> must add 5 GB, NOT be swallowed!
    rt.update(|s, _| {
        if let Some(tel) = s.app.stats.usage_telemetry_by_sub.get_mut("backup-local") {
            tel.node_raw_bytes[0].1 += 5 * GIB;
        }
    });
    assert_eq!(
        rt.state.app.resolved_stats_usage().used_bytes,
        175 * GIB,
        "future traffic after toggling auto_parse_multiplier off must accumulate without being swallowed"
    );
}

#[test]
fn stats_modal_pinned_target_aborts_cleanly_if_subscription_deleted_in_background() {
    let (mut rt, cmd_rx) = make_runtime(Page::Stats);
    click_key(&mut rt, "stats-tab-usage", 0.05);
    click_key(&mut rt, "stats-sub-backup-local", 0.10);

    click_key(&mut rt, "stats-usage-settings-btn", 0.15);
    assert_eq!(
        rt.state.stats_modal_target_sub_id.as_deref(),
        Some("backup-local")
    );

    rt.update(|s, _| {
        s.app
            .settings
            .subscriptions
            .retain(|sub| sub.id != "backup-local");
    });
    rt.frame(0.20);

    // Clicking Save must abort cleanly without writing to `nebula`.
    click_key(&mut rt, "stats-quota-preset-500", 0.25);
    click_key(&mut rt, "stats-modal-save", 0.30);
    assert!(!rt.state.stats_config_modal_open);
    assert!(
        rt.state
            .app
            .settings
            .usage_estimate_for(Some("nebula"))
            .quota_bytes
            .is_none(),
        "deleting pinned modal target must never corrupt another subscription"
    );
    assert!(cmd_rx.try_recv().is_err());
}

#[test]
fn overview_redesign_layout_today_stats_usage_ring_and_stats_navigation() {
    for theme in [ThemePreference::Dark, ThemePreference::Light] {
        for (size_label, size) in [("1280x820", (1280.0, 820.0)), ("960x640", (960.0, 640.0))] {
            let label = format!("ov-redesign-{theme:?}-{size_label}");
            let mut app = AppState::demo_fixture(theme, false);
            app.page = Page::Overview;
            app.settings.active_subscription_id = Some("backup-local".into());

            let mut rt = Runtime::new(
                UiState::new(app, None),
                shell::view,
                size,
                Env::new(theme == ThemePreference::Dark, 2.0),
            );
            rt.frame(0.0);

            for key in [
                "ov-traffic-card",
                "ov-proxy-col",
                "ov-direct-col",
                "ov-traffic-chart",
                "ov-today-cell",
                "ov-today-total",
                "ov-today-ratio-bar",
                "ov-today-proxy",
                "ov-today-direct",
                "ov-conn-cell",
                "ov-mem-cell",
                "ov-mid-row",
                "ov-exit-card",
                "ov-usage-card",
                "ov-usage-ring",
                "ov-usage-source-badge",
                "ov-usage-go-stats",
                "ov-usage-amount",
                "ov-bottom-row",
                "ov-top-hosts-card",
                "ov-host-row-0",
                "ov-host-route-0",
                "ov-rule-hits-card",
                "ov-rule-row-0",
            ] {
                assert!(
                    rt.find(key).is_some(),
                    "{label}: expected redesigned overview key '{key}' to be present"
                );
            }

            assert_eq!(
                texts_under_key(&rt, "ov-usage-source-badge"),
                vec!["本地估算"],
                "{label}: active local-estimate subscription must show '本地估算' badge"
            );

            assert_eq!(texts_under_key(&rt, "ov-host-route-0"), vec!["代理"]);
            assert_eq!(texts_under_key(&rt, "ov-host-route-3"), vec!["直连"]);
            assert_eq!(texts_under_key(&rt, "ov-host-route-4"), vec!["拦截"]);
            let rule_texts = texts_under_key(&rt, "ov-rule-hits-card");
            assert!(
                rule_texts
                    .iter()
                    .any(|t| t.contains("当前活跃连接 · 按连接数")),
                "{label}: rule hits card must indicate today's connection-count basis: {rule_texts:?}"
            );
            assert!(
                rule_texts.iter().any(|t| t.contains("1,310 次")),
                "{label}: rule hits card must display today's connection counts: {rule_texts:?}"
            );

            click_key(&mut rt, "ov-usage-go-stats", 0.05);
            assert_eq!(
                rt.state.app.page,
                Page::Stats,
                "{label}: expected Page::Stats"
            );
            assert_eq!(
                rt.state.app.stats.tab,
                meowoo_model::StatsTab::Usage,
                "{label}: expected StatsTab::Usage"
            );
            assert_eq!(
                rt.state.app.stats.selected_subscription_id.as_deref(),
                Some("backup-local"),
                "{label}: stats usage jump must target the active subscription"
            );
            assert!(rt.find("page-Stats").is_some());
            assert!(rt.find("stats-usage-view").is_some());
        }
    }

    let mut unset_app = AppState::demo_fixture(ThemePreference::Dark, false);
    unset_app.page = Page::Overview;
    unset_app.settings.active_subscription_id = Some("backup-local".into());
    unset_app.settings.remove_usage_estimate("backup-local");
    let mut rt = Runtime::new(
        UiState::new(unset_app, None),
        shell::view,
        (1280.0, 820.0),
        Env::new(true, 2.0),
    );
    rt.frame(0.0);
    assert_eq!(
        texts_under_key(&rt, "ov-usage-source-badge"),
        vec!["未设置"]
    );
    assert!(rt.find("ov-usage-setup-btn").is_some());
    click_key(&mut rt, "ov-usage-setup-btn", 0.05);
    assert_eq!(rt.state.app.page, Page::Stats);
    assert_eq!(rt.state.app.stats.tab, meowoo_model::StatsTab::Usage);
}

#[test]
fn subscription_usage_consistency_across_overview_menubar_settings_and_stats() {
    use meowoo_model::format::format_bytes;

    for (sub_id, expect_estimated) in [("nebula", false), ("backup-local", true)] {
        let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
        app.settings.active_subscription_id = Some(sub_id.into());
        app.stats.selected_subscription_id = Some(sub_id.into());

        let expected = app.resolved_active_subscription_usage();
        let expected_quota = expected.quota_bytes.expect("fixture sub has quota");
        let expected_full = format!(
            "{} / {}",
            format_bytes(expected.used_bytes),
            format_bytes(expected_quota)
        );
        let expected_used_gb = format!("{:.1}", expected.used_bytes as f64 / 1_073_741_824.0);

        let mut ov_rt = Runtime::new(
            UiState::new(app.clone(), None),
            shell::view,
            (1280.0, 820.0),
            Env::new(true, 2.0),
        );
        ov_rt.frame(0.0);
        assert_eq!(
            texts_under_key(&ov_rt, "ov-usage-amount"),
            vec![expected_full.clone()],
            "{sub_id}: Overview usage amount must match unified resolver"
        );
        assert_eq!(
            texts_under_key(&ov_rt, "ov-usage-source-badge"),
            vec![if expect_estimated {
                "本地估算"
            } else {
                "机场数据"
            }]
        );

        let mut mb_state = UiState::new(app.popover_snapshot(), None);
        mb_state.menubar_only = true;
        let mut mb_rt = Runtime::new(mb_state, shell::view, (380.0, 620.0), Env::new(true, 2.0));
        mb_rt.frame(0.0);
        let mb_quota_texts = texts_under_key(&mb_rt, "mb-sub-quota");
        assert!(
            mb_quota_texts
                .iter()
                .any(|t| t.contains(&expected_used_gb) && t.contains("200 GB")),
            "{sub_id}: Menubar quota ({mb_quota_texts:?}) must match unified used_bytes ({expected_used_gb} GB / 200 GB)"
        );
        assert_eq!(
            mb_rt.find("mb-sub-est-badge").is_some(),
            expect_estimated,
            "{sub_id}: Menubar estimation badge presence must match LocalEstimate state"
        );

        let mut set_app = app.clone();
        set_app.page = Page::Settings;
        let mut set_rt = Runtime::new(
            UiState::new(set_app, None),
            shell::view,
            (1280.0, 820.0),
            Env::new(true, 2.0),
        );
        set_rt.frame(0.0);
        let usage_key = format!("sub-usage-{sub_id}");
        let est_key = format!("sub-est-{sub_id}");
        assert_eq!(
            texts_under_key(&set_rt, &usage_key),
            vec![expected_full],
            "{sub_id}: Settings subscription row usage must match unified resolver"
        );
        assert_eq!(
            set_rt.find(&est_key).is_some(),
            expect_estimated,
            "{sub_id}: Settings estimation badge presence must match LocalEstimate state"
        );

        let mut st_app = app;
        st_app.page = Page::Stats;
        st_app.stats.tab = meowoo_model::StatsTab::Usage;
        let mut st_rt = Runtime::new(
            UiState::new(st_app, None),
            shell::view,
            (1280.0, 820.0),
            Env::new(true, 2.0),
        );
        st_rt.frame(0.0);
        let st_hero_texts = texts_under_key(&st_rt, "stats-usage-hero-card");
        assert!(
            st_hero_texts.iter().any(|t| t.contains(&expected_used_gb)),
            "{sub_id}: Stats hero card ({st_hero_texts:?}) must display unified used_bytes ({expected_used_gb})"
        );
        assert_eq!(
            texts_under_key(&st_rt, "stats-source-badge"),
            vec![if expect_estimated {
                "本地估算"
            } else {
                "机场数据"
            }]
        );
    }

    // Calibrating `backup-local` on Stats must synchronize identically across all 4 surfaces.
    let (mut rt, _cmd_rx) = make_runtime(Page::Stats);
    rt.update(|s, _| {
        s.app.settings.active_subscription_id = Some("backup-local".into());
        s.app.stats.tab = meowoo_model::StatsTab::Usage;
        s.app.stats.selected_subscription_id = Some("backup-local".into());
        s.stats_calibrate_edit.replace_text("155");
    });
    rt.frame(0.05);
    click_key(&mut rt, "stats-calibrate-btn", 0.10);

    confirm_usage_calibration(&mut rt, "backup-local", 155, 0.11);
    let cal_expected = format!(
        "{} / {}",
        format_bytes(155 * 1_073_741_824),
        format_bytes(200 * 1_073_741_824)
    );
    click_key(&mut rt, "nav-Overview", 0.15);
    assert_eq!(
        texts_under_key(&rt, "ov-usage-amount"),
        vec![cal_expected.clone()]
    );
    click_key(&mut rt, "nav-Settings", 0.20);
    assert_eq!(
        texts_under_key(&rt, "sub-usage-backup-local"),
        vec![cal_expected]
    );
    let mut mb_state = UiState::new(rt.state.app.popover_snapshot(), None);
    mb_state.menubar_only = true;
    let mut mb_rt = Runtime::new(mb_state, shell::view, (380.0, 620.0), Env::new(true, 2.0));
    mb_rt.frame(0.0);
    assert_eq!(
        texts_under_key(&mb_rt, "mb-sub-quota"),
        vec!["155.0 / 200 GB"]
    );
    assert!(mb_rt.find("mb-sub-est-badge").is_some());
}

#[test]
fn stats_usage_sync_failure_degrades_reveals_manual_input_retry_and_matches_all_four_surfaces() {
    use meowoo_model::format::format_bytes;
    use meowoo_model::{
        BackendEvent, DailyWeightedBytes, LedgerCalibrationSource, SubscriptionUsageCalibration,
        SubscriptionUsageConfig, SubscriptionUsageSummary, TrafficAccountingSummary,
    };

    const GIB: u64 = 1_073_741_824;
    const MIB: u64 = 1_048_576;

    let synced_at = 1_796_304_000u64; // 2026-12-03T12:00:00Z
    let now_unix = 1_796_390_400u64; // 2026-12-04T12:00:00Z
    let baseline = 88 * GIB;
    let delta = 2_560 * MIB; // +2.5 GiB post-anchor weighted proxy delta
    let quota = 200 * GIB;

    let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
    app.page = Page::Stats;
    app.stats.tab = StatsTab::Usage;
    app.settings.active_subscription_id = Some("nebula".into());
    app.stats.selected_subscription_id = Some("nebula".into());
    if let Some(sub) = app
        .settings
        .subscriptions
        .iter_mut()
        .find(|s| s.id == "nebula")
    {
        sub.used_bytes = Some(baseline);
        sub.total_bytes = Some(quota);
        sub.userinfo_synced_at_unix = Some(synced_at);
        sub.usage_sync_error = None;
    }
    let sub_summary = SubscriptionUsageSummary {
        subscription_id: "nebula".into(),
        config: SubscriptionUsageConfig {
            enabled: true,
            quota_bytes: Some(quota),
            reset_day: Some(1),
            reset_offset: Default::default(),
        },
        calibration: SubscriptionUsageCalibration {
            baseline_used_bytes: baseline,
            calibrated_at_unix: synced_at,
            delta_since_calibration_bytes: delta,
            cycle_key: Some("2026-12-01".into()),
            source: LedgerCalibrationSource::ProviderHeader,
            post_calibration_daily_weighted: vec![DailyWeightedBytes {
                day_epoch: now_unix / 86_400,
                weighted_bytes: delta,
            }],
        },
        effective_quota_bytes: Some(quota),
        estimated_used_bytes: baseline + delta,
        remaining_bytes: Some(quota - (baseline + delta)),
        usage_ratio: Some((baseline + delta) as f64 / quota as f64),
        avg_daily_proxy_bytes: 5 * GIB,
        estimated_days_remaining: Some(21),
        current_cycle_key: Some("2026-12-01".into()),
        cycle_weighted_proxy_bytes: 12 * GIB,
        cycle_daily_weighted_bytes: vec![DailyWeightedBytes {
            day_epoch: now_unix / 86_400,
            weighted_bytes: delta,
        }],
        calibration_in_current_cycle: true,
    };
    let mut subscription_usages = std::collections::BTreeMap::new();
    subscription_usages.insert("nebula".into(), sub_summary.clone());
    app.traffic_accounting = TrafficAccountingSummary {
        as_of_unix: now_unix,
        active_subscription_usage: Some(sub_summary),
        subscription_usages,
        ..TrafficAccountingSummary::default()
    };

    // 1. Before failure: ProviderData shows baseline + post-anchor delta (90.5 GB / 200.0 GB) consistently across all 4 surfaces.
    let expected_full = format!(
        "{} / {}",
        format_bytes(baseline + delta),
        format_bytes(quota)
    );
    assert_eq!(
        app.resolved_active_subscription_usage().used_bytes,
        baseline + delta
    );
    assert_eq!(
        app.resolved_active_subscription_usage().source_state,
        UsageSourceState::ProviderData
    );
    let (cmd_tx, cmd_rx) = std::sync::mpsc::sync_channel::<UiCommand>(32);
    let (ev_tx, ev_rx) = std::sync::mpsc::sync_channel::<BackendEvent>(32);
    let bridge = UiBridge {
        command_tx: cmd_tx,
        event_rx: ev_rx,
        on_waker_ready: None,
        on_ready: None,
        on_quit: None,
    };
    let mut rt = Runtime::new(
        UiState::new(app.clone(), Some(bridge)),
        shell::view,
        (1280.0, 820.0),
        Env::new(true, 2.0),
    );
    rt.frame(0.0);
    assert_eq!(texts_under_key(&rt, "stats-source-badge"), vec!["机场数据"]);
    assert!(rt.find("stats-calibrate-in").is_none());

    click_key(&mut rt, "stats-calibrate-btn", 0.05);
    assert_eq!(
        cmd_rx.try_recv().expect("SyncSubscriptionUsage dispatched"),
        UiCommand::SyncSubscriptionUsage {
            request_id: rt.state.usage_sync.as_ref().unwrap().0,
            subscription_id: "nebula".into()
        }
    );
    assert!(rt.state.app.toast.is_none());

    // 2. Backend reports sync failure (HTTP 404) -> switches to degraded LocalEstimate, exposes manual input & retry button.
    let mut degraded_subs = rt.state.app.settings.subscriptions.clone();
    degraded_subs[0].usage_sync_error = Some("订阅链接返回 HTTP 404".into());
    ev_tx
        .send(BackendEvent::Subscriptions(
            degraded_subs.clone(),
            Some("nebula".into()),
        ))
        .unwrap();
    let finish = |rt: &mut Runtime<UiState>| {
        let (request_id, subscription_id) = rt.state.usage_sync.clone().unwrap();
        ev_tx
            .send(BackendEvent::SubscriptionUsageSyncFinished {
                request_id,
                subscription_id,
            })
            .unwrap();
        rt.update(|s, _| {
            assert!(s.drain_backend_events());
        });
    };
    finish(&mut rt);
    rt.frame(0.10);

    assert_eq!(
        rt.state.app.resolved_stats_usage().source_state,
        UsageSourceState::LocalEstimate
    );
    assert!(rt.state.app.resolved_stats_usage().is_sync_degraded());
    assert_eq!(
        texts_under_key(&rt, "stats-source-badge"),
        vec!["同步失败 · 本地估算"]
    );
    assert!(
        rt.find("stats-calibrate-in").is_some(),
        "degraded state must expose manual baseline input"
    );
    assert!(
        rt.find("stats-resync-btn").is_some(),
        "degraded remote subscription must expose retry sync button"
    );
    assert!(
        rt.find("stats-sync-err").is_some(),
        "degraded state must render explicit sync failure banner"
    );

    click_key(&mut rt, "stats-resync-btn", 0.15);
    assert_eq!(
        cmd_rx.try_recv().expect("retry SyncSubscriptionUsage"),
        UiCommand::SyncSubscriptionUsage {
            request_id: rt.state.usage_sync.as_ref().unwrap().0,
            subscription_id: "nebula".into()
        }
    );

    // 3. Verify all 4 surfaces (Overview, Menubar, Settings, Stats) agree on degraded badge & 90.5 GB / 200.0 GB.
    let degraded_app = rt.state.app.clone();
    let mut ov_app = degraded_app.clone();
    ov_app.page = Page::Overview;
    let mut ov_rt = Runtime::new(
        UiState::new(ov_app, None),
        shell::view,
        (960.0, 640.0),
        Env::new(true, 2.0),
    );
    ov_rt.frame(0.0);
    assert_eq!(
        texts_under_key(&ov_rt, "ov-usage-source-badge"),
        vec!["同步失败 · 本地估算"]
    );
    assert_eq!(
        texts_under_key(&ov_rt, "ov-usage-amount"),
        vec![expected_full.clone()]
    );

    let mut set_app = degraded_app.clone();
    set_app.page = Page::Settings;
    let mut set_rt = Runtime::new(
        UiState::new(set_app, None),
        shell::view,
        (960.0, 640.0),
        Env::new(true, 2.0),
    );
    set_rt.frame(0.0);
    assert_eq!(
        texts_under_key(&set_rt, "sub-usage-nebula"),
        vec![expected_full]
    );
    assert_eq!(
        texts_under_key(&set_rt, "sub-est-nebula"),
        vec!["同步失败 · 本地估算"]
    );

    let mut mb_state = UiState::new(degraded_app.popover_snapshot(), None);
    mb_state.menubar_only = true;
    let mut mb_rt = Runtime::new(mb_state, shell::view, (380.0, 620.0), Env::new(true, 2.0));
    mb_rt.frame(0.0);
    assert_eq!(
        texts_under_key(&mb_rt, "mb-sub-quota"),
        vec!["90.5 / 200 GB"]
    );
    assert_eq!(texts_under_key(&mb_rt, "mb-sub-est-badge"), vec!["失败·估"]);

    // 4. Manual calibration in degraded mode updates baseline cleanly across all 4 surfaces.
    rt.update(|s, _| {
        s.stats_calibrate_edit.replace_text("105");
    });
    rt.frame(0.20);
    click_key(&mut rt, "stats-calibrate-btn", 0.25);
    assert!(matches!(
        cmd_rx.try_recv().expect("CalibrateSubscriptionUsage after manual calibration"),
        UiCommand::CalibrateSubscriptionUsage { ref subscription_id, used_bytes }
            if subscription_id == "nebula" && used_bytes == 105 * GIB
    ));
    assert!(cmd_rx.try_recv().is_err());
    finish(&mut rt);
    confirm_usage_calibration(&mut rt, "nebula", 105, 0.26);
    assert_eq!(rt.state.app.resolved_stats_usage().used_bytes, 105 * GIB);
    assert!(rt.state.usage_sync.is_none());
    assert!(rt.find("stats-sync-shimmer").is_none());

    for is_dark in [true, false] {
        let theme = if is_dark {
            ThemePreference::Dark
        } else {
            ThemePreference::Light
        };
        for page in [Page::Overview, Page::Stats] {
            let mut check_app = degraded_app.clone();
            check_app.settings.theme = theme;
            check_app.page = page;
            check_app.stats.tab = StatsTab::Usage;
            let mut check_rt = Runtime::new(
                UiState::new(check_app, None),
                shell::view,
                (960.0, 640.0),
                Env::new(is_dark, 2.0),
            );
            check_rt.frame(0.0);
            let target_key = if page == Page::Overview {
                "ov-usage-card"
            } else {
                "stats-usage-hero-card"
            };
            let _ = assert_card_bounds_invariant(
                &check_rt,
                target_key,
                &format!("degraded-{page:?}-{theme:?}-960x640"),
            );
        }
    }
}

#[test]
fn settings_dns_override_and_ipv6_toggle_collapse_expand_and_layout_bounds() {
    use meowoo_model::DnsConfigStrategy;

    let (mut rt, cmd_rx) = make_runtime(Page::Settings);
    assert_eq!(
        rt.state.app.settings.dns_strategy,
        DnsConfigStrategy::Subscription
    );
    assert!(!rt.state.app.settings.ipv6);

    rt.wheel(640.0, 400.0, -460.0);
    rt.frame(0.05);

    assert!(rt.find("set-dns-override").is_some());
    assert!(rt.find("set-ipv6").is_some());
    assert!(rt.find("dns-mode-fakeip").is_none());
    assert!(rt.find("dns-mode-redir").is_none());
    assert!(rt.find("set-dns-upstream").is_none());

    click_key(&mut rt, "set-ipv6", 0.10);
    assert!(rt.state.app.settings.ipv6);
    assert_eq!(
        cmd_rx.try_recv().expect("SetIpv6 dispatched"),
        UiCommand::SetIpv6(true)
    );

    click_key(&mut rt, "set-dns-override", 0.15);
    assert_eq!(
        rt.state.app.settings.dns_strategy,
        DnsConfigStrategy::Override
    );
    assert_eq!(
        cmd_rx.try_recv().expect("SetDnsStrategy Override"),
        UiCommand::SetDnsStrategy(DnsConfigStrategy::Override)
    );
    assert!(rt.find("dns-mode-fakeip").is_some());
    assert!(rt.find("dns-mode-redir").is_some());
    assert!(rt.find("set-dns-upstream").is_some());

    rt.wheel(640.0, 400.0, -140.0);
    rt.frame(0.18);
    click_key(&mut rt, "set-dns-upstream", 0.20);
    assert_eq!(
        cmd_rx.try_recv().expect("SetDnsUpstream dispatched"),
        UiCommand::SetDnsUpstream("https://doh.pub/dns-query".into())
    );

    rt.wheel(640.0, 400.0, 140.0);
    rt.frame(0.22);
    click_key(&mut rt, "set-dns-override", 0.25);
    assert_eq!(
        rt.state.app.settings.dns_strategy,
        DnsConfigStrategy::Subscription
    );
    assert_eq!(
        cmd_rx.try_recv().expect("SetDnsStrategy Subscription"),
        UiCommand::SetDnsStrategy(DnsConfigStrategy::Subscription)
    );
    assert!(rt.find("dns-mode-fakeip").is_none());
    assert!(rt.find("dns-mode-redir").is_none());
    assert!(rt.find("set-dns-upstream").is_none());

    let (mut dns_rt, _) = make_runtime(Page::Dns);
    let sub_texts: Vec<String> = dns_rt
        .elements()
        .into_iter()
        .filter_map(|e| e.text)
        .collect();
    assert!(
        sub_texts.iter().any(|t| t.contains("跟随订阅 DNS")),
        "DNS page must reflect subscription DNS strategy: {sub_texts:?}"
    );
    assert!(
        !sub_texts.iter().any(|t| t.contains("加密上游")),
        "DNS page must not claim override encrypted upstream under Subscription strategy"
    );

    dns_rt.update(|s, _| {
        s.app.settings.dns_strategy = DnsConfigStrategy::Override;
    });
    dns_rt.frame(0.05);
    let ov_texts: Vec<String> = dns_rt
        .elements()
        .into_iter()
        .filter_map(|e| e.text)
        .collect();
    assert!(
        ov_texts.iter().any(|t| t.contains("Fake-IP · 加密上游")),
        "DNS page must show override header copy: {ov_texts:?}"
    );
    assert!(
        !ov_texts.iter().any(|t| t.contains("跟随订阅 DNS")),
        "DNS page must not show subscription copy under Override strategy"
    );

    let rects_overlap = |a: [f32; 4], b: [f32; 4]| -> bool {
        let ax2 = a[0] + a[2];
        let ay2 = a[1] + a[3];
        let bx2 = b[0] + b[2];
        let by2 = b[1] + b[3];
        a[0] < bx2 - 0.5 && ax2 > b[0] + 0.5 && a[1] < by2 - 0.5 && ay2 > b[1] + 0.5
    };

    for (size_name, size) in [("960x640", (960.0, 640.0)), ("1280x820", (1280.0, 820.0))] {
        for (theme_name, theme, dark) in [
            ("dark", ThemePreference::Dark, true),
            ("light", ThemePreference::Light, false),
        ] {
            for (strat_name, strategy) in [
                ("subscription", DnsConfigStrategy::Subscription),
                ("override", DnsConfigStrategy::Override),
            ] {
                let label = format!("{size_name}-{theme_name}-{strat_name}");
                let mut app = AppState::demo_fixture(theme, false);
                app.page = Page::Settings;
                app.settings.dns_strategy = strategy;
                let mut layout_rt = Runtime::new(
                    UiState::new(app, None),
                    shell::view,
                    size,
                    Env::new(dark, 2.0),
                );
                layout_rt.frame(0.0);

                let (card_rect, _) =
                    assert_card_bounds_invariant(&layout_rt, "set-dns-card", &label);
                assert!(
                    card_rect[0] + card_rect[2] <= size.0,
                    "{label}: set-dns-card exceeds window width"
                );

                let expected_keys: &[&str] = match strategy {
                    DnsConfigStrategy::Subscription => &["set-dns-override", "set-ipv6"],
                    DnsConfigStrategy::Override => &[
                        "set-dns-override",
                        "set-ipv6",
                        "dns-mode-fakeip",
                        "dns-mode-redir",
                        "set-dns-upstream",
                    ],
                };
                let mut rects: Vec<(&str, [f32; 4])> = Vec::new();
                for &key in expected_keys {
                    let el = layout_rt
                        .elements()
                        .into_iter()
                        .find(|e| e.key.as_deref() == Some(key))
                        .unwrap_or_else(|| panic!("{label}: missing control '{key}'"));
                    let r = el.rect;
                    assert!(
                        r[2] > 0.0 && r[3] > 0.0,
                        "{label}: control '{key}' has empty rect {r:?}"
                    );
                    assert!(
                        r[0] >= card_rect[0] - 0.5
                            && r[0] + r[2] <= card_rect[0] + card_rect[2] + 0.5
                            && r[1] >= card_rect[1] - 0.5
                            && r[1] + r[3] <= card_rect[1] + card_rect[3] + 0.5,
                        "{label}: control '{key}' ({r:?}) clipped outside set-dns-card ({card_rect:?})"
                    );
                    rects.push((key, r));
                }
                for i in 0..rects.len() {
                    for j in (i + 1)..rects.len() {
                        assert!(
                            !rects_overlap(rects[i].1, rects[j].1),
                            "{label}: controls '{}' ({:?}) and '{}' ({:?}) overlap",
                            rects[i].0,
                            rects[i].1,
                            rects[j].0,
                            rects[j].1
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn settings_and_dns_page_restore_switches_rows_and_copy_on_backend_settings_rollback() {
    use meowoo_model::{AppSettings, DEFAULT_DNS_UPSTREAM, DnsConfigStrategy};

    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(32);
    let bridge = UiBridge {
        command_tx: cmd_tx,
        event_rx: ev_rx,
        on_waker_ready: None,
        on_ready: None,
        on_quit: None,
    };
    let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
    app.page = Page::Settings;
    let initial_settings = app.settings.clone();
    let mut rt = Runtime::new(
        UiState::new(app, Some(bridge)),
        shell::view,
        (1280.0, 820.0),
        Env::new(true, 2.0),
    );
    rt.frame(0.0);

    rt.wheel(640.0, 400.0, -460.0);
    rt.frame(0.05);
    assert!(rt.find("dns-mode-fakeip").is_none());
    assert!(rt.find("set-dns-upstream").is_none());

    click_key(&mut rt, "set-ipv6", 0.10);
    click_key(&mut rt, "set-dns-override", 0.15);
    assert!(rt.state.app.settings.ipv6);
    assert_eq!(
        rt.state.app.settings.dns_strategy,
        DnsConfigStrategy::Override
    );
    assert!(rt.find("dns-mode-fakeip").is_some());
    assert!(rt.find("dns-mode-redir").is_some());
    assert!(rt.find("set-dns-upstream").is_some());
    assert_eq!(cmd_rx.try_recv().unwrap(), UiCommand::SetIpv6(true));
    assert_eq!(
        cmd_rx.try_recv().unwrap(),
        UiCommand::SetDnsStrategy(DnsConfigStrategy::Override)
    );

    ev_tx
        .send(BackendEvent::Settings(Box::new(initial_settings.clone())))
        .unwrap();
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    rt.frame(0.20);
    assert!(!rt.state.app.settings.ipv6);
    assert_eq!(
        rt.state.app.settings.dns_strategy,
        DnsConfigStrategy::Subscription
    );
    assert_eq!(rt.state.app.settings.dns_upstream, DEFAULT_DNS_UPSTREAM);
    assert!(rt.find("dns-mode-fakeip").is_none());
    assert!(rt.find("dns-mode-redir").is_none());
    assert!(rt.find("set-dns-upstream").is_none());

    rt.update(|s, _| {
        s.app.page = Page::Dns;
    });
    rt.frame(0.25);
    let sub_texts: Vec<String> = rt.elements().into_iter().filter_map(|e| e.text).collect();
    assert!(sub_texts.iter().any(|t| t.contains("跟随订阅 DNS")));
    assert!(!sub_texts.iter().any(|t| t.contains("Fake-IP · 加密上游")));

    let override_settings = AppSettings {
        dns_strategy: DnsConfigStrategy::Override,
        ipv6: true,
        ..initial_settings
    };
    ev_tx
        .send(BackendEvent::Settings(Box::new(override_settings.clone())))
        .unwrap();
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
        s.app.page = Page::Settings;
    });
    rt.frame(0.30);
    rt.wheel(640.0, 400.0, -460.0);
    rt.frame(0.32);
    assert!(rt.find("dns-mode-fakeip").is_some());
    assert!(rt.find("set-dns-upstream").is_some());

    click_key(&mut rt, "set-dns-override", 0.35);
    click_key(&mut rt, "set-ipv6", 0.40);
    assert_eq!(
        rt.state.app.settings.dns_strategy,
        DnsConfigStrategy::Subscription
    );
    assert!(!rt.state.app.settings.ipv6);
    assert!(rt.find("dns-mode-fakeip").is_none());
    assert!(rt.find("set-dns-upstream").is_none());

    ev_tx
        .send(BackendEvent::Settings(Box::new(override_settings)))
        .unwrap();
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    rt.frame(0.45);
    assert_eq!(
        rt.state.app.settings.dns_strategy,
        DnsConfigStrategy::Override
    );
    assert!(rt.state.app.settings.ipv6);
    assert!(rt.find("dns-mode-fakeip").is_some());
    assert!(rt.find("set-dns-upstream").is_some());

    rt.update(|s, _| {
        s.app.page = Page::Dns;
    });
    rt.frame(0.50);
    let ov_texts: Vec<String> = rt.elements().into_iter().filter_map(|e| e.text).collect();
    assert!(ov_texts.iter().any(|t| t.contains("Fake-IP · 加密上游")));
    assert!(!ov_texts.iter().any(|t| t.contains("跟随订阅 DNS")));
}

#[test]
fn traffic_stage_switches_between_live_wave_60s_and_5m_cleanly() {
    crate::chart::reset_traffic_chart_build_count();
    let (mut rt, _cmd_rx) = make_runtime(Page::Overview);
    rt.frame(0.0);

    assert_eq!(
        rt.state.app.traffic_window,
        meowoo_model::TrafficWindow::Wave
    );
    assert!(rt.find("win-wave").is_some());
    assert!(rt.find("win-60s").is_some());
    assert!(rt.find("win-5m").is_some());
    assert!(
        rt.presented("ov-exit-wave").is_none(),
        "exit card should stay clean now that wave lives in the real-time traffic stage"
    );

    let (card_rect, _) = rt.presented("ov-traffic-card").expect("ov-traffic-card");
    let (chart_rect, _) = rt.presented("ov-traffic-chart").expect("ov-traffic-chart");
    assert!(
        chart_rect[1] >= card_rect[1]
            && chart_rect[1] + chart_rect[3] <= card_rect[1] + card_rect[3] + 0.5,
        "ov-traffic-chart ({chart_rect:?}) must stay inside ov-traffic-card ({card_rect:?})"
    );
    assert!(
        chart_rect[3] >= 176.0,
        "live waveform stage should occupy the full 176pt chart area: {chart_rect:?}"
    );
    assert_eq!(
        crate::chart::traffic_chart_build_count(),
        0,
        "Wave mode should render live waveform without building stacked history chart"
    );

    for step in 1..=10 {
        let clock = step as f64 * (1.0 / 60.0);
        rt.update(|s, _| {
            s.advance_traffic_wave(clock);
        });
        rt.frame(1.0 / 60.0);
    }
    assert_eq!(crate::chart::traffic_chart_build_count(), 0);

    click_key(&mut rt, "win-60s", 0.016);
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
    assert_eq!(
        rt.state.app.traffic_window,
        meowoo_model::TrafficWindow::Seconds60
    );
    assert_eq!(crate::chart::traffic_chart_build_count(), 1);

    click_key(&mut rt, "win-wave", 0.016);
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
    assert_eq!(
        rt.state.app.traffic_window,
        meowoo_model::TrafficWindow::Wave
    );
    assert!(!rt.animating, "switching back to Wave must settle at rest");
}

#[test]
fn matched_proxy_badge_drawer_and_modal_transitions_settle_cleanly_at_rest() {
    let (mut rt, _cmd_rx) = make_runtime(Page::Proxies);
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
    let nodes: Vec<String> = rt
        .elements()
        .into_iter()
        .filter_map(|e| e.key)
        .filter(|k| k.starts_with("node-"))
        .collect();
    assert!(nodes.len() >= 2, "expected multiple proxy nodes: {nodes:?}");
    click_key(&mut rt, &nodes[1], 0.016);
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
    assert!(
        !rt.animating,
        "matched proxy check badge transition must settle at rest"
    );

    let (mut rt, _cmd_rx) = make_runtime(Page::Connections);
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
    click_key(&mut rt, "conn-c2", 0.016);
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.presented("conn-drawer").is_some());
    assert!(!rt.animating, "conn-drawer entrance must settle at rest");
    click_key(&mut rt, "drawer-close", 0.016);
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.presented("conn-drawer").is_none());
    assert!(!rt.animating, "conn-drawer dismissal must settle at rest");
}

#[test]
fn shimmer_reveal_matched_and_subtab_transitions_render_and_settle_cleanly() {
    let (mut rt, _cmd_rx) = make_runtime(Page::Proxies);
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.presented("px-group-indicator").is_some());
    rt.update(|s, _| {
        s.app.testing_group = s
            .app
            .selected_group
            .clone()
            .or_else(|| Some("自动选择".into()));
    });
    rt.frame(0.016);
    assert!(rt.presented("px-test-shimmer").is_some());
    rt.update(|s, _| {
        s.app.testing_group = None;
    });
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.presented("px-test-shimmer").is_none());

    let (mut rt, _cmd_rx) = make_runtime(Page::Settings);
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.presented("settings-theme-ring").is_some());
    click_key(&mut rt, "theme-浅色", 0.016);
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
    assert!(!rt.animating, "settings theme ring must settle at rest");

    rt.update(|s, _| {
        s.app.app_update = AppUpdateStatus::Checking { manual: true };
    });
    rt.frame(0.016);
    assert!(rt.presented("app-update-shimmer").is_some());

    let (mut rt, _cmd_rx) = make_runtime(Page::Stats);
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.presented("stats-body-split").is_some());
    click_key(&mut rt, "stats-tab-usage", 0.016);
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.presented("stats-body-usage").is_some());
    assert!(!rt.animating, "stats sub-tab switch must settle at rest");

    let (mut rt, _cmd_rx) = make_runtime(Page::Rules);
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
    click_key(&mut rt, "rule-add-open", 0.016);
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.presented("rule-add-form").is_some());
    assert!(!rt.animating, "rule-add-form reveal must settle at rest");

    let (mut rt, _cmd_rx) = make_runtime(Page::Logs);
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.presented("log-growth-stack").is_some());
    rt.update(|s, _| {
        s.app.logs.push_front(meowoo_model::LogEntry {
            id: 99_999,
            timestamp: "18:00:00".into(),
            level: meowoo_model::LogLevel::Info,
            module: "proxy".into(),
            message: "growth stack streaming test".into(),
        });
    });
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.presented("log-99999").is_some());
    assert!(
        !rt.animating,
        "new log row in growth stack must settle at rest"
    );

    let (mut rt, _cmd_rx) = make_runtime(Page::Stats);
    rt.update(|s, _| {
        s.app.stats.tab = StatsTab::Usage;
        s.open_stats_usage_modal();
    });
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.presented("window-stage").is_some());
    assert!(rt.presented("stats-usage-modal").is_some());
    assert!(!rt.animating, "modal + stage blur must settle at rest");
}

#[test]
fn window_material_selector_toggles_native_material_and_persists_settings() {
    use meowoo_model::WindowMaterial;

    let (mut rt, cmd_rx) = make_runtime(Page::Settings);
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }

    assert_eq!(rt.state.app.settings.window_material, WindowMaterial::Solid);
    assert!(rt.presented("sidebar-panel").is_some());
    assert!(rt.presented("sidebar-material-veil").is_none());

    click_key(&mut rt, "mat-glass", 0.016);
    assert_eq!(rt.state.app.settings.window_material, WindowMaterial::Glass);
    assert!(matches!(
        cmd_rx.try_recv().expect("SaveSettings Glass dispatched"),
        UiCommand::SetWindowMaterial(WindowMaterial::Glass)
    ));
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.presented("sidebar-material-veil").is_some());
    assert!(!rt.animating, "Glass switch must settle at rest");

    click_key(&mut rt, "mat-solid", 0.016);
    assert_eq!(rt.state.app.settings.window_material, WindowMaterial::Solid);
    assert!(matches!(
        cmd_rx.try_recv().expect("SaveSettings Solid dispatched"),
        UiCommand::SetWindowMaterial(WindowMaterial::Solid)
    ));
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.presented("sidebar-material-veil").is_none());
    assert!(!rt.animating, "Solid switch must settle at rest");
}

fn extract_cli_scene_references(content: &str) -> Vec<String> {
    let mut scenes = Vec::new();
    let tokens: Vec<&str> = content.split_whitespace().collect();
    for pair in tokens.windows(2) {
        let flag = pair[0].trim_start_matches(['`', '(', '[', '"', '\'']);
        if flag != "--scene" {
            continue;
        }
        let raw = pair[1].trim_matches(['`', '\'', '"', ',', '.', ';', ')', ']']);
        if raw.is_empty()
            || raw == "SCENE"
            || raw.starts_with('<')
            || raw.starts_with('$')
            || raw.contains('*')
        {
            continue;
        }
        scenes.push(raw.to_owned());
    }
    scenes
}

#[test]
fn verify_meowoo_skill_scenes_exist_in_scenes_table() {
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates dir")
        .parent()
        .expect("repo root");
    let skill_dir = repo_root.join(".agents/skills/verify-meowoo");
    let known: std::collections::BTreeSet<&str> =
        crate::SCENES.iter().map(|(name, _)| *name).collect();

    let mut files = vec![skill_dir.join("SKILL.md")];
    for entry in std::fs::read_dir(skill_dir.join("features")).expect("read features dir") {
        let path = entry.expect("dir entry").path();
        if path.extension().and_then(|e| e.to_str()) == Some("md") {
            files.push(path);
        }
    }

    let mut missing = Vec::new();
    for path in files {
        let content = std::fs::read_to_string(&path).expect("read skill doc");
        for scene in extract_cli_scene_references(&content) {
            if !known.contains(scene.as_str()) {
                missing.push(format!("{}: unknown --scene `{scene}`", path.display()));
            }
        }
    }
    assert!(
        missing.is_empty(),
        "verify-meowoo references scenes missing from crates/meowoo-ui/src/lib.rs SCENES:\n{}",
        missing.join("\n")
    );
}

#[test]
fn overview_wave_ticks_skip_non_wave_rebuilds_and_compute_today_split_once_per_data_change() {
    let (cmd_tx, _cmd_rx) = mpsc::sync_channel::<UiCommand>(16);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(16);
    let bridge = UiBridge {
        command_tx: cmd_tx,
        event_rx: ev_rx,
        on_waker_ready: None,
        on_ready: None,
        on_quit: None,
    };
    let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
    app.page = Page::Overview;
    app.traffic_window = meowoo_model::TrafficWindow::Wave;

    let mut rt = Runtime::new(
        UiState::new(app, Some(bridge)),
        shell::view,
        (960.0, 640.0),
        Env::new(true, 2.0),
    );
    crate::pages::overview::reset_overview_build_counts();
    crate::shell::reset_sidebar_build_count();
    rt.frame(0.0);

    assert_eq!(
        crate::pages::overview::overview_today_split_call_count(),
        1,
        "initial overview render must compute resolved_today_split() once, not twice"
    );
    assert_eq!(crate::shell::sidebar_build_count(), 1);

    let rev0 = rt.state.overview_data_rev();
    crate::pages::overview::reset_overview_build_counts();
    crate::shell::reset_sidebar_build_count();

    for step in 1..=20 {
        let clock = step as f64 / 60.0;
        rt.update(|s, _| {
            assert!(s.advance_traffic_wave(clock));
        });
        rt.frame(1.0 / 60.0);
    }
    assert_eq!(rt.state.overview_data_rev(), rev0);
    assert_eq!(
        crate::pages::overview::overview_non_wave_build_count(),
        0,
        "60 FPS wave ticks must reuse memoized overview non-wave panels"
    );
    assert_eq!(
        crate::pages::overview::overview_today_split_call_count(),
        0,
        "60 FPS wave ticks must never recompute resolved_today_split()"
    );
    assert_eq!(
        crate::shell::sidebar_build_count(),
        0,
        "60 FPS wave ticks must reuse memoized sidebar"
    );

    ev_tx
        .send(BackendEvent::Traffic(meowoo_model::TrafficSample {
            down: 1_048_576,
            up: 131_072,
            down_total: 10_000_000,
            up_total: 2_000_000,
        }))
        .expect("send 1Hz traffic sample");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    rt.frame(0.4);
    assert_eq!(
        rt.state.overview_data_rev(),
        rev0,
        "1Hz Traffic sample must not invalidate non-wave overview panels"
    );
    assert_eq!(
        crate::pages::overview::overview_non_wave_build_count(),
        0,
        "1Hz Traffic sample must not rebuild memoized overview non-wave panels"
    );
    assert_eq!(
        crate::shell::sidebar_build_count(),
        1,
        "1Hz Traffic sample updates sidebar rate readout once"
    );
    crate::shell::reset_sidebar_build_count();

    let mut conns = rt.state.app.connections.clone();
    conns.connections.push(ConnectionEntry {
        id: "wave-new-conn".into(),
        metadata: ConnectionMetadata {
            network: "tcp".into(),
            host: "memo-verify.example".into(),
            destination_port: 443,
            process: "Chrome".into(),
            ..Default::default()
        },
        upload: 2048,
        download: 4096,
        chains: vec!["香港 01".into(), "节点选择".into()],
        rule: "DOMAIN".into(),
        rule_payload: "memo-verify.example".into(),
        ..Default::default()
    });
    ev_tx
        .send(BackendEvent::Connections(conns))
        .expect("send connections");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    rt.frame(0.5);
    assert!(rt.state.overview_data_rev() > rev0);
    assert_eq!(
        crate::pages::overview::overview_today_split_call_count(),
        1,
        "data refresh must compute resolved_today_split() once across today cell and top hosts"
    );
    assert_eq!(crate::shell::sidebar_build_count(), 1);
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
fn settings_and_rules_inputs_use_text_edit_clear_preventing_cmd_z_resurrection() {
    let cmd_z = KeyEvent {
        key: Key::Command('z'),
        mods: Mods {
            cmd: true,
            ..Mods::default()
        },
    };
    let cmd_shift_z = KeyEvent {
        key: Key::Command('z'),
        mods: Mods {
            cmd: true,
            shift: true,
            ..Mods::default()
        },
    };

    let (mut rt, cmd_rx, events) = make_event_runtime(Page::Settings);
    click_key(&mut rt, "sub-add-btn", 0.05);
    click_key(&mut rt, "sub-name-in", 0.08);
    rt.key(KeyEvent {
        key: Key::Text("Corp".into()),
        mods: Mods::default(),
    });
    rt.key(KeyEvent {
        key: Key::Text(" ".into()),
        mods: Mods::default(),
    });
    rt.key(KeyEvent {
        key: Key::Text("VPN".into()),
        mods: Mods::default(),
    });
    click_key(&mut rt, "sub-url-in", 0.10);
    rt.key(KeyEvent {
        key: Key::Text("https://secret.example".into()),
        mods: Mods::default(),
    });
    rt.key(KeyEvent {
        key: Key::Backspace,
        mods: Mods::default(),
    });
    rt.key(KeyEvent {
        key: Key::Text("e/sub?token=topsecret".into()),
        mods: Mods::default(),
    });
    rt.frame(0.15);
    assert_eq!(
        rt.state.sub_source_edit.text,
        "https://secret.example/sub?token=topsecret"
    );

    rt.key(cmd_z.clone());
    rt.frame(0.17);
    assert!(rt.state.sub_source_edit.is_secure());
    assert_eq!(
        rt.state.sub_source_edit.text, "https://secret.example/sub?token=topsecret",
        "secure editors have no undo history"
    );
    rt.key(cmd_shift_z.clone());
    rt.frame(0.18);
    assert_eq!(
        rt.state.sub_source_edit.text,
        "https://secret.example/sub?token=topsecret"
    );

    click_key(&mut rt, "sub-save", 0.20);
    let UiCommand::PreviewSubscription { request_id, source } = cmd_rx.try_recv().unwrap() else {
        panic!("expected URL preview");
    };
    assert_eq!(source, rt.state.sub_source_edit.text);
    events
        .send(BackendEvent::SubscriptionPreview {
            request_id,
            result: Ok(meowoo_model::SubscriptionPreview {
                kind: meowoo_model::SubscriptionSourceInputKind::RemoteUrl,
                source_label: "https://secret.example".into(),
                suggested_name: "secret.example".into(),
                node_count: 10,
            }),
        })
        .unwrap();
    rt.update(|s, _| {
        s.drain_backend_events();
    });
    rt.frame(0.21);
    click_key(&mut rt, "sub-import-activate", 0.22);
    assert_eq!(
        cmd_rx.try_recv().unwrap(),
        UiCommand::ConfirmSubscription {
            request_id,
            name: "Corp VPN".into(),
            activate: true,
        }
    );
    events
        .send(BackendEvent::SubscriptionImportResult {
            request_id,
            result: Ok("corp".into()),
        })
        .unwrap();
    rt.update(|s, _| {
        s.drain_backend_events();
    });
    rt.frame(0.23);
    assert!(rt.state.sub_name_edit.text.is_empty());
    assert!(rt.state.sub_source_edit.text.is_empty());

    click_key(&mut rt, "sub-add-btn", 0.25);
    click_key(&mut rt, "sub-name-in", 0.28);
    rt.key(cmd_z.clone());
    rt.key(cmd_shift_z.clone());
    rt.frame(0.29);
    assert!(
        rt.state.sub_name_edit.text.is_empty(),
        "Cmd+Z must not resurrect submitted subscription name: got {:?}",
        rt.state.sub_name_edit.text
    );
    click_key(&mut rt, "sub-url-in", 0.30);
    rt.key(cmd_z.clone());
    rt.key(cmd_shift_z.clone());
    rt.frame(0.35);
    assert!(
        rt.state.sub_source_edit.text.is_empty(),
        "Cmd+Z must not resurrect submitted secret subscription URL: got {:?}",
        rt.state.sub_source_edit.text
    );

    click_key(&mut rt, "sub-edit-nebula", 0.38);
    click_key(&mut rt, "sub-edit-url-in", 0.40);
    rt.key(KeyEvent {
        key: Key::Text("https://edit-secret.example/sub?token=abc".into()),
        mods: Mods::default(),
    });
    rt.key(KeyEvent {
        key: Key::Backspace,
        mods: Mods::default(),
    });
    rt.key(KeyEvent {
        key: Key::Text("d".into()),
        mods: Mods::default(),
    });
    rt.frame(0.42);
    assert_eq!(
        rt.state.sub_edit_source_edit.text,
        "https://edit-secret.example/sub?token=abd"
    );
    click_key(&mut rt, "sub-edit-cancel", 0.45);
    assert!(rt.state.sub_edit_name_edit.text.is_empty());
    assert!(rt.state.sub_edit_source_edit.text.is_empty());

    click_key(&mut rt, "sub-edit-nebula", 0.48);
    click_key(&mut rt, "sub-edit-url-in", 0.50);
    rt.key(cmd_z.clone());
    rt.key(cmd_shift_z.clone());
    rt.frame(0.52);
    assert!(
        rt.state.sub_edit_source_edit.text.is_empty(),
        "Cmd+Z must not resurrect cancelled edit subscription URL: got {:?}",
        rt.state.sub_edit_source_edit.text
    );

    let (mut rule_rt, rule_cmd_rx) = make_runtime(Page::Rules);
    click_key(&mut rule_rt, "rule-add-open", 0.05);
    click_key(&mut rule_rt, "add-rule-input", 0.10);
    rule_rt.key(KeyEvent {
        key: Key::Text("DOMAIN,private.example,".into()),
        mods: Mods::default(),
    });
    rule_rt.key(KeyEvent {
        key: Key::Backspace,
        mods: Mods::default(),
    });
    rule_rt.key(KeyEvent {
        key: Key::Text(",DIRECT".into()),
        mods: Mods::default(),
    });
    rule_rt.frame(0.15);
    assert_eq!(
        rule_rt.state.add_rule_edit.text,
        "DOMAIN,private.example,DIRECT"
    );

    click_key(&mut rule_rt, "add-rule-submit", 0.20);
    assert!(matches!(
        rule_cmd_rx.try_recv().expect("AppendRule"),
        UiCommand::AppendRule { .. }
    ));
    assert!(rule_rt.state.add_rule_edit.text.is_empty());

    click_key(&mut rule_rt, "rule-add-open", 0.25);
    click_key(&mut rule_rt, "add-rule-input", 0.30);
    rule_rt.key(cmd_z);
    rule_rt.key(cmd_shift_z);
    rule_rt.frame(0.35);
    assert!(
        rule_rt.state.add_rule_edit.text.is_empty(),
        "Cmd+Z must not resurrect submitted rule draft: got {:?}",
        rule_rt.state.add_rule_edit.text
    );
}

#[test]
fn settings_port_edit_focused_guard_and_update_edge_states_and_compat_colors() {
    use meowoo_model::CompatibilityStatus;

    let (cmd_tx, _cmd_rx) = mpsc::sync_channel::<UiCommand>(16);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(16);
    let bridge = UiBridge {
        command_tx: cmd_tx,
        event_rx: ev_rx,
        on_waker_ready: None,
        on_ready: None,
        on_quit: None,
    };
    let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
    app.page = Page::Settings;
    let mut rt = Runtime::new(
        UiState::new(app, Some(bridge)),
        shell::view,
        (1280.0, 820.0),
        Env::new(true, 2.0),
    );
    rt.frame(0.0);
    rt.wheel(640.0, 400.0, -280.0);
    rt.frame(0.05);

    click_key(&mut rt, "set-port-in", 0.10);
    assert!(rt.state.port_edit.focused);
    rt.update(|s, _| {
        s.port_edit.replace_text("199");
    });
    rt.frame(0.12);
    ev_tx
        .send(BackendEvent::ActivePort(Port::try_new(7890).expect("port")))
        .expect("send active port");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    assert_eq!(
        rt.state.port_edit.text, "199",
        "in-progress focused port edit must not be overwritten by background ActivePort"
    );

    rt.update(|s, _| {
        s.port_edit.focused = false;
    });
    ev_tx
        .send(BackendEvent::ActivePort(
            Port::try_new(18080).expect("port"),
        ))
        .expect("send active port 2");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    assert_eq!(rt.state.port_edit.text, "18080");

    rt.wheel(640.0, 400.0, -600.0);
    rt.update(|s, _| {
        s.app.core_status = CoreStatus::Stopped;
        s.app.app_update = AppUpdateStatus::Downloading {
            version: "0.9.0".into(),
            received_bytes: 4_194_304,
            total_bytes: 0,
        };
    });
    rt.frame(0.20);
    let core_texts = texts_under_key(&rt, "core-update-row");
    assert!(
        core_texts.iter().any(|t| t == "—"),
        "stopped core must show placeholder '—', got {core_texts:?}"
    );
    assert!(
        core_texts.iter().all(|t| !t.contains("v—")),
        "stopped core must never render 'v—': {core_texts:?}"
    );
    assert!(
        rt.find("app-update-shimmer").is_some(),
        "total_bytes == 0 app download must render indeterminate shimmer bar"
    );
    let app_texts = texts_under_key(&rt, "app-update-row");
    assert!(
        app_texts.iter().any(|t| t.contains("未知大小")),
        "total_bytes == 0 app download must display '未知大小', got {app_texts:?}"
    );
    assert!(
        app_texts.iter().all(|t| !t.contains("0 B")),
        "total_bytes == 0 app download must not display '0 B': {app_texts:?}"
    );

    for (theme, dark) in [
        (ThemePreference::Dark, true),
        (ThemePreference::Light, false),
    ] {
        let pal = Palette::for_mode(dark);
        for (compat, expected_color, expected_substr, expect_unverified_pill) in [
            (
                CompatibilityStatus::Supported,
                pal.good_ink,
                "当前已是最新正式版",
                false,
            ),
            (
                CompatibilityStatus::UnverifiedHigher,
                pal.good_ink,
                "当前已是最新正式版",
                true,
            ),
            (
                CompatibilityStatus::BelowMinimum,
                pal.bad_ink,
                "低于最低支持版本",
                false,
            ),
        ] {
            let mut app = AppState::demo_fixture(theme, false);
            app.page = Page::Settings;
            app.core_compatibility = compat;
            app.core_update = Some(CoreUpdateInfo {
                latest_version: "0.30.0".into(),
                channel: UpdateChannel::Stable,
                compatibility: compat,
                is_newer: false,
            });
            let mut crt = Runtime::new(
                UiState::new(app, None),
                shell::view,
                (960.0, 640.0),
                Env::new(dark, 2.0),
            );
            crt.frame(0.0);
            crt.wheel(500.0, 320.0, -720.0);
            crt.frame(0.05);
            let subtitle_el = crt
                .elements()
                .into_iter()
                .find(|el| {
                    el.text
                        .as_deref()
                        .is_some_and(|t| t.contains(expected_substr))
                })
                .unwrap_or_else(|| {
                    panic!(
                        "{theme:?} {compat:?}: missing core subtitle containing '{expected_substr}'"
                    )
                });
            assert_eq!(
                subtitle_el.text_color,
                Some(expected_color),
                "{theme:?} {compat:?}: core subtitle must use semantic color"
            );
            let unverified_pill = crt
                .elements()
                .into_iter()
                .find(|el| el.text.as_deref() == Some("未验证版本"));
            if expect_unverified_pill {
                let pill_el = unverified_pill.unwrap_or_else(|| {
                    panic!("{theme:?} {compat:?}: expected amber 未验证版本 title pill")
                });
                assert_eq!(pill_el.text_color, Some(pal.warn_ink));
            } else {
                assert!(
                    unverified_pill.is_none(),
                    "{theme:?} {compat:?}: unexpected 未验证版本 pill"
                );
            }
        }
    }
}

#[test]
fn stats_modal_uses_pinned_target_exclusively_and_usage_sync_blocks_reentrancy_and_unrelated_toasts()
 {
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
    app.page = Page::Stats;
    app.stats.tab = StatsTab::Usage;
    app.settings.active_subscription_id = Some("backup-local".into());
    app.stats.selected_subscription_id = Some("backup-local".into());

    let mut ui = UiState::new(app, Some(bridge));
    let nebula_cfg_before = ui.app.settings.usage_estimate_for(Some("nebula"));

    ui.open_stats_usage_modal();
    assert_eq!(
        ui.stats_modal_target_sub_id.as_deref(),
        Some("backup-local")
    );
    ui.stats_modal_quota_edit.replace_text("350");
    ui.stats_modal_reset_edit.replace_text("15");
    ui.stats_modal_auto_mult = !ui.stats_modal_auto_mult;

    ui.app.settings.active_subscription_id = Some("nebula".into());
    ui.app.stats.selected_subscription_id = Some("nebula".into());

    ui.save_stats_usage_modal();
    ui.save_stats_usage_modal();
    assert!(ui.stats_config_modal_open);
    assert!(ui.saving_usage());
    confirm_usage_save(&mut ui, &cmd_rx, &ev_tx, "backup-local", false);

    let backup_cfg = ui.app.settings.usage_estimate_for(Some("backup-local"));
    assert_eq!(backup_cfg.quota_bytes, Some(350 * 1_073_741_824));
    assert_eq!(backup_cfg.reset_day, 15);
    assert_eq!(
        ui.app.settings.usage_estimate_for(Some("nebula")),
        nebula_cfg_before,
        "saving pinned backup-local modal must not mutate nebula"
    );
    let toast_summary = ui
        .app
        .toast
        .as_ref()
        .and_then(|t| t.summary.as_deref())
        .unwrap_or("");
    let backup_name = ui
        .app
        .settings
        .subscriptions
        .iter()
        .find(|s| s.id == "backup-local")
        .map(|s| s.name.as_str())
        .expect("backup-local exists");
    assert!(
        toast_summary.contains(backup_name),
        "save toast must reference pinned target '{backup_name}', got '{toast_summary}'"
    );
    let mut rt = Runtime::new(ui, shell::view, (1280.0, 820.0), Env::new(true, 2.0));
    rt.frame(0.0);

    click_key(&mut rt, "stats-calibrate-btn", 0.05);
    assert_eq!(
        cmd_rx.try_recv().expect("first SyncSubscriptionUsage"),
        UiCommand::SyncSubscriptionUsage {
            request_id: rt.state.usage_sync.as_ref().unwrap().0,
            subscription_id: "nebula".into()
        }
    );
    assert_eq!(rt.state.syncing_subscription(), Some("nebula"));

    click_key(&mut rt, "stats-calibrate-btn", 0.10);
    rt.update(|s, _| {
        s.submit_stats_calibration();
        s.retry_stats_provider_sync();
    });
    assert!(
        cmd_rx.try_recv().is_err(),
        "duplicate usage sync triggers must be suppressed while syncing"
    );

    ev_tx
        .send(BackendEvent::Toast(ToastNotice::new(
            ToastLevel::Info,
            "规则集已刷新",
            None,
            None,
        )))
        .expect("send unrelated toast");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    assert_eq!(
        rt.state.syncing_subscription(),
        Some("nebula"),
        "unrelated toast must not prematurely clear usage sync spinner"
    );

    ev_tx
        .send(BackendEvent::Toast(ToastNotice::new(
            ToastLevel::Error,
            "订阅用量同步失败，已转为本地估算",
            None,
            None,
        )))
        .expect("send sync error toast");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    let (request_id, subscription_id) = rt.state.usage_sync.clone().unwrap();
    ev_tx
        .send(BackendEvent::Subscriptions(
            rt.state.app.settings.subscriptions.clone(),
            Some("nebula".into()),
        ))
        .unwrap();
    for (req, id) in [(request_id + 1, "nebula"), (request_id, "another")] {
        ev_tx
            .send(BackendEvent::SubscriptionUsageSyncFinished {
                request_id: req,
                subscription_id: id.into(),
            })
            .unwrap();
    }
    rt.update(|s, _| {
        s.drain_backend_events();
    });
    assert_eq!(rt.state.syncing_subscription(), Some("nebula"));
    ev_tx
        .send(BackendEvent::SubscriptionUsageSyncFinished {
            request_id,
            subscription_id,
        })
        .unwrap();
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    assert!(rt.state.usage_sync.is_none());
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
        s.app.rule_search = "domain-suffix".into();
        s.rule_search_edit.replace_text("domain-suffix");
    });
    rt.frame(0.05);
    assert!(rt.find("rule-empty-state").is_none());
    rt.update(|s, _| {
        s.app.rule_search = "节点选择".into();
        s.rule_search_edit.replace_text("节点选择");
    });
    rt.frame(0.10);
    assert!(rt.find("rule-empty-state").is_none());
}

#[test]
fn icon_only_buttons_expose_button_role_and_descriptive_labels() {
    let assert_icon_btn = |rt: &Runtime<UiState>, key: &str| {
        let info = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(key))
            .unwrap_or_else(|| panic!("expected icon button '{key}' to be mounted"));
        assert_eq!(
            info.role, "button",
            "icon button '{key}' must set role(\"button\")"
        );
        assert!(
            info.label.as_deref().is_some_and(|l| !l.trim().is_empty()),
            "icon button '{key}' must set a non-empty descriptive label, got {:?}",
            info.label
        );
    };

    let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
    app.page = Page::Overview;
    app.toast = Some(ToastNotice::new(ToastLevel::Info, "测试通知", None, None));
    let mut rt = Runtime::new(
        UiState::new(app, None),
        shell::view,
        (1280.0, 820.0),
        Env::new(true, 2.0),
    );
    rt.frame(0.0);
    assert_icon_btn(&rt, "tb-theme");
    assert_icon_btn(&rt, "toast-close");

    rt.update(|s, _| {
        s.app.sysproxy_takeover = Some(SystemProxyTakeoverPrompt {
            endpoint: "127.0.0.1:7890".into(),
            our_port: 17890,
            kind: SystemProxyConflictKind::ActiveLocalProxy,
        });
    });
    rt.frame(0.05);
    assert_icon_btn(&rt, "sysproxy-takeover-close");

    let mut conn_app = AppState::demo_fixture(ThemePreference::Dark, false);
    conn_app.page = Page::Connections;
    let first_conn_id = conn_app.connections.connections[0].id.clone();
    conn_app.selected_conn_id = Some(first_conn_id.clone());
    let mut conn_rt = Runtime::new(
        UiState::new(conn_app, None),
        shell::view,
        (1280.0, 820.0),
        Env::new(true, 2.0),
    );
    conn_rt.frame(0.0);
    assert_icon_btn(&conn_rt, &format!("conn-x-{first_conn_id}"));
    assert_icon_btn(&conn_rt, "drawer-close");

    let mut rule_app = AppState::demo_fixture(ThemePreference::Dark, false);
    rule_app.page = Page::Rules;
    let first_prov = rule_app
        .rule_providers
        .providers
        .keys()
        .next()
        .cloned()
        .expect("provider exists");
    let mut rule_rt = Runtime::new(
        UiState::new(rule_app, None),
        shell::view,
        (1280.0, 820.0),
        Env::new(true, 2.0),
    );
    rule_rt.frame(0.0);
    assert_icon_btn(&rule_rt, &format!("rp-ref-{first_prov}"));
    assert_icon_btn(&rule_rt, "rule-up-0");

    let mut stats_app = AppState::demo_fixture(ThemePreference::Dark, false);
    stats_app.page = Page::Stats;
    stats_app.stats.tab = StatsTab::Usage;
    let mut stats_ui = UiState::new(stats_app, None);
    stats_ui.open_stats_usage_modal();
    let mut stats_rt = Runtime::new(stats_ui, shell::view, (1280.0, 820.0), Env::new(true, 2.0));
    stats_rt.frame(0.0);
    assert_icon_btn(&stats_rt, "stats-modal-close");

    let mb_app = AppState::demo_fixture(ThemePreference::Dark, false);
    let (mb_rt, _) = make_menubar_preview_runtime(mb_app, (340.0, 820.0), true);
    assert_icon_btn(&mb_rt, "mb-open-win");
    assert_icon_btn(&mb_rt, "mb-open-settings");
}

#[test]
fn scene_reference_checker_detects_unknown_scene() {
    let known: std::collections::BTreeSet<&str> =
        crate::SCENES.iter().map(|(name, _)| *name).collect();
    let extracted = extract_cli_scene_references(
        "in pure `--scene` headless mode run `--scene overview --scene definitely-missing-scene --scene <scene-name> --scene menubar*`",
    );
    assert_eq!(extracted, vec!["overview", "definitely-missing-scene"]);
    assert!(!known.contains("definitely-missing-scene"));
}

#[test]
fn settings_edit_subscription_rename_url_validation_and_960x640_layout() {
    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(32);
    let bridge = UiBridge {
        command_tx: cmd_tx,
        event_rx: ev_rx,
        on_waker_ready: None,
        on_ready: None,
        on_quit: None,
    };
    let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
    app.page = Page::Settings;
    let mut rt = Runtime::new(
        UiState::new(app, Some(bridge)),
        shell::view,
        (960.0, 640.0),
        Env::new(true, 2.0),
    );
    rt.frame(0.0);

    click_key(&mut rt, "sub-add-btn", 0.04);
    assert!(rt.find("sub-add-form").is_some());
    click_key(&mut rt, "sub-edit-nebula", 0.08);
    assert!(rt.find("sub-add-form").is_none());
    assert!(rt.find("sub-edit-form").is_some());
    assert_eq!(rt.state.sub_edit_name_edit.text, "Nebula Cloud");
    assert_eq!(
        cmd_rx
            .try_recv()
            .expect("LoadSubscriptionSource dispatched"),
        UiCommand::LoadSubscriptionSource("nebula".into())
    );
    let ([fx, _, fw, _], _) = rt
        .presented("sub-edit-form")
        .expect("sub-edit-form presented");
    assert!(
        fx + fw <= 960.5,
        "sub-edit-form overflows 960pt viewport: x={fx}, w={fw}"
    );

    rt.update(|s, _| {
        s.sub_edit_name_edit.clear();
    });
    rt.frame(0.10);
    click_key(&mut rt, "sub-edit-save", 0.12);
    assert!(rt.find("sub-edit-error").is_some());
    assert!(rt.find("toast-card").is_none());
    assert!(cmd_rx.try_recv().is_err());
    let (name_rect, _) = rt
        .presented("sub-edit-name-in")
        .expect("sub-edit-name-in presented");
    let (err_rect, _) = rt
        .presented("sub-edit-error")
        .expect("sub-edit-error presented");
    assert_eq!(
        rect_intersection_area(name_rect, err_rect),
        0.0,
        "sub-edit-error ({err_rect:?}) must not overlap sub-edit-name-in ({name_rect:?})"
    );

    click_key(&mut rt, "sub-edit-name-in", 0.15);
    rt.key(KeyEvent {
        key: Key::Text("主力节点".into()),
        mods: Mods::default(),
    });
    rt.frame(0.17);
    assert!(rt.find("sub-edit-error").is_none());
    click_key(&mut rt, "sub-edit-save", 0.20);
    assert_eq!(
        cmd_rx
            .try_recv()
            .expect("EditSubscription rename dispatched"),
        UiCommand::EditSubscription {
            id: "nebula".into(),
            name: "主力节点".into(),
            source: None,
        }
    );
    assert!(rt.find("sub-edit-form").is_none());
    assert_eq!(rt.state.app.settings.subscriptions[0].name, "主力节点");

    click_key(&mut rt, "sub-edit-nebula", 0.24);
    assert_eq!(
        cmd_rx.try_recv().expect("second LoadSubscriptionSource"),
        UiCommand::LoadSubscriptionSource("nebula".into())
    );
    ev_tx
        .send(BackendEvent::SubscriptionSourceLoaded {
            id: "nebula".into(),
            source: Some("https://old.example/sub?token=abc".into()),
        })
        .expect("send loaded source");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    rt.frame(0.26);
    assert_eq!(
        rt.state.sub_edit_source_edit.text,
        "https://old.example/sub?token=abc"
    );

    rt.update(|s, _| {
        s.sub_edit_name_edit.replace_text("主力节点二");
    });
    rt.frame(0.27);
    click_key(&mut rt, "sub-edit-save", 0.275);
    assert_eq!(
        cmd_rx
            .try_recv()
            .expect("rename with unchanged prefilled URL must send source: None"),
        UiCommand::EditSubscription {
            id: "nebula".into(),
            name: "主力节点二".into(),
            source: None,
        }
    );
    assert!(rt.find("sub-edit-form").is_none());

    click_key(&mut rt, "sub-edit-nebula", 0.28);
    assert_eq!(
        cmd_rx.try_recv().expect("third LoadSubscriptionSource"),
        UiCommand::LoadSubscriptionSource("nebula".into())
    );
    ev_tx
        .send(BackendEvent::SubscriptionSourceLoaded {
            id: "nebula".into(),
            source: Some("https://old.example/sub?token=abc".into()),
        })
        .expect("send loaded source again");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
        s.sub_edit_source_edit
            .replace_text("https://new.example/sub?token=xyz");
        s.sub_edit_source_dirty = true;
    });
    rt.frame(0.29);
    click_key(&mut rt, "sub-edit-save", 0.30);
    assert_eq!(
        cmd_rx
            .try_recv()
            .expect("EditSubscription URL update dispatched"),
        UiCommand::EditSubscription {
            id: "nebula".into(),
            name: "主力节点二".into(),
            source: Some("https://new.example/sub?token=xyz".into()),
        }
    );
    assert!(rt.state.sub_edit_saving);
    assert!(rt.find("sub-edit-form").is_some());

    ev_tx
        .send(BackendEvent::SubscriptionEditFinished {
            id: "nebula".into(),
            ok: false,
            error: Some("订阅链接返回 HTTP 502".into()),
        })
        .expect("send failed edit");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    rt.frame(0.32);
    assert!(!rt.state.sub_edit_saving);
    assert!(rt.find("sub-edit-form").is_some());
    assert!(rt.find("sub-edit-error").is_some());
    assert_eq!(
        rt.state.sub_edit_source_edit.text,
        "https://new.example/sub?token=xyz"
    );

    ev_tx
        .send(BackendEvent::SubscriptionEditFinished {
            id: "nebula".into(),
            ok: true,
            error: None,
        })
        .expect("send succeeded edit");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    rt.frame(0.35);
    assert!(rt.find("sub-edit-form").is_none());

    click_key(&mut rt, "sub-edit-nebula", 0.37);
    assert_eq!(
        cmd_rx.try_recv().expect("fourth LoadSubscriptionSource"),
        UiCommand::LoadSubscriptionSource("nebula".into())
    );
    ev_tx
        .send(BackendEvent::SubscriptionSourceLoaded {
            id: "nebula".into(),
            source: Some("https://new.example/sub?token=xyz".into()),
        })
        .expect("send loaded source for clear-to-keep");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
        s.sub_edit_name_edit.replace_text("清空链接改名");
        s.sub_edit_source_edit.clear();
        s.sub_edit_source_dirty = true;
    });
    rt.frame(0.39);
    click_key(&mut rt, "sub-edit-save", 0.41);
    assert_eq!(
        cmd_rx
            .try_recv()
            .expect("clearing loaded URL must save rename-only with source: None"),
        UiCommand::EditSubscription {
            id: "nebula".into(),
            name: "清空链接改名".into(),
            source: None,
        }
    );
    assert!(rt.find("sub-edit-form").is_none());

    click_key(&mut rt, "sub-edit-nebula", 0.43);
    assert_eq!(
        cmd_rx.try_recv().expect("fifth LoadSubscriptionSource"),
        UiCommand::LoadSubscriptionSource("nebula".into())
    );
    rt.update(|s, _| {
        s.sub_edit_source_edit
            .replace_text("https://slow.example/sub");
        s.sub_edit_source_dirty = true;
    });
    rt.frame(0.45);
    click_key(&mut rt, "sub-edit-save", 0.47);
    assert!(rt.state.sub_edit_saving);
    assert_eq!(
        cmd_rx.try_recv().expect("slow URL edit dispatched"),
        UiCommand::EditSubscription {
            id: "nebula".into(),
            name: "清空链接改名".into(),
            source: Some("https://slow.example/sub".into()),
        }
    );
    click_key(&mut rt, "sub-edit-cancel", 0.49);
    assert!(rt.find("sub-edit-form").is_none());
    click_key(&mut rt, "sub-edit-nebula", 0.51);
    assert_eq!(
        cmd_rx.try_recv().expect("sixth LoadSubscriptionSource"),
        UiCommand::LoadSubscriptionSource("nebula".into())
    );
    rt.update(|s, _| {
        s.sub_edit_name_edit.replace_text("InProgressEdit");
    });
    rt.frame(0.53);
    ev_tx
        .send(BackendEvent::SubscriptionEditFinished {
            id: "nebula".into(),
            ok: true,
            error: None,
        })
        .expect("send stale edit finished");
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    rt.frame(0.55);
    assert!(
        rt.find("sub-edit-form").is_some(),
        "stale SubscriptionEditFinished from cancelled save must not close reopened form"
    );
    assert_eq!(rt.state.sub_edit_name_edit.text, "InProgressEdit");
}

#[test]
fn no_fill_combined_with_dissolve_in_ui_crate() {
    fn is_ident_byte(b: u8) -> bool {
        b.is_ascii_alphanumeric() || b == b'_'
    }

    fn strip_comments_and_strings(src: &str) -> String {
        let bytes = src.as_bytes();
        let len = bytes.len();
        let mut out = String::with_capacity(len);
        let mut i = 0;
        while i < len {
            if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'/' {
                while i < len && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                let mut depth = 1usize;
                i += 2;
                while i < len && depth > 0 {
                    if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                        depth += 1;
                        i += 2;
                    } else if i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                        depth -= 1;
                        i += 2;
                    } else {
                        if bytes[i] == b'\n' {
                            out.push('\n');
                        }
                        i += 1;
                    }
                }
                continue;
            }
            if bytes[i] == b'r'
                && (i == 0
                    || !is_ident_byte(bytes[i - 1])
                    || (bytes[i - 1] == b'b' && (i == 1 || !is_ident_byte(bytes[i - 2]))))
            {
                let mut j = i + 1;
                while j < len && bytes[j] == b'#' {
                    j += 1;
                }
                if j < len && bytes[j] == b'"' {
                    let hashes = j - (i + 1);
                    i = j + 1;
                    while i < len {
                        if bytes[i] == b'"'
                            && i + hashes < len
                            && bytes[i + 1..=i + hashes].iter().all(|&b| b == b'#')
                        {
                            i += 1 + hashes;
                            break;
                        }
                        if bytes[i] == b'\n' {
                            out.push('\n');
                        }
                        i += 1;
                    }
                    out.push(' ');
                    continue;
                }
            }
            if bytes[i] == b'"' {
                i += 1;
                while i < len && bytes[i] != b'"' {
                    if bytes[i] == b'\\' && i + 1 < len {
                        i += 2;
                    } else {
                        if bytes[i] == b'\n' {
                            out.push('\n');
                        }
                        i += 1;
                    }
                }
                if i < len {
                    i += 1;
                }
                out.push(' ');
                continue;
            }
            if bytes[i] == b'\'' {
                if i + 3 < len && bytes[i + 1] == b'\\' && bytes[i + 3] == b'\'' {
                    i += 4;
                    out.push(' ');
                    continue;
                }
                if i + 2 < len
                    && bytes[i + 1] != b'\''
                    && bytes[i + 1] != b'\\'
                    && bytes[i + 2] == b'\''
                {
                    i += 3;
                    out.push(' ');
                    continue;
                }
            }
            out.push(bytes[i] as char);
            i += 1;
        }
        out
    }

    fn is_method_call(bytes: &[u8], dot_pos: usize, name: &str) -> bool {
        if bytes[dot_pos] != b'.'
            || (dot_pos > 0 && bytes[dot_pos - 1] == b'.')
            || (dot_pos + 1 < bytes.len() && bytes[dot_pos + 1] == b'.')
        {
            return false;
        }
        let mut i = dot_pos + 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let start = i;
        while i < bytes.len() && is_ident_byte(bytes[i]) {
            i += 1;
        }
        if &bytes[start..i] != name.as_bytes() {
            return false;
        }
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        i < bytes.len() && bytes[i] == b'('
    }

    fn chain_has_own_fill(bytes: &[u8], dot_pos: usize) -> bool {
        let mut depth = 0usize;
        let mut i = dot_pos;
        while i > 0 {
            i -= 1;
            match bytes[i] {
                b')' | b'}' | b']' => depth += 1,
                b'(' | b'{' | b'[' => {
                    if depth == 0 {
                        break;
                    }
                    depth -= 1;
                }
                b';' | b',' | b'=' if depth == 0 => break,
                b'.' if depth == 0 && is_method_call(bytes, i, "fill") => return true,
                _ => {}
            }
        }

        depth = 0;
        i = dot_pos + 1;
        while i < bytes.len() {
            match bytes[i] {
                b'(' | b'{' | b'[' => depth += 1,
                b')' | b'}' | b']' => {
                    if depth == 0 {
                        break;
                    }
                    depth -= 1;
                }
                b';' | b',' if depth == 0 => break,
                b'.' if depth == 0 && is_method_call(bytes, i, "fill") => return true,
                _ => {}
            }
            i += 1;
        }
        false
    }

    fn find_fill_dissolve_violations(src: &str) -> Vec<usize> {
        let cleaned = strip_comments_and_strings(src);
        let bytes = cleaned.as_bytes();
        let mut violations = Vec::new();
        for i in 0..bytes.len() {
            if bytes[i] == b'.'
                && is_method_call(bytes, i, "dissolve")
                && chain_has_own_fill(bytes, i)
            {
                let line = bytes[..i].iter().filter(|&&b| b == b'\n').count() + 1;
                violations.push(line);
            }
        }
        violations
    }

    assert_eq!(
        find_fill_dissolve_violations("col().fill(p.pop).border(1.0, p.line).dissolve().child(a);"),
        vec![1]
    );
    assert_eq!(
        find_fill_dissolve_violations("col().dissolve().fill(p.pop).child(a);"),
        vec![1]
    );
    let pre_fix_toast_card = r#"
        let mut body = col()
            .key("toast-card")
            .w(380.0)
            .padding(14.0)
            .gap(8.0)
            .radius(R_MD)
            .continuous_corners()
            .backdrop_blur(14.0)
            .fill(p.pop.alpha(if p.dark { 0.88 } else { 0.92 }))
            .border(1.0, p.line2)
            .shadow(10.0, 28.0, p.shadow_color(if p.dark { 0.55 } else { 0.20 }))
            .dissolve()
            .transition(Transition::offset(0.0, 14.0))
            .child(row().child(el().fill(dot_color)));
    "#;
    assert_eq!(find_fill_dissolve_violations(pre_fix_toast_card), vec![13]);
    let reversed_with_braces = r#"
        col()
            .dissolve()
            .shadow(10.0, 28.0, p.shadow_color(if p.dark { 0.55 } else { 0.20 }))
            .fill(p.pop.alpha(if p.dark { 0.88 } else { 0.92 }))
            .child(a);
    "#;
    assert_eq!(find_fill_dissolve_violations(reversed_with_braces), vec![3]);
    assert_eq!(
        find_fill_dissolve_violations(
            "col().fill(p.pop).on_press(|st: &mut UiState| { st.x = 1; }).dissolve();"
        ),
        vec![1]
    );
    assert_eq!(
        find_fill_dissolve_violations("el().dissolve().child(el().fill(p.pop)).fill(p.card);"),
        vec![1]
    );
    assert!(
        find_fill_dissolve_violations(
            "el().dissolve().child(el().fill(p.pop)).child(el().fill(p.card));"
        )
        .is_empty()
    );
    assert!(find_fill_dissolve_violations("el().child(el().fill(p.pop)).dissolve();").is_empty());
    assert!(
        find_fill_dissolve_violations(
            "col().fill(p.bg).child(el().dissolve().child(text(\"hi\")));"
        )
        .is_empty()
    );

    let ui_src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");

    let mut offenders = Vec::new();
    for path in ui_source_files(&ui_src) {
        let src = std::fs::read_to_string(&path).expect("read ui source");
        for line in find_fill_dissolve_violations(&src) {
            offenders.push(format!("{}:{line}", path.display()));
        }
    }
    assert!(
        offenders.is_empty(),
        "combining `.fill(...)` with `.dissolve()` activates additive PlusLighter blending on the element's own fill and blows cards out to white:\n{}",
        offenders.join("\n")
    );
}

#[test]
fn toast_detail_expand_and_collapse_holds_bounds_and_emits_zero_plus_lighter_across_themes_and_materials()
 {
    use meowoo_model::WindowMaterial;
    use rune::render::{Blend, Instance, LayerSpec};

    let plus_lighter_marker = Instance::begin_layer(
        [0.0; 4],
        [0.0; 4],
        LayerSpec {
            blend: Blend::PlusLighter,
            ..Default::default()
        },
    );
    let kind_layer = plus_lighter_marker.params[1];
    let plus_lighter_flag = plus_lighter_marker.params[0];

    let assert_no_plus_lighter = |rt: &Runtime<UiState>, label: &str| {
        let count = rt
            .instances
            .iter()
            .filter(|inst| {
                (inst.params[1] - kind_layer).abs() < 0.01
                    && (inst.params[0] - plus_lighter_flag).abs() < 0.01
            })
            .count();
        assert_eq!(
            count, 0,
            "{label}: emitted {count} Blend::PlusLighter layer instances"
        );
    };

    let dt = 1.0 / 60.0;

    for (theme, dark, material) in [
        (ThemePreference::Dark, true, WindowMaterial::Solid),
        (ThemePreference::Light, false, WindowMaterial::Solid),
        (ThemePreference::Dark, true, WindowMaterial::Glass),
        (ThemePreference::Light, false, WindowMaterial::Glass),
    ] {
        let mut app = AppState::demo_fixture(theme, false);
        app.page = Page::Overview;
        app.settings.window_material = material;
        app.toast = None;
        let mut rt = Runtime::new(
            UiState::new(app, None),
            shell::view,
            (960.0, 640.0),
            Env::new(dark, 2.0),
        );
        rt.frame(0.0);
        rt.update(|s, _| {
            s.show_toast_with_detail(
                ToastLevel::Error,
                "下载订阅失败",
                Some("无法连接到订阅服务器，目标地址拒绝连接，请检查链接或服务状态。".into()),
                Some(
                    "target: https://sub.nebula.example\nkind: ConnectionRefused\nerror: tcp connect error: Connection refused (os error 61)"
                        .into(),
                ),
            );
        });
        for f in 0..40 {
            rt.frame(dt);
            assert_no_plus_lighter(&rt, &format!("{theme:?}/{material:?} enter frame {f}"));
        }

        let check_frame = |rt: &Runtime<UiState>, phase: &str, frame_idx: usize| {
            let label = format!("{theme:?}/{material:?} {phase} frame {frame_idx}");
            assert_no_plus_lighter(rt, &label);

            let ([cx, cy, cw, ch], _) = rt
                .presented("toast-card")
                .unwrap_or_else(|| panic!("{label}: toast-card must remain presented"));
            assert!(
                ((cy + ch) - 620.0).abs() <= 1.0,
                "{label}: toast-card bottom {} drifted from pinned 620.0 (rect=[{cx}, {cy}, {cw}, {ch}])",
                cy + ch
            );

            let assert_inside_card = |rect: [f32; 4], desc: &str| {
                let [x, y, w, h] = rect;
                assert!(
                    x >= cx - 0.5
                        && y >= cy - 0.5
                        && x + w <= cx + cw + 0.5
                        && y + h <= cy + ch + 0.5,
                    "{label}: {desc} rect [{x}, {y}, {w}, {h}] overflowed toast-card [{cx}, {cy}, {cw}, {ch}]"
                );
            };

            let mut detail_rects: Vec<([f32; 4], bool)> = Vec::new();
            let mut action_rects: Vec<([f32; 4], bool)> = Vec::new();
            for el in rt.elements() {
                let Some(key) = el.key.as_deref() else {
                    continue;
                };
                if !key.starts_with("toast-") || key == "toast-card" || key == "toast-card-body" {
                    continue;
                }
                assert_inside_card(el.rect, &format!("{key} (el.rect, exiting={})", el.exiting));
                if !el.exiting
                    && let Some((presented_rect, _)) = rt.presented(key)
                {
                    assert_inside_card(presented_rect, &format!("{key} (presented)"));
                }
                if key == "toast-detail-box" {
                    detail_rects.push((el.rect, el.exiting));
                } else if key == "toast-actions" {
                    action_rects.push((el.rect, el.exiting));
                }
            }

            if let Some((detail_rect, _)) = rt.presented("toast-detail-box") {
                detail_rects.push((detail_rect, false));
            }
            if let Some((actions_rect, _)) = rt.presented("toast-actions") {
                action_rects.push((actions_rect, false));
            }
            for &(detail_rect, detail_exiting) in &detail_rects {
                for &(actions_rect, actions_exiting) in &action_rects {
                    assert_eq!(
                        rect_intersection_area(detail_rect, actions_rect),
                        0.0,
                        "{label}: toast-detail-box (exiting={detail_exiting}) {detail_rect:?} overlapped toast-actions (exiting={actions_exiting}) {actions_rect:?}"
                    );
                }
            }

            if dark {
                let scale = 2.0f32;
                let card_px = [cx * scale, cy * scale, cw * scale, ch * scale];
                for inst in &rt.instances {
                    if inst.params[1] == 0.0
                        && inst.fill[3] >= 0.7
                        && (inst.rect[2] - card_px[2]).abs() <= 4.0
                        && (inst.rect[3] - card_px[3]).abs() <= 4.0
                        && (inst.rect[0] - card_px[0]).abs() <= 4.0
                        && (inst.rect[1] - card_px[1]).abs() <= 4.0
                    {
                        let luma =
                            0.2126 * inst.fill[0] + 0.7152 * inst.fill[1] + 0.0722 * inst.fill[2];
                        assert!(
                            luma < 0.35,
                            "{label}: dark toast-card fill luminance {luma:.3} blew out (rgba={:?})",
                            inst.fill
                        );
                    }
                }
            }
        };

        check_frame(&rt, "initial", 0);

        click_key(&mut rt, "toast-more", dt);
        assert!(rt.state.app.toast_details_open);
        check_frame(&rt, "expand", 0);
        for f in 1..40 {
            rt.frame(dt);
            check_frame(&rt, "expand", f);
        }
        assert!(rt.find("toast-detail-box").is_some());
        assert!(rt.find("toast-copy").is_some());
        assert!(rt.find("toast-collapse").is_some());

        click_key(&mut rt, "toast-collapse", dt);
        assert!(!rt.state.app.toast_details_open);
        check_frame(&rt, "collapse", 0);
        for f in 1..40 {
            rt.frame(dt);
            check_frame(&rt, "collapse", f);
        }
        assert!(rt.find("toast-detail-box").is_none());
        assert!(rt.find("toast-more").is_some());
        assert!(
            !rt.elements().iter().any(|el| el.exiting
                && matches!(
                    el.key.as_deref(),
                    Some("toast-detail-box" | "toast-copy" | "toast-collapse")
                )),
            "{theme:?}/{material:?}: collapsed toast must not leave exiting detail or action nodes"
        );

        click_key(&mut rt, "toast-more", dt);
        assert!(rt.state.app.toast_details_open);
        check_frame(&rt, "re-expand", 0);
        for f in 1..40 {
            rt.frame(dt);
            check_frame(&rt, "re-expand", f);
        }
        assert!(rt.find("toast-detail-box").is_some());

        rt.update(|s, _| {
            s.show_toast_with_detail(
                ToastLevel::Error,
                "切换核心失败",
                Some("新版本核心启动超时，已自动回退到上一可用版本。".into()),
                Some("stage: health-check\nreason: timeout after 5s".into()),
            );
        });
        assert!(!rt.state.app.toast_details_open);
        for f in 0..40 {
            rt.frame(dt);
            check_frame(&rt, "replace-expanded", f);
            assert!(
                !rt.elements()
                    .iter()
                    .any(|el| el.key.as_deref() == Some("toast-detail-box")),
                "{theme:?}/{material:?} replace-expanded frame {f}: toast-detail-box must not linger after toast replacement"
            );
        }
        assert!(rt.find("toast-more").is_some());

        rt.update(|s, _| {
            s.show_toast(ToastLevel::Success, "配置已保存", None);
        });
        for f in 0..40 {
            rt.frame(dt);
            check_frame(&rt, "replace-compact", f);
        }
        rt.update(|s, _| {
            s.app.toast = None;
            s.app.toast_details_open = false;
        });
        for f in 0..40 {
            rt.frame(dt);
            assert_no_plus_lighter(&rt, &format!("{theme:?}/{material:?} dismiss frame {f}"));
        }
    }

    let mut takeover_app = AppState::demo_fixture(ThemePreference::Light, false);
    takeover_app.sysproxy_takeover = None;
    let mut takeover_rt = Runtime::new(
        UiState::new(takeover_app, None),
        shell::view,
        (960.0, 640.0),
        Env::new(false, 2.0),
    );
    takeover_rt.frame(0.0);
    takeover_rt.update(|s, _| {
        s.app.sysproxy_takeover = Some(SystemProxyTakeoverPrompt {
            endpoint: "127.0.0.1:7890".into(),
            our_port: 17890,
            kind: SystemProxyConflictKind::ActiveLocalProxy,
        });
    });
    for f in 0..40 {
        takeover_rt.frame(dt);
        assert_no_plus_lighter(
            &takeover_rt,
            &format!("sysproxy-takeover-card enter frame {f}"),
        );
    }
    takeover_rt.update(|s, _| {
        s.app.sysproxy_takeover = None;
    });
    for f in 0..40 {
        takeover_rt.frame(dt);
        assert_no_plus_lighter(
            &takeover_rt,
            &format!("sysproxy-takeover-card exit frame {f}"),
        );
    }

    let mut stats_app = AppState::demo_fixture(ThemePreference::Light, false);
    stats_app.page = Page::Stats;
    stats_app.stats.tab = StatsTab::Usage;
    let mut stats_rt = Runtime::new(
        UiState::new(stats_app, None),
        shell::view,
        (960.0, 640.0),
        Env::new(false, 2.0),
    );
    stats_rt.frame(0.0);
    stats_rt.update(|s, _| {
        s.open_stats_usage_modal();
    });
    for f in 0..40 {
        stats_rt.frame(dt);
        assert_no_plus_lighter(&stats_rt, &format!("stats-usage-modal enter frame {f}"));
    }
    stats_rt.update(|s, _| {
        s.stats_config_modal_open = false;
    });
    for f in 0..40 {
        stats_rt.frame(dt);
        assert_no_plus_lighter(&stats_rt, &format!("stats-usage-modal exit frame {f}"));
    }
}

#[test]
fn settings_sysproxy_bypass_keeps_draft_and_retries_when_queue_is_full() {
    for (action, expected) in [
        (
            "set-sysproxy-bypass-save",
            vec!["127.0.0.1".into(), "corp.local".into()],
        ),
        (
            "set-sysproxy-bypass-reset",
            meowoo_model::default_system_proxy_bypass(),
        ),
    ] {
        let (mut rt, _rx) = make_runtime(Page::Settings);
        let (full, commands) = mpsc::sync_channel(1);
        full.try_send(UiCommand::ReloadConfig).unwrap();
        rt.update(|s, tx| {
            s.bridge.as_mut().unwrap().command_tx = full;
            s.app.settings.system_proxy_bypass = vec!["office.local".into()];
            tx.scroll_center_in_instant("content-scroll", "set-sysproxy-bypass-row");
        });
        rt.frame(0.05);
        click_key(&mut rt, "set-sysproxy-bypass-edit", 0.1);
        rt.frame(0.5);
        click_key(&mut rt, "set-sysproxy-bypass-in", 0.6);
        let draft = "127.0.0.1, corp.local\n127.0.0.1";
        replace_focused_input_via_keyboard(&mut rt, draft, 0.7);
        click_key(&mut rt, action, 0.8);
        assert_eq!(rt.state.sysproxy_bypass_edit.text, draft);
        assert_eq!(rt.state.app.settings.system_proxy_bypass, ["office.local"]);
        assert!(
            texts_under_key(&rt, "set-sysproxy-bypass-error")
                .join("")
                .contains("重试")
        );
        assert_eq!(commands.try_recv().unwrap(), UiCommand::ReloadConfig);
        rt.frame(1.2);
        click_key(&mut rt, action, 1.3);
        assert!(!rt.state.sysproxy_bypass_open);
        assert!(rt.state.sysproxy_bypass_error.is_none());
        assert_eq!(rt.state.app.settings.system_proxy_bypass, expected);
        assert_eq!(
            commands.try_recv().unwrap(),
            UiCommand::SetSystemProxyBypass(expected)
        );
    }
}

#[test]
fn settings_sysproxy_bypass_editor_validates_saves_resets_and_fits_both_viewports() {
    use meowoo_model::default_system_proxy_bypass;

    for (theme, dark) in [
        (ThemePreference::Dark, true),
        (ThemePreference::Light, false),
    ] {
        for (w, h) in [(960.0_f32, 640.0_f32), (1280.0_f32, 820.0_f32)] {
            let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
            let (_ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(32);
            let bridge = UiBridge {
                command_tx: cmd_tx,
                event_rx: ev_rx,
                on_waker_ready: None,
                on_ready: None,
                on_quit: None,
            };

            let mut app = AppState::demo_fixture(theme, false);
            app.page = Page::Settings;
            let mut rt = Runtime::new(
                UiState::new(app, Some(bridge)),
                shell::view,
                (w, h),
                Env::new(dark, 2.0),
            );
            rt.on_key = Some(on_key);
            rt.frame(0.0);

            rt.wheel(w * 0.6, h * 0.5, -240.0);
            rt.frame(0.02);

            let summary_texts = texts_under_key(&rt, "set-sysproxy-bypass-summary");
            assert!(
                summary_texts
                    .iter()
                    .any(|s| s.contains("默认优先遵循系统 /etc/hosts")),
                "{theme:?} {w}x{h}: summary must mention /etc/hosts precedence, got {summary_texts:?}"
            );
            let count_texts = texts_under_key(&rt, "set-sysproxy-bypass-count");
            assert!(
                count_texts.iter().any(|s| s.contains("9 项")),
                "{theme:?} {w}x{h}: expected default 9 项 badge, got {count_texts:?}"
            );
            assert!(rt.find("set-sysproxy-bypass-form").is_none());

            click_key(&mut rt, "set-sysproxy-bypass-edit", 0.05);
            rt.frame(0.35);
            assert!(rt.find("set-sysproxy-bypass-form").is_some());
            assert!(rt.find("set-sysproxy-bypass-in").is_some());
            assert!(rt.find("set-sysproxy-bypass-reset").is_some());
            assert!(rt.find("set-sysproxy-bypass-cancel").is_some());
            assert!(rt.find("set-sysproxy-bypass-save").is_some());

            let (form_rect, _) = rt
                .presented("set-sysproxy-bypass-form")
                .expect("bypass form presented");
            assert!(
                form_rect[0] >= SIDEBAR_WIDTH && form_rect[0] + form_rect[2] <= w,
                "{theme:?} {w}x{h}: form horizontal bounds overflow: {form_rect:?}"
            );

            for (bad_raw, expected_substr, t) in [
                ("127.0.0.1, -setwebproxy", "不能以「-」开头", 0.40),
                ("127.0.0.1\nbad host.local", "包含空白字符", 0.50),
            ] {
                click_key(&mut rt, "set-sysproxy-bypass-in", t);
                replace_focused_input_via_keyboard(&mut rt, bad_raw, t + 0.02);
                click_key(&mut rt, "set-sysproxy-bypass-save", t + 0.04);
                rt.frame(t + 0.08);

                assert!(
                    cmd_rx.try_recv().is_err(),
                    "invalid bypass '{bad_raw}' must not dispatch SetSystemProxyBypass"
                );
                assert!(rt.find("toast-card").is_none());
                assert!(rt.find("set-sysproxy-bypass-form").is_some());
                let err_texts = texts_under_key(&rt, "set-sysproxy-bypass-error");
                assert!(
                    err_texts.iter().any(|s| s.contains(expected_substr)),
                    "{theme:?} {w}x{h}: expected '{expected_substr}', got {err_texts:?}"
                );
                let (in_rect, _) = rt
                    .presented("set-sysproxy-bypass-in")
                    .expect("input presented");
                let (err_rect, _) = rt
                    .presented("set-sysproxy-bypass-error")
                    .expect("error presented");
                assert_eq!(
                    rect_intersection_area(in_rect, err_rect),
                    0.0,
                    "set-sysproxy-bypass-error must not overlap set-sysproxy-bypass-in"
                );
            }

            click_key(&mut rt, "set-sysproxy-bypass-in", 0.60);
            replace_focused_input_via_keyboard(&mut rt, "127.0.0.1, corp.local; 127.0.0.1", 0.62);
            assert!(rt.find("set-sysproxy-bypass-error").is_none());
            click_key(&mut rt, "set-sysproxy-bypass-save", 0.65);
            rt.frame(0.70);
            assert_eq!(
                cmd_rx.try_recv().expect("SetSystemProxyBypass dispatched"),
                UiCommand::SetSystemProxyBypass(vec!["127.0.0.1".into(), "corp.local".into(),])
            );
            assert!(rt.find("set-sysproxy-bypass-form").is_none());
            assert!(
                texts_under_key(&rt, "set-sysproxy-bypass-count")
                    .iter()
                    .any(|s| s.contains("2 项"))
            );

            click_key(&mut rt, "set-sysproxy-bypass-edit", 0.75);
            rt.frame(0.80);
            click_key(&mut rt, "set-sysproxy-bypass-in", 0.82);
            replace_focused_input_via_keyboard(&mut rt, "   ", 0.84);
            click_key(&mut rt, "set-sysproxy-bypass-save", 0.86);
            rt.frame(0.90);
            assert_eq!(
                cmd_rx
                    .try_recv()
                    .expect("empty SetSystemProxyBypass dispatched"),
                UiCommand::SetSystemProxyBypass(Vec::new())
            );
            assert!(
                texts_under_key(&rt, "set-sysproxy-bypass-count")
                    .iter()
                    .any(|s| s.contains("0 项"))
            );

            click_key(&mut rt, "set-sysproxy-bypass-edit", 0.95);
            rt.frame(1.00);
            click_key(&mut rt, "set-sysproxy-bypass-reset", 1.02);
            rt.frame(1.06);
            assert_eq!(
                cmd_rx
                    .try_recv()
                    .expect("reset SetSystemProxyBypass dispatched"),
                UiCommand::SetSystemProxyBypass(default_system_proxy_bypass())
            );
            assert!(rt.find("set-sysproxy-bypass-form").is_none());
            assert!(
                texts_under_key(&rt, "set-sysproxy-bypass-count")
                    .iter()
                    .any(|s| s.contains("9 项"))
            );
        }
    }

    for (scene_name, dark) in [
        ("settings-sysproxy-bypass", true),
        ("settings-sysproxy-bypass-light", false),
    ] {
        let (_, init) = crate::SCENES
            .iter()
            .find(|(name, _)| *name == scene_name)
            .unwrap_or_else(|| panic!("missing scene {scene_name}"));
        let mut rt = Runtime::new(
            UiState::new(AppState::demo_fixture(ThemePreference::Dark, false), None),
            shell::view,
            (960.0, 640.0),
            Env::new(dark, 2.0),
        );
        rt.update(|s, _| init(s));
        rt.frame(0.0);
        rt.wheel(640.0, 400.0, -240.0);
        rt.frame(0.05);
        assert!(rt.find("set-sysproxy-bypass-form").is_some());
        assert!(rt.find("set-sysproxy-bypass-in").is_some());
        let (in_rect, _) = rt
            .presented("set-sysproxy-bypass-in")
            .unwrap_or_else(|| panic!("{scene_name}: set-sysproxy-bypass-in not presented"));
        assert!(
            in_rect[0] >= SIDEBAR_WIDTH && in_rect[0] + in_rect[2] <= 960.0 && in_rect[3] >= 40.0,
            "{scene_name}: unexpected bypass input bounds {in_rect:?}"
        );
    }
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
fn settings_core_up_to_date_matches_app_update_green_and_formats_non_semver_tags() {
    use crate::SCENES;
    use meowoo_model::CompatibilityStatus;

    for (scene_name, dark) in [
        ("settings-core-alpha-uptodate", true),
        ("settings-core-alpha-uptodate-light", false),
    ] {
        let pal = Palette::for_mode(dark);
        let init = SCENES
            .iter()
            .find(|(name, _)| *name == scene_name)
            .map(|(_, f)| *f)
            .unwrap_or_else(|| panic!("missing scene {scene_name}"));
        for size in [(960.0, 640.0), (1280.0, 820.0)] {
            let mut rt = Runtime::new(
                UiState::new(AppState::default(), None),
                shell::view,
                size,
                Env::new(dark, 2.0),
            );
            rt.update(|s, _| init(s));
            rt.frame(0.0);
            rt.wheel(size.0 * 0.6, size.1 * 0.5, -720.0);
            rt.frame(0.05);

            let ([rx, ry, rw, rh], _) = rt
                .presented("core-update-row")
                .unwrap_or_else(|| panic!("{scene_name} {size:?}: core-update-row missing"));
            let texts = texts_under_key(&rt, "core-update-row");
            assert!(
                texts.iter().any(|t| t == "v0.31.3-alpha+d0ab7e4"),
                "{scene_name} {size:?}: expected version badge, got {texts:?}"
            );
            assert!(
                texts.iter().any(|t| t == "未验证版本"),
                "{scene_name} {size:?}: expected 未验证版本 pill, got {texts:?}"
            );
            assert!(
                texts.iter().any(|t| t == "当前已是最新 Alpha 版"),
                "{scene_name} {size:?}: expected Alpha up-to-date copy, got {texts:?}"
            );

            let sub_el = rt
                .elements()
                .into_iter()
                .find(|el| el.text.as_deref() == Some("当前已是最新 Alpha 版"))
                .expect("alpha up-to-date subtitle");
            assert_eq!(sub_el.text_color, Some(pal.good_ink));

            let pill_el = rt
                .elements()
                .into_iter()
                .find(|el| el.text.as_deref() == Some("未验证版本"))
                .expect("unverified pill");
            assert_eq!(pill_el.text_color, Some(pal.warn_ink));

            for el in rt.elements() {
                if let Some(txt) = el.text.as_deref()
                    && matches!(
                        txt,
                        "meow-rs"
                            | "v0.31.3-alpha+d0ab7e4"
                            | "未验证版本"
                            | "当前已是最新 Alpha 版"
                    )
                {
                    assert!(
                        el.rect[0] >= rx - 0.5 && el.rect[0] + el.rect[2] <= rx + rw + 0.5,
                        "{scene_name} {size:?}: '{txt}' overflows row: el={:?} row=({rx},{ry},{rw},{rh})",
                        el.rect
                    );
                }
            }
        }
    }

    let (mut rt, _) = make_runtime(Page::Settings);
    rt.update(|s, _| {
        s.app.select_update_channel(UpdateChannel::Alpha);
        s.app
            .apply_event(BackendEvent::CoreStatus(CoreStatus::Upgrading {
                previous: meowoo_model::PreUpgradeCore::Alive(Default::default()),
                from_version: "0.30.0".into(),
                to_version: "Prerelease-Alpha".into(),
                stage: UpgradeStage::Downloading,
            }));
    });
    rt.wheel(640.0, 400.0, -720.0);
    rt.frame(0.05);
    let dl_texts = texts_under_key(&rt, "core-update-row");
    assert!(
        dl_texts
            .iter()
            .any(|t| t.contains("Prerelease-Alpha") && !t.contains("vPrerelease-Alpha")),
        "downloading non-SemVer tag must omit bogus v prefix: {dl_texts:?}"
    );

    rt.update(|s, _| {
        s.app
            .apply_event(BackendEvent::CoreUpdateChecked(CoreUpdateInfo {
                latest_version: "0.31.3-alpha+d0ab7e4".into(),
                channel: UpdateChannel::Alpha,
                compatibility: CompatibilityStatus::UnverifiedHigher,
                is_newer: false,
            }));
        s.app
            .apply_event(BackendEvent::CoreStatus(CoreStatus::Running {
                version: "0.31.3-alpha+d0ab7e4".into(),
                pid: Some(777),
                started_at_unix: 100,
                under_helper: true,
            }));
    });
    rt.frame(0.10);
    let done_texts = texts_under_key(&rt, "core-update-row");
    assert!(done_texts.iter().any(|t| t == "v0.31.3-alpha+d0ab7e4"));
    assert!(done_texts.iter().any(|t| t == "当前已是最新 Alpha 版"));
    assert!(done_texts.iter().any(|t| t == "未验证版本"));

    rt.update(|s, _| {
        s.app.core_update = Some(CoreUpdateInfo {
            latest_version: "Prerelease-Alpha".into(),
            channel: UpdateChannel::Alpha,
            compatibility: CompatibilityStatus::UnverifiedHigher,
            is_newer: true,
        });
    });
    rt.frame(0.15);
    let offer_texts = texts_under_key(&rt, "core-update-row");
    assert!(
        offer_texts.iter().any(|t| t == "发现 Prerelease-Alpha"),
        "non-SemVer pill must not prepend v: {offer_texts:?}"
    );
    assert!(
        offer_texts.iter().all(|t| !t.contains("vPrerelease-Alpha")),
        "must never render vPrerelease-Alpha: {offer_texts:?}"
    );
    assert!(
        offer_texts.iter().all(|t| t != "未验证版本"),
        "未验证版本 pill yields to 发现 pill when newer version is offered: {offer_texts:?}"
    );

    rt.update(|s, _| {
        s.app.core_update = None;
    });
    rt.frame(0.20);
    rt.frame(1.20);
    let idle_texts = texts_under_key(&rt, "core-update-row");
    assert!(
        idle_texts
            .iter()
            .any(|t| t.contains("升级内核时连接会短暂中断"))
    );
    assert!(idle_texts.iter().any(|t| t == "未验证版本"));
    let idle_sub = rt
        .elements()
        .into_iter()
        .find(|el| {
            el.text
                .as_deref()
                .is_some_and(|s| s.contains("升级内核时连接会短暂中断"))
        })
        .expect("idle subtitle");
    assert_eq!(idle_sub.text_color, Some(Palette::dark().ink3));

    rt.update(|s, _| {
        s.app.core_status = CoreStatus::RollingBack {
            to_version: "Prerelease-Alpha".into(),
            reason: "健康检查超时".into(),
        };
    });
    rt.frame(1.30);
    let rb_texts = texts_under_key(&rt, "core-update-row");
    assert!(
        rb_texts
            .iter()
            .any(|t| t.contains("回滚至 Prerelease-Alpha") && !t.contains("vPrerelease-Alpha")),
        "rollback text must omit bogus v prefix on non-SemVer tags: {rb_texts:?}"
    );
}

#[test]
fn app_update_shows_recovery_until_both_switches_have_a_confirmed_state() {
    use meowoo_model::UpdateRestore;
    let mut app = AppState::default();
    app.update_restore = UpdateRestore::Restoring;
    let mut rt = Runtime::new(
        UiState::new(app, None),
        shell::view,
        (960.0, 640.0),
        Env::new(true, 2.0),
    );
    rt.frame(0.0);
    assert!(rt.find("tb-update-restore").is_some());
    assert!(rt.find("tb-tun").is_none() && rt.find("tb-sysproxy").is_none());
    rt.update(|s, _| {
        s.app
            .apply_event(BackendEvent::UpdateRestore(UpdateRestore::Reconnecting))
    });
    rt.frame(0.05);
    assert!(
        texts_under_key(&rt, "tb-update-restore")
            .iter()
            .any(|text| text.contains("正在重连内核 · 端口 7890"))
    );
    rt.update(|s, _| {
        s.app
            .apply_event(BackendEvent::UpdateRestore(UpdateRestore::WaitingForPort))
    });
    rt.frame(0.1);
    assert!(
        texts_under_key(&rt, "tb-update-restore")
            .iter()
            .any(|text| text.contains("等待端口 7890 释放"))
    );
    rt.update(|s, _| {
        s.app.apply_event(BackendEvent::Tun(TunStatus::Running));
        s.app
            .apply_event(BackendEvent::SystemProxy(SystemProxyState::Ours {
                port: 7890,
            }));
        s.app
            .apply_event(BackendEvent::UpdateRestore(UpdateRestore::Idle));
    });
    rt.frame(0.3);
    rt.frame(1.0);
    assert!(rt.find("tb-update-restore").is_none());
    assert!(switch_checked(&rt, "tb-sysproxy") && switch_checked(&rt, "tb-tun"));
}

#[test]
fn stats_today_marker_centers_the_label_and_clamps_at_cycle_edges() {
    for width in [960.0, 1280.0] {
        for day in [1, 4, 17, 31] {
            let mut state =
                UiState::new(AppState::demo_fixture(ThemePreference::Dark, false), None);
            let (_, load) = crate::SCENES
                .iter()
                .find(|(name, _)| *name == "stats-usage-degraded")
                .expect("degraded scene");
            load(&mut state);
            state.app.traffic_accounting.as_of_unix = 1_796_131_200 + (day - 1) * 86_400;
            let mut rt = Runtime::new(state, shell::view, (width, 640.0), Env::new(true, 2.0));
            rt.frame(0.0);
            let ([left, _, chart_width, _], _) =
                rt.presented("stats-usage-projection-chart").expect("chart");
            let ([x, _, label_width, _], _) =
                rt.presented("stats-curve-today-label").expect("today");
            let plot_width = chart_width - 54.0;
            let marker = plot_width * (day - 1) as f32 / 30.0;
            let expected = left + (marker - label_width / 2.0).clamp(0.0, plot_width - label_width);
            assert!(
                (x - expected).abs() < 1.0,
                "day {day} at {width}: x={x}, expected={expected}, label={label_width}"
            );
        }
    }
}

#[test]
fn stats_usage_distinguishes_full_quota_from_overage() {
    let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
    app.page = Page::Stats;
    let mut rt = Runtime::new(
        UiState::new(app, None),
        shell::view,
        (1280.0, 820.0),
        Env::new(true, 2.0),
    );
    rt.frame(0.0);
    click_key(&mut rt, "stats-tab-usage", 0.05);
    click_key(&mut rt, "stats-sub-backup-local", 0.15);
    rt.update(|s, _| s.stats_calibrate_edit.replace_text("200"));
    rt.frame(0.20);
    click_key(&mut rt, "stats-calibrate-btn", 0.25);
    assert_eq!(
        texts_under_key(&rt, "stats-usage-alert-badge"),
        ["已达套餐上限"]
    );
    assert_eq!(texts_under_key(&rt, "stats-usage-remaining"), ["剩余 0 B"]);
    assert!(
        texts_under_key(&rt, "stats-usage-budget")
            .join("")
            .contains("已用完")
    );
    assert!(
        rt.state
            .app
            .toast
            .as_ref()
            .is_some_and(|notice| notice.title.contains("已达 100%"))
    );
}

#[test]
fn stats_usage_cycle_labels_wait_for_accounting_and_keep_controls_visible() {
    let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
    app.page = Page::Stats;
    app.stats.tab = StatsTab::Usage;
    app.stats.usage_telemetry_by_sub.clear();
    app.traffic_accounting = Default::default();
    let mut sub = app.settings.subscriptions[0].clone();
    sub.name = "超长订阅名称测试 · 2026 Enterprise Global BGP IPLC Premium Edition v2".into();
    sub.used_bytes = Some(185 * 1_073_741_824u64);
    sub.total_bytes = Some(200 * 1_073_741_824u64);
    sub.userinfo_synced_at_unix = None;
    sub.expire_date = Some("2027-03-18".into());
    sub.usage_sync_error = Some("HTTP 403".into());
    app.settings.usage_estimate_mut(Some(&sub.id)).reset_day = 1;
    app.settings.active_subscription_id = Some(sub.id.clone());
    app.stats.selected_subscription_id = Some(sub.id.clone());
    app.settings.subscriptions = vec![sub.clone(), sub.clone(), sub];
    app.settings.subscriptions[1].id = "second".into();
    app.settings.subscriptions[2].id = "third".into();
    let mut rt = Runtime::new(
        UiState::new(app, None),
        shell::view,
        (960.0, 640.0),
        Env::new(true, 2.0),
    );
    rt.frame(0.0);
    assert_eq!(texts_under_key(&rt, "stats-usage-used-val"), vec!["185.00"]);
    assert!(rt.find("stats-usage-projection-badge").is_none());
    assert!(
        texts_under_key(&rt, "stats-usage-budget")
            .join("")
            .contains("等待计费周期数据")
    );
    assert!(
        texts_under_key(&rt, "stats-cycle-meta")
            .join("")
            .contains("等待周期数据")
    );
    rt.update(|s, _| s.app.traffic_accounting.as_of_unix = 1_798_718_400);
    rt.frame(0.2);
    assert!(
        texts_under_key(&rt, "stats-usage-budget")
            .join("")
            .contains("明日重置")
    );
    assert!(
        !texts_under_key(&rt, "stats-usage-budget")
            .join("")
            .contains("每天")
    );
    assert_eq!(
        texts_under_key(&rt, "stats-curve-today-axis"),
        vec!["今天 12/31 · 第 31 天"]
    );
    assert_eq!(
        texts_under_key(&rt, "stats-curve-range-axis")[1],
        "下次重置 01/01 · UTC+00:00"
    );
    for key in [
        "stats-sub-second",
        "stats-sub-third",
        "stats-plan-balance-second",
        "stats-plan-active",
        "stats-plan-viewing",
        "stats-usage-view-hint",
        "stats-usage-settings-btn",
        "stats-usage-alert-badge",
        "stats-cycle-meta",
    ] {
        let ([x, _, width, _], _) = rt.presented(key).unwrap_or_else(|| panic!("missing {key}"));
        assert!(
            width > 24.0 && x + width <= 936.5,
            "{key} at {x} width {width}"
        );
    }
    click_key(&mut rt, "stats-usage-settings-btn", 0.4);
    assert!(rt.state.stats_config_modal_open);
    let ([close_x, _, close_w, _], _) = rt.presented("stats-modal-close").expect("close");
    let ([modal_x, _, modal_w, _], _) = rt.presented("stats-usage-modal").expect("modal");
    assert!(close_x + close_w <= modal_x + modal_w);
    click_key(&mut rt, "stats-modal-system-notifications", 0.5);
    rt.update(|s, _| s.stats_modal_reset_edit.replace_text("32"));
    rt.frame(0.55);
    click_key(&mut rt, "stats-modal-save", 0.6);
    assert!(switch_checked(&rt, "stats-modal-system-notifications"));
    for key in ["stats-usage-modal", "stats-modal-error", "stats-modal-save"] {
        let ([_, y, _, height], _) = rt.presented(key).unwrap_or_else(|| panic!("missing {key}"));
        assert!(
            y >= 46.0 && y + height <= 640.5,
            "{key} at {y} height {height}"
        );
    }
}

#[test]
fn stats_usage_explains_sync_failure_and_sparse_history() {
    let mut state = UiState::new(AppState::demo_fixture(ThemePreference::Dark, false), None);
    let (_, load) = crate::SCENES
        .iter()
        .find(|(name, _)| *name == "stats-usage-degraded")
        .unwrap();
    load(&mut state);
    let mut rt = Runtime::new(state, shell::view, (960.0, 640.0), Env::new(true, 2.0));
    rt.frame(0.0);
    let note = texts_under_key(&rt, "stats-usage-budget-note").join("");
    assert!(
        note.contains("同步失败") && note.contains("上次同步 昨天") && note.contains("本机估算"),
        "{note}"
    );
    rt.update(|s, _| {
        s.app
            .traffic_accounting
            .subscription_daily_history
            .get_mut("nebula")
            .unwrap()
            .clear();
        s.app
            .traffic_accounting
            .subscription_usages
            .get_mut("nebula")
            .unwrap()
            .cycle_daily_weighted_bytes
            .clear();
    });
    rt.frame(0.1);
    let advice = texts_under_key(&rt, "stats-usage-budget").join("");
    assert!(
        advice.contains("样本不足") && advice.contains("每天可用") && !advice.contains("够用"),
        "{advice}"
    );
    assert_eq!(
        texts_under_key(&rt, "stats-usage-projection-badge"),
        ["样本不足"]
    );
}

#[test]
fn stats_usage_calibrated_scene_clarity_collapsible_details_active_conn_scope_and_four_surfaces() {
    let mut state = UiState::new(AppState::demo_fixture(ThemePreference::Dark, false), None);
    let scene_fn = crate::SCENES
        .iter()
        .find(|(name, _)| *name == "stats-usage-calibrated")
        .map(|(_, f)| *f)
        .expect("stats-usage-calibrated scene registered");
    scene_fn(&mut state);

    let app_calibrated = state.app.clone();
    let mut rt = Runtime::new(state, shell::view, (1280.0, 820.0), Env::new(true, 2.0));
    rt.frame(0.0);

    assert_eq!(texts_under_key(&rt, "stats-source-badge"), vec!["手动校准"]);
    let note = texts_under_key(&rt, "stats-usage-budget-note").join("");
    assert!(
        note.contains("同步失败") && note.contains("手动校准值") && note.contains("本机新增"),
        "{note}"
    );
    let cal_status = texts_under_key(&rt, "stats-calibrate-status").join(" ");
    assert!(
        cal_status.contains("手动校准已生效")
            && cal_status.contains("78.80 GB")
            && cal_status.contains("本地估算")
            && cal_status.contains("988 KB"),
        "expected manual calibration active status, got: {cal_status}"
    );
    assert_eq!(texts_under_key(&rt, "stats-usage-used-val"), vec!["78.80"]);
    assert_eq!(
        texts_under_key(&rt, "stats-usage-quota-val"),
        vec!["/ 150.00 GB"]
    );
    assert_eq!(
        texts_under_key(&rt, "stats-usage-remaining"),
        vec!["剩余 71.20 GB"]
    );
    assert_eq!(texts_under_key(&rt, "stats-usage-pct"), vec!["52.5%"]);
    let sync_err_text = texts_under_key(&rt, "stats-sync-err").join(" ");
    assert!(
        sync_err_text.contains("HTTP 403") && sync_err_text.contains("不影响当前手动校准"),
        "expected independent sync-failure notice, got: {sync_err_text}"
    );
    assert!(rt.find("stats-resync-btn").is_some());

    let proj_badge = texts_under_key(&rt, "stats-usage-projection-badge").join(" ");
    assert!(
        proj_badge.contains("143.70 GB"),
        "expected ~143.70 GB end projection, got: {proj_badge}"
    );
    let proj_basis = texts_under_key(&rt, "stats-usage-projection-basis").join(" ");
    assert!(
        proj_basis.contains("按本周期日均用量预测") && proj_basis.contains("校准起点"),
        "expected clear projection basis & pre-anchor note, got: {proj_basis}"
    );

    let all_usage_texts = texts_under_key(&rt, "stats-usage-view").join(" ");
    assert!(
        !all_usage_texts.contains("校准偏移量") && !all_usage_texts.contains("+71.82"),
        "internal calibration offset must never appear in user-facing UI: {all_usage_texts}"
    );
    assert!(
        texts_under_key(&rt, "stats-metric-baseline")
            .join(" ")
            .contains("78.80 GB")
    );
    assert!(
        texts_under_key(&rt, "stats-metric-post-delta")
            .join(" ")
            .contains("988 KB")
    );
    assert!(
        texts_under_key(&rt, "stats-metric-current-used")
            .join(" ")
            .contains("78.80 GB")
    );

    assert!(rt.find("stats-usage-details-panel").is_none());
    let ([_, y, _, h], _) = rt
        .presented("stats-usage-details-toggle")
        .expect("details toggle");
    assert!(y + h <= 820.0, "details toggle below viewport: {y} + {h}");
    click_key(&mut rt, "stats-usage-details-toggle", 0.10);
    assert!(rt.find("stats-usage-details-panel").is_some());
    assert!(
        texts_under_key(&rt, "stats-ref-cycle-raw")
            .join(" ")
            .contains("6.98 GB")
    );
    assert!(
        texts_under_key(&rt, "stats-ref-cycle-weighted")
            .join(" ")
            .contains("6.98 GB")
    );
    assert_eq!(
        texts_under_key(&rt, "stats-node-scope-title"),
        vec!["当前活跃连接节点流量"]
    );
    assert!(
        texts_under_key(&rt, "stats-node-scope-note")
            .join(" ")
            .contains("仅统计当前活跃连接")
    );
    assert!(
        texts_under_key(&rt, "stats-node-mult-row-0")
            .join(" ")
            .contains("东京 03 · 1.5x")
    );
    assert!(
        texts_under_key(&rt, "stats-node-mult-row-1")
            .join(" ")
            .contains("洛杉矶 01")
    );

    let mut est_state = UiState::new(AppState::demo_fixture(ThemePreference::Dark, false), None);
    let est_scene = crate::SCENES
        .iter()
        .find(|(name, _)| *name == "stats-usage-estimate")
        .map(|(_, f)| *f)
        .expect("stats-usage-estimate scene");
    est_scene(&mut est_state);
    let mut est_rt = Runtime::new(est_state, shell::view, (1280.0, 820.0), Env::new(true, 2.0));
    est_rt.frame(0.0);
    assert!(est_rt.find("stats-metric-baseline").is_none());
    assert!(est_rt.find("stats-metric-post-delta").is_none());
    assert!(est_rt.find("stats-metric-cycle-raw").is_some());
    assert!(est_rt.find("stats-metric-cycle-weighted").is_some());
    assert!(
        !texts_under_key(&est_rt, "stats-usage-view")
            .join(" ")
            .contains("校准偏移量")
    );

    let expected_pair = "78.80 GB / 150.00 GB";
    let mut ov_app = app_calibrated.clone();
    ov_app.page = Page::Overview;
    let mut ov_rt = Runtime::new(
        UiState::new(ov_app, None),
        shell::view,
        (960.0, 640.0),
        Env::new(true, 2.0),
    );
    ov_rt.frame(0.0);
    assert_eq!(
        texts_under_key(&ov_rt, "ov-usage-source-badge"),
        vec!["手动校准"]
    );
    assert_eq!(
        texts_under_key(&ov_rt, "ov-usage-amount"),
        vec![expected_pair]
    );

    let mut set_app = app_calibrated.clone();
    set_app.page = Page::Settings;
    let mut set_rt = Runtime::new(
        UiState::new(set_app, None),
        shell::view,
        (960.0, 640.0),
        Env::new(true, 2.0),
    );
    set_rt.frame(0.0);
    assert_eq!(texts_under_key(&set_rt, "sub-est-nebula"), vec!["手动校准"]);
    assert_eq!(
        texts_under_key(&set_rt, "sub-usage-nebula"),
        vec![expected_pair]
    );

    let mut mb_state = UiState::new(app_calibrated.popover_snapshot(), None);
    mb_state.menubar_only = true;
    let mut mb_rt = Runtime::new(mb_state, shell::view, (380.0, 620.0), Env::new(true, 2.0));
    mb_rt.frame(0.0);
    assert_eq!(texts_under_key(&mb_rt, "mb-sub-est-badge"), vec!["校准"]);
    assert_eq!(
        texts_under_key(&mb_rt, "mb-sub-quota"),
        vec!["78.8 / 150 GB"]
    );

    for is_dark in [true, false] {
        let theme = if is_dark {
            ThemePreference::Dark
        } else {
            ThemePreference::Light
        };
        let mut check_app = app_calibrated.clone();
        check_app.settings.theme = theme;
        let mut check_rt = Runtime::new(
            UiState::new(check_app, None),
            shell::view,
            (960.0, 640.0),
            Env::new(is_dark, 2.0),
        );
        check_rt.frame(0.0);
        for key in [
            "stats-usage-hero-card",
            "stats-usage-curve-card",
            "stats-usage-breakdown-card",
        ] {
            let _ = assert_card_bounds_invariant(
                &check_rt,
                key,
                &format!("calibrated-collapsed-{theme:?}-960x640-{key}"),
            );
        }
        check_rt.update(|s, _| {
            s.stats_usage_details_expanded = true;
        });
        let mut settled = false;
        for _ in 0..90 {
            if !check_rt.frame(1.0 / 60.0) {
                settled = true;
                break;
            }
        }
        assert!(
            settled,
            "calibrated-expanded-{theme:?}-960x640 must settle to idle zero-redraw"
        );
        let _ = assert_card_bounds_invariant(
            &check_rt,
            "stats-usage-breakdown-card",
            &format!("calibrated-expanded-{theme:?}-960x640"),
        );
    }
}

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
        s.app.conn_search = "target4".into();
        s.conn_search_edit.replace_text("target4");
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
        rt.update(|s, _| s.app.conn_search = "prev".into());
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
            "drawer-add-rule" => assert!(rt.state.add_rule_edit.text.contains(host)),
            "drawer-locate-rule" => assert!(!rt.state.app.rule_search.is_empty()),
            "drawer-dns" => assert_eq!(rx.try_recv().unwrap(), UiCommand::QueryDns(host.into())),
            _ => assert_eq!(rt.state.app.log_search, host),
        }
        rt.update(|s, _| s.go(Page::Connections));
        assert_eq!(rt.state.app.conn_search, "prev");
    }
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
    rt.update(|s, _| s.add_rule_edit.replace_text(raw));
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
    assert!(rt.state.app.add_rule_open);
    assert_eq!(rt.state.add_rule_edit.text, raw);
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
        assert!(!s.app.add_rule_open);
        assert_eq!(s.pending_rule.as_ref().unwrap().request_id, retry);
    });
    tx.send(BackendEvent::RuleSaved {
        request_id: retry,
        index: Some(1),
    })
    .unwrap();
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    assert_eq!(rt.state.app.rule_search, "#2");
}

#[test]
fn pause_keeps_new_logs_and_redacted_preview_hides_sensitive_suffix() {
    let (mut rt, _rx) = make_runtime(Page::Logs);
    rt.update(|s,_| {
        s.app.logs.clear();
        s.app.apply_event(BackendEvent::LogsBatch((1..=155).map(|id| meowoo_model::LogEntry{
            id,level:LogLevel::Info,message:"connect https://user:pass@example.test/key?token=secret path /private/name/file".into(),..Default::default()
        }).collect()));
    });
    rt.frame(0.1);
    assert!(rt.find("log-load-more").is_some());
    assert!(
        texts_under_key(&rt, "log-count-summary")
            .join("")
            .contains("150 / 155")
    );
    click_key(&mut rt, "log-155", 0.2);
    let preview = texts_under_key(&rt, "log-preview").join("");
    assert!(preview.contains("connect"));
    assert!(!preview.contains("pass") && !preview.contains("secret") && !preview.contains("name"));
    click_key(&mut rt, "log-pause", 0.3);
    rt.update(|s, _| {
        s.app
            .apply_event(BackendEvent::LogsBatch(vec![meowoo_model::LogEntry {
                id: 156,
                level: LogLevel::Info,
                message: "arrived".into(),
                ..Default::default()
            }]))
    });
    rt.frame(0.4);
    assert!(rt.find("log-156").is_none());
    click_key(&mut rt, "log-pause", 0.5);
    assert!(rt.find("log-156").is_some());
}

#[test]
fn privacy_view_never_mounts_underlying_page_drawer_or_notice() {
    for page in Page::ALL {
        let (mut rt, rx) = make_runtime(page);
        rt.update(|s, _| {
            s.app.settings.privacy_mode = true;
            s.app.selected_conn_id = Some("c2".into());
            s.app.exit_ip = Some("192.0.2.80".into());
            s.show_toast(
                ToastLevel::Info,
                "private.example",
                Some("my-private-node".into()),
            );
        });
        rt.frame(0.1);
        rt.frame(1.0);
        let texts = rt
            .elements()
            .into_iter()
            .filter(|el| !el.exiting)
            .filter_map(|el| el.text)
            .collect::<Vec<_>>()
            .join("");
        assert!(texts.contains("退出隐私模式"));
        assert!(!texts.contains("private") && !texts.contains("192.0.2.80"));
        assert!(rt.find("conn-drawer").is_none() && rt.find("window-stage").is_none());
        click_key(&mut rt, "privacy-end", 1.1);
        assert!(matches!(
            rx.try_recv(),
            Ok(UiCommand::SetPrivacyMode(false))
        ));
    }
}

#[test]
fn site_diagnosis_uses_bare_hostname_and_discards_late_results() {
    use meowoo_model::diagnosis::{SiteDiagnosis, SiteResult};
    let (mut rt, rx) = make_runtime(Page::Dns);
    let (tx, events) = mpsc::sync_channel(4);
    rt.update(|s, _| {
        s.bridge.as_mut().unwrap().event_rx = events;
        s.dns_query_edit
            .replace_text("https://example.test/private");
    });
    rt.frame(0.1);
    click_key(&mut rt, "dns-diagnose", 0.2);
    assert!(rx.try_recv().is_err());
    rt.update(|s, _| {
        s.app.toast = None;
        s.dns_query_edit.replace_text("example.test");
    });
    rt.frame(0.3);
    click_key(&mut rt, "dns-diagnose", 0.4);
    let UiCommand::DiagnoseSite { request, domain } = rx.try_recv().unwrap() else {
        panic!("missing site check")
    };
    assert_eq!(domain, "example.test");
    for id in [request, request + 1] {
        tx.send(BackendEvent::SiteDiagnosis(SiteDiagnosis {
            request: id,
            domain: domain.clone(),
            result: SiteResult::Http(if id == request { 405 } else { 502 }),
            ..Default::default()
        }))
        .unwrap();
    }
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    rt.frame(0.5);
    let shown = texts_under_key(&rt, "dns-site-card").join("");
    assert!(shown.contains("HTTP 405") && shown.contains("已收到网站响应"));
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
    let (ids, hidden) = rt.state.confirm_connections.as_ref().unwrap();
    assert_eq!((ids.len(), *hidden), (123, 3));
    rt.update(|_, tx| tx.scroll_center_in_instant("conn-list-scroll", "cx-load-more"));
    rt.frame(0.4);
    click_key(&mut rt, "cx-load-more", 0.5);
    assert!(rt.state.confirm_connections.is_none());
    assert!(rt.find("cx-load-more").is_none());
    click_key(&mut rt, "cx-close-all", 0.6);
    assert_eq!(rt.state.confirm_connections.as_ref().unwrap().1, 0);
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
            s.app.selected_conn_id = Some(conn.id.clone());
        });
        rt.frame(0.1);
        rt.frame(0.7);
        click_key(&mut rt, "drawer-add-rule", 0.8);
        if expected.is_empty() {
            assert_eq!(rt.state.app.page, Page::Connections);
            assert!(rt.state.add_rule_edit.text.is_empty());
        } else {
            assert!(rt.state.add_rule_edit.text.starts_with(expected));
        }
    }
}

#[test]
fn overview_waits_for_confirmed_port_and_proxy_poll_does_not_clear_import_error() {
    let (mut rt, _rx, tx) = make_event_runtime(Page::Overview);
    rt.update(|s, _| {
        s.app.active_port = None;
        s.app.empty_sub_error = Some("请修正订阅地址".into());
    });
    rt.frame(0.1);
    assert!(rt.find("ov-copy-proxy").is_none());
    tx.send(BackendEvent::Proxies(rt.state.app.proxies.clone()))
        .unwrap();
    tx.send(BackendEvent::ActivePort(Port::try_new(15432).unwrap()))
        .unwrap();
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    rt.frame(0.3);
    assert!(
        texts_under_key(&rt, "ov-copy-proxy")
            .join("")
            .contains("15432")
    );
    assert!(rt.state.app.empty_sub_error.is_some());
}

#[test]
fn privacy_stays_masked_across_old_settings_and_failed_save_until_explicit_exit() {
    let (mut rt, rx, tx) = make_event_runtime(Page::Overview);
    let old = rt.state.app.settings.clone();
    rt.frame(0.1);
    click_key(&mut rt, "ov-privacy", 0.2);
    assert_eq!(rx.try_recv().unwrap(), UiCommand::SetPrivacyMode(true));
    tx.send(BackendEvent::Settings(Box::new(old))).unwrap();
    tx.send(BackendEvent::PrivacyMode {
        enabled: true,
        persisted: false,
    })
    .unwrap();
    rt.update(|s, _| {
        assert!(s.drain_backend_events());
    });
    rt.frame(0.5);
    assert!(rt.find("window-stage").is_none());
    assert!(
        texts_under_key(&rt, "privacy-summary")
            .join("")
            .contains("截图前请检查菜单栏")
    );
    click_key(&mut rt, "privacy-end", 0.7);
    assert_eq!(rx.try_recv().unwrap(), UiCommand::SetPrivacyMode(false));
    rt.frame(1.1);
    assert!(rt.find("window-stage").is_some());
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
