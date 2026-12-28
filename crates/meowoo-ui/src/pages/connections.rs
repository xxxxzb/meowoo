//! Connections page: live table + filter/search/pause/close-all + slide-over detail drawer.

use super::table;
use crate::icons;
use crate::layout::{ElementExt, flex_col, inline_row, row_strip, split_row, stack, styled_text};
use crate::state::UiState;
use crate::theme::{DRAWER_WIDTH, Palette, mono, motion, sans};
use crate::widgets::{SearchField, app_avatar};
use meowoo_model::format::{format_bytes, format_rate_inline, is_fake_ip};
use meowoo_model::{ConnectionEntry, ConnectionFilter, Page, ToastLevel, UiCommand};
use rune::{Cursor, Edge, El, Transition, col, el, icon};

fn set_filter(st: &mut UiState, filter: ConnectionFilter) {
    if st.connections.filter != filter {
        st.connections.confirm = None;
        st.connections.filter = filter;
    }
}

pub fn view(s: &UiState, p: &Palette) -> El {
    let state = &s.connections;
    let connections = &s.app.connections.connections;
    let query = state.search.text.trim();
    let hit = crate::search_for(query);
    let (category, direct) = match state.filter {
        ConnectionFilter::All => (None, None),
        ConnectionFilter::Proxy => (Some("经代理"), Some(false)),
        ConnectionFilter::Direct => (Some("直连"), Some(true)),
    };
    let joined_rule = query.contains(',');
    let mut ids = Vec::new();
    let rows =
        table::Table::Connections.page(connections.iter(), state.limit, query, category, |c| {
            if direct.is_some_and(|expected| c.is_direct() != expected) {
                return false;
            }
            let matches = query.is_empty()
                || hit(c.metadata.display_host())
                || hit(&c.metadata.process)
                || if joined_rule {
                    hit(&c.display_rule())
                } else {
                    hit(&c.rule) || hit(&c.rule_payload)
                };
            if matches && state.confirm.is_none() {
                ids.push(c.id.clone());
            }
            matches
        });
    let total_conns = rows.total;
    let loaded = rows.visible.len();

    let filter_seg = p.segments(
        "connections:filter-seg",
        state.filter,
        [
            ("cx-all", "全部", ConnectionFilter::All),
            ("cx-proxy", "经代理", ConnectionFilter::Proxy),
            ("cx-direct", "直连", ConnectionFilter::Direct),
        ],
        set_filter,
    );

    let mut active_summary = inline_row(6.0)
        .key("cx-active-summary")
        .child(p.note("活跃"))
        .child(p.mono_value(total_conns.to_string()).key("cx-active-count"));
    if let Some(count) = rows.count_label(p) {
        active_summary.extend_children([p.note("·"), p.note("匹配"), count]);
    }

    let rate = |label: &str, bps| {
        inline_row(6.0)
            .child(p.note(label))
            .child(p.mono_value(format_rate_inline(bps)))
    };
    let summary = inline_row(18.0).children([
        active_summary,
        rate("下载", s.app.current_down_bps),
        rate("上传", s.app.current_up_bps),
    ]);

    let mut bulk = inline_row(6.0);
    if let Some((ids, hidden)) = &state.confirm {
        let count = ids.len();
        bulk.extend_children([
            styled_text(
                format!("将断开 {count} 条，含 {hidden} 条隐藏连接"),
                sans(11.0, 500.0),
                p.bad_ink,
            ),
            p.tonal("cx-cancel", "取消", |st| st.connections.confirm = None),
            p.danger("cx-confirm", "确认断开", |st| {
                if let Some((ids, _)) = st.connections.confirm.take() {
                    st.dispatch(UiCommand::CloseConnections(ids));
                }
            }),
        ]);
    } else {
        if !ids.is_empty() {
            bulk.push_child(p.tonal(
                "cx-close-matched",
                &format!("断开匹配的 {} 条", rows.count),
                move |st| st.send_action(UiCommand::CloseConnections(ids.clone())),
            ));
        }
        if total_conns > 0 {
            bulk.push_child(p.danger(
                "cx-close-all",
                &format!("全部断开 ({total_conns})"),
                move |st| {
                    let current = &st.app.connections.connections;
                    let hidden = current.len().saturating_sub(loaded);
                    let ids = current.iter().map(|c| c.id.clone()).collect();
                    st.connections.confirm = Some((ids, hidden));
                },
            ));
        }
    }

    let tools = table::toolbar(filter_seg, summary).children([
        inline_row(8.0).children([
            SearchField::CONNECTIONS.render(&state.search, "域名、进程或规则", 196.0, p),
            table::pause("cx-pause", state.paused, p, |st| {
                st.connections.paused = !st.connections.paused
            }),
        ]),
        bulk,
    ]);

    let header = table::header("conn-table-header", 12.0, p).children([
        p.caption("目标").weighted(2.2),
        p.caption("规则").weighted(1.4),
        p.caption("链路").weighted(1.6),
        table::right(88.0, p.caption("下载")),
        table::right(80.0, p.caption("上传")),
        el().w(26.0),
    ]);

    let selected = state.selected_id.as_deref();
    let list = rows.list(p, Some(header), |c, last| {
        connection_row(c, selected == Some(&c.id), last, p)
    });
    table::page(14.0).child(tools).child(list)
}

