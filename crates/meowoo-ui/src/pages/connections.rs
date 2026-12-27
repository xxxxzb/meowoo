//! Connections page: live table + filter/search/pause/close-all + slide-over detail drawer.

use meowoo_model::format::{format_bytes, format_rate_inline, is_fake_ip};
use meowoo_model::{ConnectionEntry, ConnectionFilter, UiCommand};
use rune::{Cursor, Edge, El, ScrollSpec, Transition, col, el, icon, row, text};

use crate::icons;
use crate::state::UiState;
use crate::theme::{DRAWER_WIDTH, LIST_FADE_BOTTOM, LIST_FADE_TOP, Palette, mono, motion, sans};
use crate::widgets::{
    TableEmptyReason, app_avatar, button_ghost, button_tonal, card, quoted_search_filter,
    search_box, seg_container, seg_item, table_empty_state,
};

fn set_filter(st: &mut UiState, filter: ConnectionFilter) {
    if st.app.conn_filter != filter {
        st.confirm_connections = None;
        st.app.conn_filter = filter;
    }
}

pub fn view(s: &UiState, p: &Palette) -> El {
    let total_conns = s.app.connections.connections.len();
    let trimmed_search = s.app.conn_search.trim();
    let query = trimmed_search.to_ascii_lowercase();
    let mut filter_parts = Vec::new();
    match s.app.conn_filter {
        ConnectionFilter::All => {}
        ConnectionFilter::Proxy => filter_parts.push("经代理".into()),
        ConnectionFilter::Direct => filter_parts.push("直连".into()),
    }
    if !trimmed_search.is_empty() {
        filter_parts.push(quoted_search_filter(trimmed_search));
    }
    let is_filtered = !filter_parts.is_empty();

    let filtered: Vec<&ConnectionEntry> = s
        .app
        .connections
        .connections
        .iter()
        .filter(|c| {
            let mode_ok = match s.app.conn_filter {
                ConnectionFilter::All => true,
                ConnectionFilter::Proxy => !c.is_direct(),
                ConnectionFilter::Direct => c.is_direct(),
            };
            let q_ok = query.is_empty()
                || c.metadata
                    .display_host()
                    .to_ascii_lowercase()
                    .contains(&query)
                || c.metadata.process.to_ascii_lowercase().contains(&query)
                || c.display_rule().to_ascii_lowercase().contains(&query);
            mode_ok && q_ok
        })
        .collect();
    let filtered_count = filtered.len();
    let loaded = filtered_count.min(s.conn_limit);

    let filter_seg = seg_container(
        "connections:filter-seg",
        p,
        vec![
            seg_item(
                "cx-all",
                "全部",
                s.app.conn_filter == ConnectionFilter::All,
                p,
                |st| set_filter(st, ConnectionFilter::All),
            ),
            seg_item(
                "cx-proxy",
                "经代理",
                s.app.conn_filter == ConnectionFilter::Proxy,
                p,
                |st| set_filter(st, ConnectionFilter::Proxy),
            ),
            seg_item(
                "cx-direct",
                "直连",
                s.app.conn_filter == ConnectionFilter::Direct,
                p,
                |st| set_filter(st, ConnectionFilter::Direct),
            ),
        ],
    );

    let mut active_summary = row()
        .key("cx-active-summary")
        .items_center()
        .gap(6.0)
        .child(text("活跃").font(sans(12.0, 400.0)).color(p.ink3))
        .child(
            text(total_conns.to_string())
                .key("cx-active-count")
                .font(mono(12.0, 500.0))
                .color(p.ink),
        );
    if is_filtered && total_conns > 0 {
        active_summary = active_summary
            .child(text("·").font(sans(12.0, 400.0)).color(p.ink3))
            .child(text("匹配").font(sans(12.0, 400.0)).color(p.ink3))
            .child(
                text(filtered_count.to_string())
                    .key("cx-filtered-count")
                    .font(mono(12.0, 500.0))
                    .color(if filtered_count == 0 {
                        p.ink3
                    } else {
                        p.accent_text
                    }),
            );
    }

    let summary = row()
        .items_center()
        .gap(18.0)
        .child(active_summary)
        .child(
            row()
                .items_center()
                .gap(6.0)
                .child(text("下载").font(sans(12.0, 400.0)).color(p.ink3))
                .child(
                    text(format_rate_inline(s.app.current_down_bps))
                        .font(mono(12.0, 500.0))
                        .color(p.ink),
                ),
        )
        .child(
            row()
                .items_center()
                .gap(6.0)
                .child(text("上传").font(sans(12.0, 400.0)).color(p.ink3))
                .child(
                    text(format_rate_inline(s.app.current_up_bps))
                        .font(mono(12.0, 500.0))
                        .color(p.ink),
                ),
        );

    let mut bulk = row().items_center().gap(6.0);
    if let Some((ids, hidden)) = &s.confirm_connections {
        let count = ids.len();
        bulk = bulk
            .child(
                text(format!("将断开 {count} 条，含 {hidden} 条隐藏连接"))
                    .font(sans(11.0, 500.0))
                    .color(p.bad_ink),
            )
            .child(button_tonal("cx-cancel", None, "取消", p, |st| {
                st.confirm_connections = None
            }))
            .child(button_ghost(
                "cx-confirm",
                None,
                "确认断开",
                false,
                true,
                p,
                |st| {
                    if let Some((ids, _)) = st.confirm_connections.take() {
                        st.dispatch(UiCommand::CloseConnections(ids));
                    }
                },
            ));
    } else {
        if is_filtered && filtered_count > 0 {
            let ids: Vec<_> = filtered.iter().map(|c| c.id.clone()).collect();
            bulk = bulk.child(button_tonal(
                "cx-close-matched",
                None,
                &format!("断开匹配的 {filtered_count} 条"),
                p,
                move |st| {
                    st.dispatch(UiCommand::CloseConnections(ids.clone()));
                },
            ));
        }
        if total_conns > 0 {
            bulk = bulk.child(button_ghost(
                "cx-close-all",
                None,
                &format!("全部断开 ({total_conns})"),
                false,
                true,
                p,
                move |st| {
                    let ids: Vec<_> = st
                        .app
                        .connections
                        .connections
                        .iter()
                        .map(|c| c.id.clone())
                        .collect();
                    let hidden = ids.len().saturating_sub(loaded);
                    st.confirm_connections = Some((ids, hidden));
                },
            ));
        }
    }

    let tools = row()
        .w_full()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(10.0)
        .child(
            row()
                .flex_wrap()
                .items_center()
                .gap(12.0)
                .child(filter_seg)
                .child(summary),
        )
        .child(
            row()
                .items_center()
                .gap(8.0)
                .child(search_box(
                    "cx-search",
                    &s.conn_search_edit,
                    "域名、进程或规则",
                    196.0,
                    p,
                    |st| &mut st.conn_search_edit,
                    |st, _| {
                        st.confirm_connections = None;
                        st.app.conn_search.clone_from(&st.conn_search_edit.text);
                    },
                ))
                .child(button_tonal(
                    "cx-pause",
                    Some(if s.app.conn_paused {
                        &icons::PLAY
                    } else {
                        &icons::PAUSE
                    }),
                    if s.app.conn_paused {
                        "继续"
                    } else {
                        "暂停"
                    },
                    p,
                    |st| st.app.conn_paused = !st.app.conn_paused,
                )),
        )
        .child(bulk);

    let header = row()
        .key("conn-table-header")
        .w_full()
        .h(36.0)
        .px(16.0)
        .gap(12.0)
        .items_center()
        .fill(p.card_top)
        .border_sides([0.0, 0.0, 1.0, 0.0], p.line)
        .child(
            text("目标")
                .font(sans(11.0, 400.0))
                .color(p.ink3)
                .grow(2.2)
                .min_w(0.0),
        )
        .child(
            text("规则")
                .font(sans(11.0, 400.0))
                .color(p.ink3)
                .grow(1.4)
                .min_w(0.0),
        )
        .child(
            text("链路")
                .font(sans(11.0, 400.0))
                .color(p.ink3)
                .grow(1.6)
                .min_w(0.0),
        )
        .child(
            row()
                .w(88.0)
                .justify_end()
                .child(text("下载").font(sans(11.0, 400.0)).color(p.ink3)),
        )
        .child(
            row()
                .w(80.0)
                .justify_end()
                .child(text("上传").font(sans(11.0, 400.0)).color(p.ink3)),
        )
        .child(el().w(26.0));

    let visible: Vec<&ConnectionEntry> = filtered.into_iter().take(loaded).collect();
    let row_count = visible.len();
    let mut rows: Vec<El> = if visible.is_empty() {
        let reason = if total_conns == 0 {
            TableEmptyReason::NoData("暂无活跃连接")
        } else {
            TableEmptyReason::NoMatch {
                total: total_conns,
                item_noun: "活跃连接",
                filter_parts: &filter_parts,
                clear_btn_key: "cx-clear-filter",
            }
        };
        vec![table_empty_state("conn-empty-state", reason, p, |st| {
            st.confirm_connections = None;
            st.app.conn_filter = ConnectionFilter::All;
            st.app.conn_search.clear();
            st.conn_search_edit.clear();
        })]
    } else {
        visible
            .into_iter()
            .enumerate()
            .map(|(idx, c)| {
                connection_row(
                    c,
                    s.app.selected_conn_id.as_deref() == Some(&c.id),
                    idx + 1 == row_count,
                    p,
                )
            })
            .collect()
    };

    if loaded < filtered_count {
        rows.push(button_tonal(
            "cx-load-more",
            None,
            &format!("加载更多 · 已显示 {loaded} / {filtered_count} 条"),
            p,
            |st| {
                st.confirm_connections = None;
                st.conn_limit = st.conn_limit.saturating_add(120);
            },
        ));
    }
    let rows_scroll = col()
        .key("conn-list-scroll")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .clip_fade(0.0, LIST_FADE_TOP, 0.0, LIST_FADE_BOTTOM)
        .child(
            col()
                .w_full()
                .pt(LIST_FADE_TOP)
                .pb(LIST_FADE_BOTTOM)
                .children(rows),
        );

    let table = card(p)
        .key("conn-table-card")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(header)
        .child(rows_scroll)
        .into_el();

    col()
        .w_full()
        .h_full()
        .min_h(0.0)
        .gap(14.0)
        .child(tools)
        .child(table)
}

