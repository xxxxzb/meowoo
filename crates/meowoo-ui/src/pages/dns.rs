//! DNS page: domain query card + capability-aware cache/Fake-IP card + live DNS results table.

use meowoo_model::UiCommand;
use meowoo_model::format::{format_count, is_fake_ip};
use rune::{Cursor, El, Transition, col, el, icon, row, text};

use crate::icons;
use crate::state::{UiState, next_request_id};
use crate::theme::{Palette, mono, motion, sans};
use crate::widgets::{
    TableEmptyReason, button_tonal, card, contains_ascii_case_insensitive, pill, progress_bar,
    progress_bar_fluid, quoted_search_filter, search_box, table_empty_state, themed_text_input,
};

pub(crate) const RECORD_PAGE_SIZE: usize = 120;

pub fn view(s: &UiState, p: &Palette) -> El {
    let query_card = build_query_card(s, p);
    let cache_card = build_cache_card(s, p);

    let top = row()
        .w_full()
        .gap(16.0)
        .items_stretch()
        .child(query_card)
        .child(cache_card);

    let q = s.app.dns_search.trim();
    let total = s.app.dns_results.len();
    let filtered: Vec<_> = s
        .app
        .dns_results
        .iter()
        .filter(|e| {
            contains_ascii_case_insensitive(&e.name, q)
                || e.ips
                    .iter()
                    .any(|ip| contains_ascii_case_insensitive(ip, q))
        })
        .collect();
    let matches = filtered.len();
    let count = if q.is_empty() || total == 0 {
        format!("· 最近 {total} 条")
    } else {
        format!("· 匹配 {matches} / {total} 条")
    };

    let records_bar = row()
        .w_full()
        .items_center()
        .justify_between()
        .child(
            row()
                .items_center()
                .gap(8.0)
                .child(text("解析记录").font(sans(12.0, 500.0)).color(p.ink2))
                .child(text(count).font(sans(12.0, 400.0)).color(p.ink3)),
        )
        .child(search_box(
            "dns-search",
            &s.dns_search_edit,
            "筛选域名或 IP",
            220.0,
            p,
            |st| &mut st.dns_search_edit,
            |st, _| {
                st.app.dns_search.clone_from(&st.dns_search_edit.text);
                st.dns_limit = RECORD_PAGE_SIZE;
            },
        ));

    let header = row()
        .key("dns-table-header")
        .w_full()
        .h(36.0)
        .px(16.0)
        .gap(12.0)
        .items_center()
        .fill(p.card_top)
        .border_sides([0.0, 0.0, 1.0, 0.0], p.line)
        .child(
            text("域名")
                .font(sans(11.0, 400.0))
                .color(p.ink3)
                .grow(1.5)
                .min_w(0.0),
        )
        .child(
            text("地址")
                .font(sans(11.0, 400.0))
                .color(p.ink3)
                .grow(1.6)
                .min_w(0.0),
        )
        .child(
            text("来源")
                .font(sans(11.0, 400.0))
                .color(p.ink3)
                .grow(1.3)
                .min_w(0.0),
        )
        .child(
            text("剩余 TTL")
                .font(sans(11.0, 400.0))
                .color(p.ink3)
                .w(140.0),
        );

    let row_count = matches.min(s.dns_limit);
    let mut rows: Vec<El> = if matches == 0 {
        let reason = if total == 0 {
            TableEmptyReason::NoData("暂无 DNS 解析记录")
        } else {
            TableEmptyReason::NoMatch {
                total,
                item_noun: "解析记录",
                filter_parts: &[quoted_search_filter(q)],
                clear_btn_key: "dns-clear-filter",
            }
        };
        vec![table_empty_state("dns-empty-state", reason, p, |st| {
            st.dns_search_edit.clear();
            st.app.dns_search.clear();
            st.dns_limit = RECORD_PAGE_SIZE;
        })]
    } else {
        filtered
            .into_iter()
            .take(row_count)
            .enumerate()
            .map(|(idx, entry)| {
                let first_fake = entry.ips.first().is_some_and(|ip| is_fake_ip(ip));
                let ip_line = if first_fake {
                    format!("{}  fake-ip", entry.ips.join(" "))
                } else {
                    entry.ips.join(" ")
                };
                let src = entry.from_server.as_deref().unwrap_or("系统缓存");
                let ttl_ratio = (entry.ttl as f32 / 1800.0).clamp(0.05, 1.0);
                let mut r = row()
                    .w_full()
                    .h(46.0)
                    .px(16.0)
                    .gap(12.0)
                    .items_center()
                    .hover(p.row_hover)
                    .child(
                        text(&entry.name)
                            .font(sans(13.0, 500.0))
                            .color(p.ink)
                            .truncate()
                            .grow(1.5)
                            .min_w(0.0),
                    )
                    .child(
                        text(ip_line)
                            .font(mono(12.0, 400.0))
                            .color(p.ink2)
                            .truncate()
                            .grow(1.6)
                            .min_w(0.0),
                    )
                    .child(
                        text(src)
                            .font(mono(11.0, 400.0))
                            .color(p.ink3)
                            .truncate()
                            .grow(1.3)
                            .min_w(0.0),
                    )
                    .child(
                        row()
                            .w(140.0)
                            .items_center()
                            .gap(10.0)
                            .child(progress_bar(ttl_ratio, 86.0, true, p))
                            .child(
                                row().w(42.0).justify_end().child(
                                    text(format!("{}s", entry.ttl))
                                        .font(mono(11.0, 400.0))
                                        .color(p.ink2),
                                ),
                            ),
                    );
                if idx + 1 < row_count {
                    r = r.border_sides([0.0, 0.0, 1.0, 0.0], p.line);
                }
                r
            })
            .collect()
    };

    if row_count < matches {
        rows.push(button_tonal(
            "dns-load-more",
            None,
            &format!("加载更多 · 已显示 {row_count} / {matches} 条"),
            p,
            |st| st.dns_limit = st.dns_limit.saturating_add(RECORD_PAGE_SIZE),
        ));
    }

    col()
        .w_full()
        .gap(18.0)
        .child(top)
        .child(site_card(s, p))
        .child(
            col().w_full().gap(12.0).child(records_bar).child(
                card(p)
                    .key("dns-table-card")
                    .w_full()
                    .child(header)
                    .children(rows)
                    .into_el(),
            ),
        )
}

