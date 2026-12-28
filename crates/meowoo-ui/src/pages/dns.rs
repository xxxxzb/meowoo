//! DNS page: domain query card + capability-aware cache/Fake-IP card + live DNS results table.

use crate::layout::{
    ElementExt, card_row, flex_col, full_row, inline_row, row_strip, split_row, stack, styled_text,
};
use meowoo_model::UiCommand;
use meowoo_model::format::{format_count, is_fake_ip};
use rune::{El, col, el, icon, row};

use super::table;
use crate::icons;
use crate::state::{UiState, next_request_id};
use crate::theme::{Palette, mono, sans};
use crate::widgets::{SearchField, pill, progress_bar, progress_bar_fluid, themed_text_input};

pub(crate) const RECORD_PAGE_SIZE: usize = 120;

pub fn view(s: &UiState, p: &Palette) -> El {
    let top = card_row(16.0).children([build_query_card(s, p), build_cache_card(s, p)]);
    let q = s.dns.search.text.trim();
    let hit = crate::search_for(q);
    let rows = table::Table::Dns.page(s.app.dns_results.iter(), s.dns.limit, q, None, |e| {
        hit(&e.name) || e.ips.iter().any(|ip| hit(ip))
    });
    let total = rows.total;
    let count = if !rows.active || total == 0 {
        format!("· 最近 {total} 条")
    } else {
        format!("· 匹配 {} / {total} 条", rows.count)
    };

    let records_bar = split_row(0.0).children([
        inline_row(8.0)
            .child(p.label("解析记录"))
            .child(p.note(count)),
        SearchField::DNS.render(&s.dns.search, "筛选域名或 IP", 220.0, p),
    ]);

    let header = table::header("dns-table-header", 12.0, p).children([
        p.caption("域名").weighted(1.5),
        p.caption("地址").weighted(1.6),
        p.caption("来源").weighted(1.3),
        p.caption("剩余 TTL").w(140.0),
    ]);
    let records = rows.list(p, Some(header), |entry, last| {
        let mut ip_line = entry.ips.join(" ");
        if entry.ips.first().is_some_and(|ip| is_fake_ip(ip)) {
            ip_line.push_str("  fake-ip");
        }
        let src = entry.from_server.as_deref().unwrap_or("系统缓存");
        let ttl_ratio = (entry.ttl as f32 / 1800.0).clamp(0.05, 1.0);
        table::line(46.0, 12.0, last, p)
            .hover(p.row_hover)
            .children([
                p.title(&entry.name).truncate().weighted(1.5),
                p.data_text(ip_line).truncate().weighted(1.6),
                p.mono_caption(src).truncate().weighted(1.3),
                inline_row(10.0)
                    .w(140.0)
                    .child(progress_bar(ttl_ratio, 86.0, true, p))
                    .child(table::right(42.0, p.mono_detail(format!("{}s", entry.ttl)))),
            ])
    });

    stack(18.0).children([
        top,
        site_card(s, p),
        stack(12.0).child(records_bar).child(records),
    ])
}

fn build_query_card(s: &UiState, p: &Palette) -> El {
    let input_row = full_row(10.0).children([
        p.query_field(row(), 40.0, 14.0, 10.0).gap(10.0).children([
            icon(&icons::SEARCH, 15.0).color(p.ink3),
            themed_text_input(&s.dns.query, mono(15.0, 400.0), p)
                .key("dns-query-input")
                .single_line()
                .grow(1.0)
                .shrink()
                .placeholder("输入域名，例如 chatgpt.com", p.ink3)
                .on_edit(|st: &mut UiState| &mut st.dns.query)
                .on_submit(|st: &mut UiState, _| submit_dns_query(st)),
        ]),
        el().key("dns-query-btn")
            .h(40.0)
            .px(18.0)
            .rounded(10.0)
            .fill(p.accent_fill)
            .hover(p.accent_2)
            .pressable(0.97)
            .center()
            .on_press(submit_dns_query)
            .child(styled_text("解析", sans(13.0, 500.0), p.accent_ink)),
    ]);

    let metric = |name: &str, value: El| {
        col()
            .items_end()
            .gap(4.0)
            .child(p.caption(name))
            .child(value)
    };
    let answer_block = if let Some(ans) = &s.app.dns_answer {
        let mut ip_row = inline_row(12.0).child(styled_text(
            ans.answer.as_deref().unwrap_or("无解析结果"),
            mono(28.0, 500.0),
            p.ink,
        ));
        if ans.is_fake_ip {
            ip_row.push_child(pill("Fake-IP", p.accent_text, p.accent_soft, false));
        }

        let ttl_str = ans.ttl.map_or_else(|| "—".into(), |t| format!("{t}s"));

        row_strip(16.0)
            .key(format!("dns-answer-{}", ans.name))
            .flex_wrap()
            .section_break(18.0, p)
            .items_end()
            .justify_between()
            .transition(crate::layout::slide_in(6.0))
            .children([
                col()
                    .min_w(0.0)
                    .gap(6.0)
                    .child(p.caption(format!("{} 解析为", ans.name)).truncate_to_fit())
                    .child(ip_row),
                row().gap(20.0).children([
                    metric("来源", styled_text(&ans.source, sans(13.0, 400.0), p.ink)),
                    metric("耗时", p.mono_body(format!("{:.1} ms", ans.elapsed_ms))),
                    metric("TTL", p.mono_body(ttl_str)),
                ]),
            ])
    } else {
        el().w_full()
            .section_break(18.0, p)
            .child(p.note(if s.dns.submitted.is_empty() {
                "输入域名后按回车或点击「解析」查看内核解析结果。"
            } else {
                "内核返回的解析结果将显示在这里。"
            }))
    };

    col()
        .padding(20.0)
        .gap(16.0)
        .children([
            split_row(0.0)
                .child(p.label("解析一个域名"))
                .child(p.caption("经 meow 内核的 DNS，与应用看到的一致")),
            input_row,
            answer_block,
        ])
        .in_card(p)
        .key("dns-query-card")
        .weighted(1.5)
}