fn connection_row(c: &ConnectionEntry, selected: bool, is_last: bool, p: &Palette) -> El {
    let host = c.metadata.display_host();
    let proc_name = c.metadata.display_process();
    let letter = proc_name
        .chars()
        .next()
        .unwrap_or('?')
        .to_ascii_uppercase()
        .to_string();
    let sub = format!(
        "{proc_name} · {} :{}",
        c.metadata.network, c.metadata.destination_port
    );

    let chain_str = if c.is_direct() {
        "直连".into()
    } else {
        c.chains
            .iter()
            .rev()
            .cloned()
            .collect::<Vec<_>>()
            .join(" › ")
    };

    let select_id = c.id.clone();
    let close_id = c.id.clone();
    let down_hot = c.down_speed > 512 * 1024;

    let mut r = row()
        .key(format!("conn-{}", c.id))
        .w_full()
        .h(48.0)
        .px(16.0)
        .gap(12.0)
        .items_center()
        .hover_group()
        .hover_motion(motion::HOVER_IN, motion::HOVER_OUT)
        .cursor(Cursor::Pointer)
        .on_press(move |st: &mut UiState| {
            st.confirm_connections = None;
            st.app.selected_conn_id = Some(select_id.clone());
        })
        .child(
            row()
                .grow(2.2)
                .min_w(0.0)
                .items_center()
                .gap(10.0)
                .child(app_avatar(&letter, proc_name, 22.0, p))
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(1.0)
                        .child(text(host).font(sans(13.0, 500.0)).color(p.ink).truncate())
                        .child(text(sub).font(sans(11.0, 400.0)).color(p.ink3).truncate()),
                ),
        )
        .child(
            text(c.display_rule())
                .font(sans(12.0, 400.0))
                .color(p.ink2)
                .truncate()
                .grow(1.4)
                .min_w(0.0),
        )
        .child(
            text(chain_str)
                .font(sans(12.0, 400.0))
                .color(if c.is_direct() { p.ink3 } else { p.ink2 })
                .truncate()
                .grow(1.6)
                .min_w(0.0),
        )
        .child(
            row().w(88.0).justify_end().child(
                text(format_bytes(c.download))
                    .font(mono(12.0, 400.0))
                    .color(if down_hot { p.accent_text } else { p.ink2 }),
            ),
        )
        .child(
            row().w(80.0).justify_end().child(
                text(format_bytes(c.upload))
                    .font(mono(12.0, 400.0))
                    .color(p.ink2),
            ),
        )
        .child(
            el().key(format!("conn-x-{}", c.id))
                .role("button")
                .label(format!("断开 {host}"))
                .size(24.0, 24.0)
                .radius(6.0)
                .continuous_corners()
                .group_opacity(0.45, 1.0)
                .hover(p.bad_soft)
                .hover_motion(motion::HOVER_IN, motion::HOVER_OUT)
                .press_scale(0.92)
                .cursor(Cursor::Pointer)
                .center()
                .on_press(move |st: &mut UiState| {
                    if st.dispatch(UiCommand::CloseConnection(close_id.clone()))
                        && st.app.selected_conn_id.as_deref() == Some(close_id.as_str())
                    {
                        st.app.selected_conn_id = None;
                    }
                })
                .child(icon(&icons::CLOSE, 12.0).color(p.ink3)),
        );

    if !is_last {
        r = r.border_sides([0.0, 0.0, 1.0, 0.0], p.line);
    }
    if selected {
        r = r.fill(p.accent_soft);
    } else {
        r = r.hover(p.row_hover);
    }
    r
}