fn build_query_card(s: &UiState, p: &Palette) -> El {
    let input_row = row()
        .w_full()
        .gap(10.0)
        .items_center()
        .child(
            row()
                .grow(1.0)
                .shrink()
                .h(40.0)
                .px(14.0)
                .radius(10.0)
                .continuous_corners()
                .clip_rounded(10.0)
                .fill(p.field_bg)
                .border(1.0, p.line2)
                .focus_within_ring(2.5, 1.0, p.focus_ring_color())
                .items_center()
                .gap(10.0)
                .child(icon(&icons::SEARCH, 15.0).color(p.ink3))
                .child(
                    themed_text_input(&s.dns_query_edit, mono(15.0, 400.0), p)
                        .key("dns-query-input")
                        .single_line()
                        .grow(1.0)
                        .shrink()
                        .placeholder("输入域名，例如 chatgpt.com", p.ink3)
                        .on_edit(|st: &mut UiState| &mut st.dns_query_edit)
                        .on_submit(|st: &mut UiState, _| submit_dns_query(st)),
                ),
        )
        .child(
            el().key("dns-query-btn")
                .h(40.0)
                .px(18.0)
                .radius(10.0)
                .continuous_corners()
                .fill(p.accent_fill)
                .hover(p.accent_2)
                .hover_motion(motion::HOVER_IN, motion::HOVER_OUT)
                .press_scale(0.97)
                .cursor(Cursor::Pointer)
                .center()
                .on_press(|st: &mut UiState| submit_dns_query(st))
                .child(text("解析").font(sans(13.0, 500.0)).color(p.accent_ink)),
        );

    let answer_block = if let Some(ans) = &s.app.dns_answer {
        let mut ip_row = row().items_center().gap(12.0).child(
            text(ans.answer.as_deref().unwrap_or("无解析结果"))
                .font(mono(28.0, 500.0))
                .color(p.ink),
        );
        if ans.is_fake_ip {
            ip_row = ip_row.child(pill("Fake-IP", p.accent_text, p.accent_soft, false));
        }

        let ttl_str = ans.ttl.map_or_else(|| "—".into(), |t| format!("{t}s"));

        row()
            .key(format!("dns-answer-{}", ans.name))
            .w_full()
            .flex_wrap()
            .pt(18.0)
            .gap(16.0)
            .border_sides([1.0, 0.0, 0.0, 0.0], p.line)
            .items_end()
            .justify_between()
            .transition(
                Transition::offset(0.0, 6.0)
                    .combined(Transition::opacity())
                    .springs(motion::OVERLAY_SPRINGS),
            )
            .child(
                col()
                    .min_w(0.0)
                    .gap(6.0)
                    .child(
                        text(format!("{} 解析为", ans.name))
                            .font(sans(11.0, 400.0))
                            .color(p.ink3)
                            .truncate()
                            .min_w(0.0),
                    )
                    .child(ip_row),
            )
            .child(
                row()
                    .gap(20.0)
                    .child(
                        col()
                            .items_end()
                            .gap(4.0)
                            .child(text("来源").font(sans(11.0, 400.0)).color(p.ink3))
                            .child(text(&ans.source).font(sans(13.0, 400.0)).color(p.ink)),
                    )
                    .child(
                        col()
                            .items_end()
                            .gap(4.0)
                            .child(text("耗时").font(sans(11.0, 400.0)).color(p.ink3))
                            .child(
                                text(format!("{:.1} ms", ans.elapsed_ms))
                                    .font(mono(13.0, 400.0))
                                    .color(p.ink),
                            ),
                    )
                    .child(
                        col()
                            .items_end()
                            .gap(4.0)
                            .child(text("TTL").font(sans(11.0, 400.0)).color(p.ink3))
                            .child(text(ttl_str).font(mono(13.0, 400.0)).color(p.ink)),
                    ),
            )
    } else {
        el().w_full()
            .pt(18.0)
            .border_sides([1.0, 0.0, 0.0, 0.0], p.line)
            .child(
                text(if s.app.dns_query_draft.is_empty() {
                    "输入域名后按回车或点击「解析」查看内核解析结果。"
                } else {
                    "内核返回的解析结果将显示在这里。"
                })
                .font(sans(12.0, 400.0))
                .color(p.ink3),
            )
    };

    card(p)
        .key("dns-query-card")
        .grow(1.5)
        .min_w(0.0)
        .padding(20.0)
        .gap(16.0)
        .child(
            row()
                .w_full()
                .items_center()
                .justify_between()
                .child(text("解析一个域名").font(sans(12.0, 500.0)).color(p.ink2))
                .child(
                    text("经 meow 内核的 DNS，与应用看到的一致")
                        .font(sans(11.0, 400.0))
                        .color(p.ink3),
                ),
        )
        .child(input_row)
        .child(answer_block)
        .into_el()
}