fn avatar(name: &str, size: f32, p: &Palette) -> El {
    let first = name.chars().next().unwrap_or('?');
    let letter = first.to_ascii_uppercase().to_string();
    app_avatar(&letter, name, size, p)
}

fn chain_label(chains: &[String]) -> String {
    const SEPARATOR: &str = " › ";
    let size = chains.iter().map(String::len).sum::<usize>()
        + chains.len().saturating_sub(1) * SEPARATOR.len();
    let mut label = String::with_capacity(size);
    table::append_joined(
        &mut label,
        chains.iter().rev().map(String::as_str),
        SEPARATOR,
    );
    label
}

fn connection_row(c: &ConnectionEntry, selected: bool, is_last: bool, p: &Palette) -> El {
    let host = c.metadata.display_host();
    let proc_name = c.metadata.display_process();
    let sub = format!(
        "{proc_name} · {} :{}",
        c.metadata.network, c.metadata.destination_port
    );

    let direct = c.is_direct();
    let chain = if direct {
        "直连".into()
    } else {
        chain_label(&c.chains)
    };
    let chain_ink = if direct { p.ink3 } else { p.ink2 };

    let select_id = c.id.clone();
    let close_id = c.id.clone();
    let down_hot = c.down_speed > 512 * 1024;

    let r = table::line(48.0, 12.0, is_last, p)
        .key(format!("conn-{}", c.id))
        .hover_group()
        .hover_motion(motion::HOVER_IN, motion::HOVER_OUT)
        .cursor(Cursor::Pointer)
        .on_press(move |st: &mut UiState| {
            st.connections.confirm = None;
            st.connections.selected_id = Some(select_id.clone());
        })
        .children([
            inline_row(10.0).weighted(2.2).children([
                avatar(proc_name, 22.0, p),
                flex_col(1.0)
                    .child(p.title(host).truncate())
                    .child(p.caption(sub).truncate()),
            ]),
            p.detail(c.display_rule()).truncate().weighted(1.4),
            styled_text(chain, sans(12.0, 400.0), chain_ink)
                .truncate()
                .weighted(1.6),
            table::right(
                88.0,
                styled_text(
                    format_bytes(c.download),
                    mono(12.0, 400.0),
                    if down_hot { p.accent_text } else { p.ink2 },
                ),
            ),
            table::right(80.0, p.data_text(format_bytes(c.upload))),
            p.icon_button(format!("conn-x-{}", c.id), format!("断开 {host}"), 24.0)
                .continuous_corners()
                .group_opacity(0.45, 1.0)
                .hover(p.bad_soft)
                .pressable(0.92)
                .on_press(move |st: &mut UiState| {
                    if st.dispatch(UiCommand::CloseConnection(close_id.clone()))
                        && st.connections.selected_id.as_deref() == Some(close_id.as_str())
                    {
                        st.connections.selected_id = None;
                    }
                })
                .child(icon(&icons::CLOSE, 12.0).color(p.ink3)),
        ]);
    if selected {
        r.fill(p.accent_soft)
    } else {
        r.hover(p.row_hover)
    }
}