/// Slide-over detail drawer mounted on the right edge when a connection is selected.
pub fn detail_drawer(s: &UiState, p: &Palette) -> Option<El> {
    let sel_id = s.app.selected_conn_id.as_deref()?;
    let conn = s
        .app
        .connections
        .connections
        .iter()
        .find(|c| c.id == sel_id)?;

    let host = conn.metadata.display_host().to_string();
    let proc_name = conn.metadata.display_process().to_string();
    let letter = proc_name
        .chars()
        .next()
        .unwrap_or('?')
        .to_ascii_uppercase()
        .to_string();
    let header_sub = format!(
        "{proc_name} · {} · 端口 {}",
        conn.metadata.network, conn.metadata.destination_port
    );

    let kv = |k: &str, v: String, is_mono: bool| {
        row()
            .w_full()
            .py(10.0)
            .justify_between()
            .items_center()
            .gap(12.0)
            .border_sides([0.0, 0.0, 1.0, 0.0], p.line)
            .child(text(k).font(sans(12.0, 400.0)).color(p.ink3))
            .child(
                text(v)
                    .font(if is_mono {
                        mono(12.0, 400.0)
                    } else {
                        sans(12.0, 400.0)
                    })
                    .color(p.ink)
                    .truncate(),
            )
    };

    let mut chain_steps = col().w_full().gap(4.0);
    let rev_chains: Vec<&String> = conn.chains.iter().rev().collect();
    let last_idx = rev_chains.len().saturating_sub(1);
    for (idx, hop) in rev_chains.into_iter().enumerate() {
        let is_end = idx == last_idx;
        let dot = el()
            .size(9.0, 9.0)
            .radius(4.5)
            .fill(if is_end { p.accent_fill } else { p.pop })
            .border(1.5, if is_end { p.accent_fill } else { p.line3 });
        chain_steps = chain_steps.child(
            row().items_center().gap(10.0).py(4.0).child(dot).child(
                text(hop.as_str())
                    .font(sans(12.0, if is_end { 500.0 } else { 400.0 }))
                    .color(if is_end { p.accent } else { p.ink2 }),
            ),
        );
    }

    let dst_ip_label = if is_fake_ip(&conn.metadata.destination_ip) {
        format!("{}  fake-ip", conn.metadata.destination_ip)
    } else if conn.metadata.destination_ip.is_empty() {
        "—".into()
    } else {
        conn.metadata.destination_ip.clone()
    };

    let default_policy = conn
        .chains
        .last()
        .filter(|c| !c.is_empty())
        .cloned()
        .or_else(|| s.app.primary_group_name())
        .unwrap_or_else(|| "节点选择".into());
    let hostname = meowoo_model::diagnosis::hostname(&conn.metadata.host)
        .or_else(|| meowoo_model::diagnosis::hostname(&conn.metadata.sniff_host));
    let rule_copy = hostname
        .as_ref()
        .map(|domain| format!("DOMAIN,{domain},{default_policy}"))
        .or_else(|| {
            [&conn.metadata.destination_ip, &conn.metadata.host]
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
    let normalize = |value: &str| value.replace('-', "").to_ascii_lowercase();
    let query = s
        .app
        .rules
        .rules
        .iter()
        .find(|r| {
            !r.extra.disabled
                && normalize(&r.rule_type) == normalize(&conn.rule)
                && r.payload.eq_ignore_ascii_case(&conn.rule_payload)
        })
        .map(|r| format!("#{}", r.index + 1))
        .unwrap_or_else(|| {
            if conn.rule_payload.is_empty() {
                conn.rule.clone()
            } else {
                conn.rule_payload.clone()
            }
        });
    let draft = rule_copy.clone();
    let actions = row()
        .w_full()
        .flex_wrap()
        .gap(6.0)
        .pt(12.0)
        .child(button_tonal(
            "drawer-locate-rule",
            None,
            "定位规则",
            p,
            move |st| {
                st.go(meowoo_model::Page::Rules);
                st.focus_rule(&query);
            },
        ))
        .child(button_tonal(
            "drawer-dns",
            None,
            "查询域名",
            p,
            move |st| {
                let Some(domain) = &hostname else {
                    st.show_toast(
                        meowoo_model::ToastLevel::Info,
                        "这条连接没有可查询的域名",
                        None,
                    );
                    return;
                };
                st.go(meowoo_model::Page::Dns);
                st.dns_query_edit.replace_text(domain);
                st.site_report = None;
                st.site_request = None;
                super::dns::submit_dns_query(st);
            },
        ))
        .child(button_tonal(
            "drawer-logs",
            None,
            "相关日志",
            p,
            move |st| {
                st.go(meowoo_model::Page::Logs);
                st.app.log_level_filter = None;
                st.app.log_search = for_log.clone();
                st.log_search_edit.replace_text(&for_log);
            },
        ))
        .child(button_tonal(
            "drawer-add-rule",
            None,
            "创建规则",
            p,
            move |st| {
                let Some(draft) = &draft else {
                    st.show_toast(
                        meowoo_model::ToastLevel::Info,
                        "未找到可用域名或真实目标 IP，无法创建规则",
                        None,
                    );
                    return;
                };
                st.go(meowoo_model::Page::Rules);
                if st.add_rule_edit.text.is_empty() {
                    st.add_rule_edit.replace_text(draft);
                } else {
                    st.show_toast(
                        meowoo_model::ToastLevel::Info,
                        "已保留尚未提交的规则草稿",
                        None,
                    );
                }
                st.app.add_rule_open = true;
            },
        ));

    let body = col()
        .w_full()
        .px(20.0)
        .pb(20.0)
        .child(
            text("命中规则")
                .font(sans(11.0, 400.0))
                .color(p.ink3)
                .pt(16.0)
                .pb(4.0),
        )
        .child(kv("规则", conn.display_rule(), true))
        .child(actions)
        .child(
            text("链路")
                .font(sans(11.0, 400.0))
                .color(p.ink3)
                .pt(16.0)
                .pb(6.0),
        )
        .child(chain_steps)
        .child(
            text("流量")
                .font(sans(11.0, 400.0))
                .color(p.ink3)
                .pt(16.0)
                .pb(4.0),
        )
        .child(kv(
            "下载",
            format!(
                "{} · 共 {}",
                format_rate_inline(conn.down_speed),
                format_bytes(conn.download)
            ),
            true,
        ))
        .child(kv(
            "上传",
            format!(
                "{} · 共 {}",
                format_rate_inline(conn.up_speed),
                format_bytes(conn.upload)
            ),
            true,
        ))
        .child(
            text("元数据")
                .font(sans(11.0, 400.0))
                .color(p.ink3)
                .pt(16.0)
                .pb(4.0),
        )
        .child(kv(
            "来源",
            if conn.metadata.source_ip.is_empty() && conn.metadata.source_port == 0 {
                "—".into()
            } else if conn.metadata.source_ip.is_empty() {
                format!(":{}", conn.metadata.source_port)
            } else {
                format!("{}:{}", conn.metadata.source_ip, conn.metadata.source_port)
            },
            true,
        ))
        .child(kv("目标 IP", dst_ip_label, true))
        .child(kv(
            "入站",
            format!(
                "{} · {}",
                conn.metadata.inbound_name, conn.metadata.inbound_port
            ),
            false,
        ))
        .child(kv(
            "进程路径",
            if conn.metadata.process_path.is_empty() {
                "—".into()
            } else {
                conn.metadata.process_path.clone()
            },
            true,
        ));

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
            .child(
                row()
                    .w_full()
                    .padding(20.0)
                    .gap(12.0)
                    .items_start()
                    .border_sides([0.0, 0.0, 1.0, 0.0], p.line)
                    .child(app_avatar(&letter, &proc_name, 36.0, p))
                    .child(
                        col()
                            .grow(1.0)
                            .min_w(0.0)
                            .gap(3.0)
                            .child(text(&host).font(sans(15.0, 600.0)).color(p.ink).truncate())
                            .child(
                                text(header_sub)
                                    .font(sans(12.0, 400.0))
                                    .color(p.ink3)
                                    .truncate(),
                            ),
                    )
                    .child(
                        el().key("drawer-close")
                            .role("button")
                            .label("关闭详情")
                            .size(28.0, 28.0)
                            .radius(7.0)
                            .continuous_corners()
                            .fill(p.tag_bg)
                            .border(1.0, p.line2)
                            .hover(p.nav_active)
                            .hover_motion(motion::HOVER_IN, motion::HOVER_OUT)
                            .press_scale(0.92)
                            .cursor(Cursor::Pointer)
                            .center()
                            .on_press(|st: &mut UiState| st.app.selected_conn_id = None)
                            .child(icon(&icons::CLOSE, 13.0).color(p.ink2)),
                    ),
            )
            .child(
                col()
                    .key("drawer-body-scroll")
                    .grow(1.0)
                    .min_h(0.0)
                    .w_full()
                    .scroll(ScrollSpec {
                        stick_bottom: false,
                    })
                    .clip_fade(0.0, LIST_FADE_TOP, 0.0, LIST_FADE_BOTTOM)
                    .child(body),
            )
            .child(
                row()
                    .w_full()
                    .padding(16.0)
                    .gap(8.0)
                    .border_sides([1.0, 0.0, 0.0, 0.0], p.line)
                    .child(
                        el().key("drawer-copy-rule")
                            .grow(1.0)
                            .h(30.0)
                            .radius(7.0)
                            .fill(p.tag_bg)
                            .border(1.0, p.line2)
                            .hover(p.nav_active)
                            .cursor(Cursor::Pointer)
                            .center()
                            .on_press_tx(move |st: &mut UiState, tx| {
                                let Some(rule_copy) = &rule_copy else {
                                    st.show_toast(
                                        meowoo_model::ToastLevel::Info,
                                        "未找到可用域名或真实目标 IP，无法复制规则",
                                        None,
                                    );
                                    return;
                                };
                                tx.copy(rule_copy.clone());
                                st.show_toast(
                                    meowoo_model::ToastLevel::Success,
                                    "已复制为规则",
                                    Some(rule_copy.clone()),
                                );
                            })
                            .child(text("复制为规则").font(sans(12.0, 500.0)).color(p.ink)),
                    )
                    .child(
                        el().key("drawer-kill")
                            .grow(1.0)
                            .h(30.0)
                            .radius(7.0)
                            .fill(p.tag_bg)
                            .border(1.0, p.line2)
                            .hover(p.bad_soft)
                            .cursor(Cursor::Pointer)
                            .center()
                            .on_press(move |st: &mut UiState| {
                                if st.dispatch(UiCommand::CloseConnection(close_id.clone())) {
                                    st.app.selected_conn_id = None;
                                }
                            })
                            .child(text("断开连接").font(sans(12.0, 500.0)).color(p.bad_ink)),
                    ),
            ),
    )
}