fn build_cache_card(s: &UiState, p: &Palette) -> El {
    let stats = s
        .app
        .capabilities
        .dns_cache_stats
        .then_some(s.app.dns_stats.as_ref())
        .flatten();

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

    let mut content = card(p)
        .key("dns-cache-card")
        .grow(1.0)
        .min_w(0.0)
        .padding(20.0)
        .gap(14.0)
        .child(
            row()
                .w_full()
                .items_center()
                .justify_between()
                .child(text("缓存").font(sans(12.0, 500.0)).color(p.ink2))
                .child(pill(
                    match s.app.settings.dns_strategy {
                        meowoo_model::DnsConfigStrategy::Subscription => "跟随订阅 DNS",
                        meowoo_model::DnsConfigStrategy::Override => {
                            s.app.settings.dns_mode.label()
                        }
                    },
                    p.good_ink,
                    p.good_soft,
                    false,
                )),
        )
        .child(
            row()
                .w_full()
                .gap(16.0)
                .child(
                    col()
                        .grow(1.0)
                        .gap(4.0)
                        .child(text("缓存记录").font(sans(11.0, 400.0)).color(p.ink3))
                        .child(text(entries_str).font(mono(20.0, 500.0)).color(val_color)),
                )
                .child(
                    col()
                        .grow(1.0)
                        .gap(4.0)
                        .child(text("命中率").font(sans(11.0, 400.0)).color(p.ink3))
                        .child(text(hit_str).font(mono(20.0, 500.0)).color(val_color)),
                ),
        )
        .child(
            col()
                .w_full()
                .gap(6.0)
                .child(
                    row()
                        .w_full()
                        .justify_between()
                        .child(
                            text(format!("Fake-IP 地址池 {cidr}"))
                                .font(sans(11.0, 400.0))
                                .color(p.ink3),
                        )
                        .child(text(pool_str).font(mono(11.0, 400.0)).color(p.ink3)),
                )
                .child(progress_bar_fluid(pool_ratio, stats.is_none(), p)),
        );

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
        content = content.child(
            row()
                .w_full()
                .px(12.0)
                .py(10.0)
                .radius(8.0)
                .fill(p.nav_hover)
                .border(1.0, p.line)
                .gap(8.0)
                .items_start()
                .child(icon(&icons::INFO, 14.0).color(p.ink3).pt(1.0))
                .child(
                    text(notice_msg)
                        .font(sans(11.0, 400.0))
                        .color(p.ink2)
                        .wrap()
                        .grow(1.0)
                        .min_w(0.0),
                ),
        );
    }

    content
        .child(el().grow(1.0))
        .child(
            row()
                .w_full()
                .gap(8.0)
                .child(
                    button_tonal("dns-flush-cache", None, "清空 DNS 缓存", p, |st| {
                        st.dispatch(UiCommand::FlushDnsCache);
                    })
                    .grow(1.0),
                )
                .child(
                    button_tonal("dns-flush-fakeip", None, "清空 Fake-IP", p, |st| {
                        st.dispatch(UiCommand::FlushFakeIp);
                    })
                    .grow(1.0),
                ),
        )
        .into_el()
}