/// Slide-over detail drawer mounted on the right edge when a connection is selected.
pub fn detail_drawer(s: &UiState, p: &Palette) -> Option<El> {
    let conn = s.connections.selected(&s.app)?;

    let meta = &conn.metadata;
    let host = meta.display_host();
    let proc_name = meta.display_process();
    let header_sub = format!(
        "{proc_name} · {} · 端口 {}",
        meta.network, meta.destination_port
    );

    let kv = |label: &str, value: String, font| {
        split_row(12.0)
            .py(10.0)
            .bottom_divider(p)
            .child(p.note(label))
            .child(styled_text(value, font, p.ink).truncate())
    };
    let data = |label: &str, value| kv(label, value, mono(12.0, 400.0));

    let chain_steps = conn.chains.iter().enumerate().rev().map(|(idx, hop)| {
        let is_end = idx == 0;
        let dot = crate::layout::dot(9.0, if is_end { p.accent_fill } else { p.pop })
            .border(1.5, if is_end { p.accent_fill } else { p.line3 });
        inline_row(10.0).py(4.0).children([
            dot,
            styled_text(
                hop.as_str(),
                sans(12.0, if is_end { 500.0 } else { 400.0 }),
                if is_end { p.accent } else { p.ink2 },
            ),
        ])
    });

    let source = if meta.source_ip.is_empty() && meta.source_port == 0 {
        "—".into()
    } else {
        format!("{}:{}", meta.source_ip, meta.source_port)
    };
    let inbound = format!("{} · {}", meta.inbound_name, meta.inbound_port);
    let dst_ip_label = if is_fake_ip(&meta.destination_ip) {
        format!("{}  fake-ip", meta.destination_ip)
    } else {
        table::or_dash(&meta.destination_ip).to_owned()
    };

    let default_policy = conn
        .chains
        .last()
        .filter(|c| !c.is_empty())
        .cloned()
        .or_else(|| s.app.primary_group_name())
        .unwrap_or_else(|| "节点选择".into());
    let hostname = [&meta.host, &meta.sniff_host]
        .into_iter()
        .find_map(|h| meowoo_model::diagnosis::hostname(h));
    let rule_copy = hostname
        .as_ref()
        .map(|domain| format!("DOMAIN,{domain},{default_policy}"))
        .or_else(|| {
            [&meta.destination_ip, &meta.host]
                .into_iter()
                .filter_map(|raw| raw.trim().parse::<std::net::IpAddr>().ok())
                .find(|ip| !is_fake_ip(&ip.to_canonical().to_string()))
                .map(|ip| {
                    let prefix = if ip.is_ipv4() { 32 } else { 128 };
                    format!("IP-CIDR,{ip}/{prefix},{default_policy}")
                })
        });
    let close_id = conn.id.clone();

    let for_log = host.to_string();
    fn rule_kind(value: &str) -> impl Iterator<Item = u8> {
        value
            .bytes()
            .filter(|b| *b != b'-')
            .map(|b| b.to_ascii_lowercase())
    }
    let rules = &s.app.rules.rules;
    let fallback = if conn.rule_payload.is_empty() {
        &conn.rule
    } else {
        &conn.rule_payload
    };
    let query = rules
        .iter()
        .find(|r| {
            !r.extra.disabled
                && r.payload.eq_ignore_ascii_case(&conn.rule_payload)
                && rule_kind(&r.rule_type).eq(rule_kind(&conn.rule))
        })
        .map(|r| format!("#{}", r.index + 1))
        .unwrap_or_else(|| fallback.clone());
    let draft = rule_copy.clone();
    let actions = row_strip(6.0).flex_wrap().pt(12.0).children([
        p.tonal("drawer-locate-rule", "定位规则", move |st| {
            st.go(Page::Rules);
            st.rules.focus(&query);
        }),
        p.tonal("drawer-dns", "查询域名", move |st| {
            let Some(domain) = &hostname else {
                st.inform("这条连接没有可查询的域名");
                return;
            };
            st.go(Page::Dns);
            st.dns.query.replace_text(domain);
            st.site_report = None;
            st.site_request = None;
            super::dns::submit_dns_query(st);
        }),
        p.tonal("drawer-logs", "相关日志", move |st| {
            st.go(Page::Logs);
            st.logs.level = None;
            st.logs.search.replace_text(&for_log);
        }),
        p.tonal("drawer-add-rule", "创建规则", move |st| {
            let Some(draft) = &draft else {
                st.inform("未找到可用域名或真实目标 IP，无法创建规则");
                return;
            };
            st.go(Page::Rules);
            if st.rules.draft.text.is_empty() {
                st.rules.draft.replace_text(draft);
            } else {
                st.inform("已保留尚未提交的规则草稿");
            }
            st.rules.add_open = true;
        }),
    ]);

    let heading = |label: &str, bottom| p.caption(label).pt(16.0).pb(bottom);
    let flow = |label: &str, speed, total| {
        data(
            label,
            format!("{} · 共 {}", format_rate_inline(speed), format_bytes(total)),
        )
    };
    let body = col().w_full().px(20.0).pb(20.0).children([
        heading("命中规则", 4.0),
        data("规则", conn.display_rule()),
        actions,
        heading("链路", 6.0),
        stack(4.0).children(chain_steps),
        heading("流量", 4.0),
        flow("下载", conn.down_speed, conn.download),
        flow("上传", conn.up_speed, conn.upload),
        heading("元数据", 4.0),
        data("来源", source),
        data("目标 IP", dst_ip_label),
        kv("入站", inbound, sans(12.0, 400.0)),
        data("进程路径", table::or_dash(&meta.process_path).to_owned()),
    ]);

    let footer_button = |key: &str, hover| {
        el().key(key)
            .grow(1.0)
            .h(30.0)
            .framed(7.0, p.tag_bg, p.line2)
            .hover(hover)
            .cursor(Cursor::Pointer)
            .center()
    };
    Some(
        col()
            .key("conn-drawer")
            .w(DRAWER_WIDTH)
            .h_full()
            .backdrop_blur(14.0)
            .fill(p.pop.alpha(if p.dark { 0.88 } else { 0.92 }))
            .border_sides([0.0, 0.0, 0.0, 1.0], p.line2)
            .shadow(0.0, 40.0, p.shadow_color(if p.dark { 0.6 } else { 0.20 }))
            .motion(motion::SURFACE)
            .transition(
                Transition::move_edge(Edge::Trailing)
                    .combined(Transition::opacity())
                    .springs(motion::DRAWER_SPRINGS),
            )
            .children([
                row_strip(12.0)
                    .padding(20.0)
                    .items_start()
                    .bottom_divider(p)
                    .children([
                        avatar(proc_name, 36.0, p),
                        flex_col(3.0)
                            .child(p.heading(host).truncate())
                            .child(p.note(header_sub).truncate()),
                        p.icon_button("drawer-close", "关闭详情", 28.0)
                            .continuous_corners()
                            .fill(p.tag_bg)
                            .border(1.0, p.line2)
                            .hover(p.nav_active)
                            .pressable(0.92)
                            .on_press(|st: &mut UiState| st.connections.selected_id = None)
                            .child(icon(&icons::CLOSE, 13.0).color(p.ink2)),
                    ]),
                table::scroll("drawer-body-scroll", body),
                row_strip(8.0)
                    .padding(16.0)
                    .border_sides([1.0, 0.0, 0.0, 0.0], p.line)
                    .children([
                        footer_button("drawer-copy-rule", p.nav_active)
                            .on_press_tx(move |st: &mut UiState, tx| {
                                let Some(rule_copy) = &rule_copy else {
                                    st.inform("未找到可用域名或真实目标 IP，无法复制规则");
                                    return;
                                };
                                tx.copy(rule_copy.clone());
                                st.show_toast(
                                    ToastLevel::Success,
                                    "已复制为规则",
                                    Some(rule_copy.clone()),
                                );
                            })
                            .child(styled_text("复制为规则", sans(12.0, 500.0), p.ink)),
                        footer_button("drawer-kill", p.bad_soft)
                            .on_press(move |st: &mut UiState| {
                                if st.dispatch(UiCommand::CloseConnection(close_id.clone())) {
                                    st.connections.selected_id = None;
                                }
                            })
                            .child(styled_text("断开连接", sans(12.0, 500.0), p.bad_ink)),
                    ]),
            ]),
    )
}