fn build_cache_card(s: &UiState, p: &Palette) -> El {
    let app = &s.app;
    let stats = app
        .dns_stats
        .as_ref()
        .filter(|_| app.capabilities.dns_cache_stats);

    let (entries_str, hit_str, pool_str, pool_ratio, cidr) = if let Some(st) = stats {
        let ratio = if st.fakeip_capacity > 0 {
            st.fakeip_used as f32 / st.fakeip_capacity as f32
        } else {
            0.0
        };
        (
            format_count(st.entries),
            format!("{:.1}%", st.hit_rate_pct),
            format!(
                "{} / {}",
                format_count(st.fakeip_used),
                format_count(st.fakeip_capacity)
            ),
            ratio,
            st.fakeip_cidr.as_str(),
        )
    } else {
        ("—".into(), "—".into(), "—".into(), 0.0, "198.18.0.0/16")
    };

    let val_color = if stats.is_some() { p.ink } else { p.ink3 };

    let metric = |name: &str, value: String| {
        col()
            .grow(1.0)
            .gap(4.0)
            .child(p.caption(name))
            .child(styled_text(value, mono(20.0, 500.0), val_color))
    };
    let mut content = col().padding(20.0).gap(14.0).children([
        split_row(0.0).children([
            p.label("缓存"),
            p.success_badge(match s.app.settings.dns_strategy {
                meowoo_model::DnsConfigStrategy::Subscription => "跟随订阅 DNS",
                meowoo_model::DnsConfigStrategy::Override => s.app.settings.dns_mode.label(),
            }),
        ]),
        row_strip(16.0)
            .child(metric("缓存记录", entries_str))
            .child(metric("命中率", hit_str)),
        stack(6.0).children([
            row()
                .w_full()
                .justify_between()
                .child(p.caption(format!("Fake-IP 地址池 {cidr}")))
                .child(p.mono_caption(pool_str)),
            progress_bar_fluid(pool_ratio, stats.is_none(), p),
        ]),
    ]);

    if stats.is_none() {
        let notice_msg = if s.app.core_status.running_version().is_some() {
            let ver = s.app.core_version_display();
            format!(
                "当前内核 (meow-rs {ver}) 暂未提供这几项数据的接口。升级到提供该接口的内核后，这里会自动显示。"
            )
        } else {
            "当前内核暂未提供这几项数据的接口。启动或升级到提供该接口的内核后，这里会自动显示。"
                .into()
        };
        content.push_child(
            row_strip(8.0)
                .insets(12.0, 10.0)
                .framed(8.0, p.nav_hover, p.line)
                .items_start()
                .child(icon(&icons::INFO, 14.0).color(p.ink3).pt(1.0))
                .child(p.small(notice_msg).wrap().flexible()),
        );
    }

    content
        .children([
            el().grow(1.0),
            row_strip(8.0).children([
                p.tonal("dns-flush-cache", "清空 DNS 缓存", |st| {
                    st.send_action(UiCommand::FlushDnsCache)
                })
                .grow(1.0),
                p.tonal("dns-flush-fakeip", "清空 Fake-IP", |st| {
                    st.send_action(UiCommand::FlushFakeIp)
                })
                .grow(1.0),
            ]),
        ])
        .in_flex_card("dns-cache-card", p)
}

