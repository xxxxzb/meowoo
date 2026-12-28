use super::*;

#[test]
fn dns_page_queries_and_flushes_caches() {
    let (mut rt, cmd_rx) = make_runtime(Page::Dns);

    assert!(rt.find("page-Dns").is_some());
    rt.update(|s, _| {
        s.dns.query.replace_text("example.com");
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
    assert!(rt.state.dns.search.text.is_empty());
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
    let warning =
        |title: &'static str| Some(ToastNotice::new(ToastLevel::Warning, title, None, None));
    assert_eq!(rt.state.app.toast, warning("请输入要解析的域名"));
    rt.update(|s, _| {
        s.app.core_status = CoreStatus::Stopped;
        s.dns.query.replace_text("localhost");
    });
    rt.frame(0.2);
    click_key(&mut rt, "dns-query-btn", 0.25);
    assert_eq!(rt.state.app.toast, warning("请先启动内核"));
    assert!(rx.try_recv().is_err());

    let (mut rt, rx) = make_runtime(Page::Dns);
    drop(rx);
    rt.update(|s, _| s.dns.query.replace_text("localhost"));
    rt.frame(0.3);
    click_key(&mut rt, "dns-query-btn", 0.4);
    assert_eq!(rt.state.app.toast, warning("未能提交 DNS 查询，请重试"));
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
    assert_ne!(rt.state.dns.query.text, previous.name);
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
fn site_diagnosis_uses_bare_hostname_and_discards_late_results() {
    use meowoo_model::diagnosis::{SiteDiagnosis, SiteResult};
    let (mut rt, rx) = make_runtime(Page::Dns);
    let (tx, events) = mpsc::sync_channel(4);
    rt.update(|s, _| {
        s.bridge.as_mut().unwrap().event_rx = events;
        s.dns.query.replace_text("https://example.test/private");
    });
    rt.frame(0.1);
    click_key(&mut rt, "dns-diagnose", 0.2);
    assert!(rx.try_recv().is_err());
    rt.update(|s, _| {
        s.app.toast = None;
        s.dns.query.replace_text("example.test");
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
fn diagnosis_switch_prefers_last_selectable_hop_then_certain_rule_only() {
    use meowoo_model::{RuleEntry, diagnosis::SiteDiagnosis};
    for (dynamic, actual, hops, expected) in [
        (false, false, vec![], "OpenAI"),
        (true, false, vec![], "节点选择"),
        (false, true, vec![], "节点选择"),
        (
            false,
            false,
            vec!["OpenAI", "节点选择", "DIRECT"],
            "节点选择",
        ),
        (true, true, vec!["节点选择", "OpenAI", "DIRECT"], "OpenAI"),
    ] {
        let (mut rt, _) = make_runtime(Page::Dns);
        rt.update(|s, _| {
            s.app.mode = OutboundMode::Rule;
            let rule = |index, kind: &str, payload: &str, proxy: &str| RuleEntry {
                index,
                rule_type: kind.into(),
                payload: payload.into(),
                proxy: proxy.into(),
                ..Default::default()
            };
            s.app.rules.rules = vec![
                rule(
                    0,
                    if dynamic { "RuleSet" } else { "Domain" },
                    "other.test",
                    "DIRECT",
                ),
                rule(1, "Domain", "example.test", "OpenAI"),
                rule(2, "Match", "", "节点选择"),
            ];
            s.site_report = Some(SiteDiagnosis {
                domain: "example.test".into(),
                rule: actual.then(|| "Domain,example.test".into()),
                chains: hops.into_iter().map(str::to_owned).collect(),
                ..Default::default()
            });
        });
        rt.frame(0.3);
        let text = texts_under_key(&rt, "dns-site-card").join(" ");
        let message = match (actual, dynamic) {
            (true, _) => "同期新连接",
            (_, true) => "前面有动态条件，仅供参考",
            _ => "未捕获实际连接",
        };
        assert!(text.contains(message), "{text}");
        click_key(&mut rt, "dns-switch", 0.6);
        assert_eq!(rt.state.app.page, Page::Proxies);
        assert_eq!(
            rt.state.proxy.selected_group.as_deref(),
            Some(expected),
            "{text}"
        );
    }
}

#[test]
fn cache_card_requires_capability_and_handles_an_empty_fake_ip_pool() {
    let (mut rt, _) = make_runtime(Page::Dns);
    rt.update(|s, _| {
        s.app.capabilities.dns_cache_stats = false;
        s.app.dns_stats = Some(meowoo_model::DnsCacheStats {
            entries: 12_345,
            hit_rate_pct: 92.36,
            fakeip_used: 512,
            fakeip_capacity: 1024,
            fakeip_cidr: "198.19.0.0/22".into(),
        });
    });
    rt.frame(0.1);
    let hidden = texts_under_key(&rt, "dns-cache-card").join(" ");
    assert!(hidden.contains("暂未提供") && !hidden.contains("12,345"));
    rt.update(|s, _| s.app.capabilities.dns_cache_stats = true);
    rt.frame(0.2);
    let shown = texts_under_key(&rt, "dns-cache-card");
    for value in [
        "12,345",
        "92.4%",
        "512 / 1,024",
        "Fake-IP 地址池 198.19.0.0/22",
    ] {
        assert!(shown.iter().any(|text| text == value), "{shown:?}");
    }
    rt.update(|s, _| {
        let stats = s.app.dns_stats.as_mut().unwrap();
        stats.fakeip_used = 0;
        stats.fakeip_capacity = 0;
    });
    rt.frame(0.3);
    let empty = texts_under_key(&rt, "dns-cache-card").join(" ");
    assert!(empty.contains("0 / 0") && empty.contains("92.4%"));
    assert!(!empty.contains("暂未提供"));
}

#[test]
fn offline_diagnosis_does_not_replace_the_last_report_or_queue_a_request() {
    let (mut rt, rx) = make_runtime(Page::Dns);
    rt.update(|s, _| {
        s.site_report = Some(meowoo_model::diagnosis::SiteDiagnosis {
            domain: "previous.test".into(),
            ..Default::default()
        });
        s.app.core_status = CoreStatus::Stopped;
        s.dns.query.replace_text("new.test");
    });
    rt.frame(0.1);
    click_key(&mut rt, "dns-diagnose", 0.2);
    assert!(rx.try_recv().is_err() && rt.state.site_request.is_none());
    assert_eq!(
        rt.state.app.toast,
        Some(ToastNotice::new(
            ToastLevel::Warning,
            "请先启动内核",
            None,
            None
        ))
    );
    let report = texts_under_key(&rt, "dns-site-card").join(" ");
    assert!(report.contains("previous.test") && !report.contains("new.test"));
}

#[test]
fn diagnosis_distinguishes_dns_success_from_site_reachability_and_route_evidence() {
    use meowoo_model::diagnosis::{SiteDiagnosis, SiteResult};
    let (mut rt, _) = make_runtime(Page::Dns);
    rt.update(|s, _| {
        s.app.mode = OutboundMode::Rule;
        s.app.rules.rules.clear();
        s.site_report = Some(SiteDiagnosis {
            domain: "example.test".into(),
            result: SiteResult::Unreachable,
            dns: Some(meowoo_model::DnsQueryAnswer {
                name: "example.test".into(),
                answer: Some("198.18.0.7".into()),
                is_fake_ip: true,
                elapsed_ms: 3.8,
                ..Default::default()
            }),
            ..Default::default()
        });
    });
    rt.frame(0.1);
    let failed = texts_under_key(&rt, "dns-site-card").join(" ");
    assert!(failed.contains("DNS · 198.18.0.7 (Fake-IP) · 4 ms"));
    assert!(failed.contains("未连通") && failed.contains("检查规则是否拦截"));
    assert!(failed.contains("未捕获实际连接，无法确定策略"));
    rt.update(|s, _| {
        s.app.mode = OutboundMode::Direct;
        let report = s.site_report.as_mut().unwrap();
        report.result = SiteResult::Http(204);
        let dns = report.dns.as_mut().unwrap();
        dns.answer = Some("192.0.2.7".into());
        dns.is_fake_ip = false;
    });
    rt.frame(0.2);
    let success = texts_under_key(&rt, "dns-site-card").join(" ");
    assert!(success.contains("HTTP 204") && success.contains("网站可达"));
    assert!(success.contains("DNS · 192.0.2.7 · 4 ms") && !success.contains("Fake-IP"));
    assert!(success.contains("当前直连模式 · 所选出口 DIRECT"));
    rt.update(|s, _| s.site_report.as_mut().unwrap().result = SiteResult::Timeout);
    rt.frame(0.3);
    let timeout = texts_under_key(&rt, "dns-site-card").join(" ");
    assert!(timeout.contains("请求超时") && timeout.contains("检查当前节点延迟"));
    assert!(!timeout.contains("网站可达"));
}