fn start_site_check(st: &mut UiState) {
    let Some(domain) = meowoo_model::diagnosis::hostname(&st.dns_query_edit.text) else {
        st.show_toast(
            meowoo_model::ToastLevel::Warning,
            "请输入域名，例如 example.com",
            Some("请移除协议、路径、端口与查询参数".into()),
        );
        return;
    };
    if !st.app.core_is_serving() {
        st.show_toast(meowoo_model::ToastLevel::Warning, "请先启动内核", None);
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
        st.show_toast(
            meowoo_model::ToastLevel::Warning,
            "未能提交网站诊断，请重试",
            None,
        );
    }
}

fn site_card(s: &UiState, p: &Palette) -> El {
    use meowoo_model::{
        OutboundMode,
        diagnosis::{SiteResult, preview_rule},
    };
    let busy = s.site_request.is_some();
    let mut panel=card(p).key("dns-site-card").w_full().padding(18.0).gap(10.0)
        .child(row().w_full().items_center().gap(12.0)
            .child(col().grow(1.0).min_w(0.0).gap(4.0)
                .child(text("网站诊断").font(sans(14.0,600.0)).color(p.ink))
                .child(text("使用上方域名，经本机代理查询 DNS 并发送 HTTPS HEAD 请求，不跟随跳转。").font(sans(11.5,400.0)).color(p.ink3).wrap()))
            .child(button_tonal("dns-diagnose",None,if busy{"重新检测"}else if s.site_report.is_some(){"重测"}else{"开始诊断"},p,start_site_check)));
    if let Some((_, domain)) = &s.site_request {
        panel = panel.child(
            text(format!("正在检测 {domain} …"))
                .font(sans(12.0, 500.0))
                .color(p.ink2)
                .wrap(),
        );
    } else if let Some(report) = &s.site_report {
        let dns = report
            .dns
            .as_ref()
            .and_then(|a| {
                a.answer.as_ref().map(|ip| {
                    format!(
                        "{ip}{} · {:.0} ms",
                        if a.is_fake_ip { " (Fake-IP)" } else { "" },
                        a.elapsed_ms
                    )
                })
            })
            .unwrap_or_else(|| "无解析结果".into());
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
            SiteResult::Unreachable
                if report
                    .dns
                    .as_ref()
                    .and_then(|a| a.answer.as_ref())
                    .is_none() =>
            {
                ("未连通".into(), "请先检查 DNS 上游和域名拼写。")
            }
            SiteResult::Unreachable => (
                "未连通".into(),
                "检查规则是否拦截该网站、证书是否有效，或更换节点后重测。",
            ),
        };
        let route = if let Some(rule) = &report.rule {
            format!("同期新连接 · {rule} · {}", report.chains.join(" → "))
        } else if s.app.mode != OutboundMode::Rule {
            format!(
                "当前{}模式 · 所选出口 {}",
                s.app.mode.label(),
                s.app.resolved_exit().name
            )
        } else if let Some((rule, uncertain)) = preview_rule(&report.domain, &s.app.rules.rules) {
            let qualifier = if uncertain {
                "前面有动态条件，仅供参考"
            } else {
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
        let target = if s.app.mode == OutboundMode::Rule {
            report
                .chains
                .iter()
                .rev()
                .find(|name| {
                    s.app
                        .proxy_page_group(name)
                        .is_some_and(|g| g.is_selectable())
                })
                .cloned()
                .or_else(|| {
                    if report.rule.is_some() {
                        return None;
                    }
                    let (rule, false) = preview_rule(&report.domain, &s.app.rules.rules)? else {
                        return None;
                    };
                    s.app.proxy_page_group(&rule.proxy).map(|g| g.name.clone())
                })
        } else {
            None
        };
        panel = panel
            .child(
                text(format!(
                    "{} · {result} · {} ms",
                    report.domain, report.elapsed_ms
                ))
                .font(sans(13.0, 600.0))
                .color(p.ink)
                .wrap(),
            )
            .child(
                text(format!("DNS · {dns}"))
                    .font(mono(12.0, 400.0))
                    .color(p.ink2)
                    .wrap(),
            )
            .child(text(route).font(sans(12.0, 400.0)).color(p.ink2).wrap())
            .child(
                row()
                    .w_full()
                    .items_center()
                    .gap(10.0)
                    .child(
                        text(suggestion)
                            .font(sans(12.0, 400.0))
                            .color(p.ink2)
                            .grow(1.0)
                            .min_w(0.0)
                            .wrap(),
                    )
                    .child(button_tonal(
                        "dns-switch",
                        None,
                        "切换节点",
                        p,
                        move |st| {
                            st.go_to_proxy_group(
                                target.clone().or_else(|| st.app.primary_group_name()),
                            )
                        },
                    )),
            );
    }
    panel.into_el()
}

pub(super) fn submit_dns_query(st: &mut UiState) {
    let name = st.dns_query_edit.text.trim();
    st.app.dns_query_draft = name.to_owned();
    st.app.dns_answer = None;
    if name.is_empty() {
        st.show_toast(
            meowoo_model::ToastLevel::Warning,
            "请输入要解析的域名",
            None,
        );
    } else if !st.app.core_is_serving() {
        st.show_toast(meowoo_model::ToastLevel::Warning, "请先启动内核", None);
    } else if !st.dispatch(UiCommand::QueryDns(name.to_owned())) {
        st.show_toast(
            meowoo_model::ToastLevel::Warning,
            "未能提交 DNS 查询，请重试",
            None,
        );
    }
}