fn start_site_check(st: &mut UiState) {
    let Some(domain) = meowoo_model::diagnosis::hostname(&st.dns.query.text) else {
        st.show_toast(
            meowoo_model::ToastLevel::Warning,
            "请输入域名，例如 example.com",
            Some("请移除协议、路径、端口与查询参数".into()),
        );
        return;
    };
    if !st.app.core_is_serving() {
        st.warn("请先启动内核");
        return;
    }
    let request = next_request_id();
    if st.dispatch(UiCommand::DiagnoseSite {
        request,
        domain: domain.clone(),
    }) {
        st.site_request = Some((request, domain));
        st.site_report = None;
    } else {
        st.warn("未能提交网站诊断，请重试");
    }
}

fn site_card(s: &UiState, p: &Palette) -> El {
    use meowoo_model::{
        OutboundMode,
        diagnosis::{SiteResult, preview_rule},
    };
    let app = &s.app;
    let action = match (&s.site_request, &s.site_report) {
        (Some(_), _) => "重新检测",
        (_, Some(_)) => "重测",
        _ => "开始诊断",
    };
    let mut panel = col().padding(18.0).gap(10.0).child(
        full_row(12.0).children([
            flex_col(4.0).children([
                p.subheading("网站诊断"),
                p.hint("使用上方域名，经本机代理查询 DNS 并发送 HTTPS HEAD 请求，不跟随跳转。")
                    .wrap(),
            ]),
            p.tonal("dns-diagnose", action, start_site_check),
        ]),
    );
    if let Some((_, domain)) = &s.site_request {
        panel.push_child(p.label(format!("正在检测 {domain} …")).wrap());
    } else if let Some(report) = &s.site_report {
        let answer = report
            .dns
            .as_ref()
            .and_then(|a| Some((a.answer.as_ref()?, a)));
        let dns = match answer {
            Some((ip, a)) => {
                let suffix = if a.is_fake_ip { " (Fake-IP)" } else { "" };
                format!("{ip}{suffix} · {:.0} ms", a.elapsed_ms)
            }
            None => "无解析结果".into(),
        };
        let (result, suggestion) = match report.result {
            SiteResult::Http(status) if status >= 400 => (
                format!("HTTP {status}"),
                "已收到网站响应。检查访问权限、网站状态或是否支持 HEAD。",
            ),
            SiteResult::Http(status) => (
                format!("HTTP {status}"),
                "网站可达。若应用仍打不开，请检查应用是否使用了相同的代理。",
            ),
            SiteResult::Timeout => ("请求超时".into(), "检查当前节点延迟，或切换节点后重测。"),
            SiteResult::Unreachable if answer.is_none() => {
                ("未连通".into(), "请先检查 DNS 上游和域名拼写。")
            }
            SiteResult::Unreachable => (
                "未连通".into(),
                "检查规则是否拦截该网站、证书是否有效，或更换节点后重测。",
            ),
        };
        let mut inferred = None;
        let route = if let Some(rule) = &report.rule {
            format!("同期新连接 · {rule} · {}", report.chains.join(" → "))
        } else if app.mode != OutboundMode::Rule {
            format!(
                "当前{}模式 · 所选出口 {}",
                app.mode.label(),
                app.resolved_exit().name
            )
        } else if let Some((rule, uncertain)) = preview_rule(&report.domain, &app.rules.rules) {
            let qualifier = if uncertain {
                "前面有动态条件，仅供参考"
            } else {
                inferred = app.proxy_page_group(&rule.proxy).map(|g| &g.name);
                "未捕获实际连接"
            };
            format!(
                "规则推测 · #{} {} {} → {}（{qualifier}）",
                rule.index + 1,
                rule.rule_type,
                rule.payload,
                rule.proxy
            )
        } else {
            "未捕获实际连接，无法确定策略".into()
        };
        let target = if app.mode == OutboundMode::Rule {
            let actual = report.chains.iter().rev().find(|name| {
                app.proxy_page_group(name)
                    .is_some_and(meowoo_model::ProxyNode::is_selectable)
            });
            actual.or(inferred).cloned()
        } else {
            None
        };
        panel.extend_children([
            p.strong(format!(
                "{} · {result} · {} ms",
                report.domain, report.elapsed_ms
            ))
            .wrap(),
            p.data_text(format!("DNS · {dns}")).wrap(),
            p.detail(route).wrap(),
            full_row(10.0).children([
                p.detail(suggestion).flexible().wrap(),
                p.tonal("dns-switch", "切换节点", move |st| {
                    st.go_to_proxy_group(target.clone().or_else(|| st.app.primary_group_name()))
                }),
            ]),
        ]);
    }
    panel.in_page_card("dns-site-card", p)
}

pub(super) fn submit_dns_query(st: &mut UiState) {
    let name = st.dns.query.text.trim();
    st.dns.submitted = name.to_owned();
    st.app.dns_answer = None;
    if name.is_empty() {
        st.warn("请输入要解析的域名");
    } else if !st.app.core_is_serving() {
        st.warn("请先启动内核");
    } else if !st.dispatch(UiCommand::QueryDns(name.to_owned())) {
        st.warn("未能提交 DNS 查询，请重试");
    }
}
