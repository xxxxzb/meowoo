//! Quiet dashboard: path first, policy and measurements second. Use the card palette,
//! 16/12/8 spacing and accent_text for the exit. The primary action probes the chain.

use super::table;
use crate::layout::{
    ElementExt, dot, flex_col, full_row, inline_row, row_strip, split_row, stack, styled_text,
};
use meowoo_model::{OutboundMode, Page, ProxyNode, UiCommand, format::country_badge};
use rune::{Cursor, El, col, el, icon, row, text};

use crate::icons;
use crate::state::UiState;
use crate::theme::{Palette, mono, sans};
use crate::widgets::ButtonStyle::{Ghost, Primary, Tonal};
use crate::widgets::{SearchField, country_badge_box, tag};

fn link(p: &Palette, extra: usize) -> El {
    let line = || el().grow(1.0).h(1.0).fill(p.accent_line);
    let mut arrow = row().min_w(28.0).grow(0.25).items_center().child(line());
    if extra > 0 {
        arrow = arrow
            .child(styled_text(format!("+{extra}"), mono(11.0, 500.0), p.accent_text).px(4.0))
            .child(line());
    }
    arrow.child(icon(&icons::CHEVRON_RIGHT, 14.0).color(p.accent_text))
}

fn station(key: &str, symbol: El, name: &str, caption: &str, p: &Palette) -> El {
    inline_row(10.0).key(key).min_w(0.0).children([
        symbol,
        flex_col(3.0)
            .child(p.heading(name).truncate_to_fit())
            .child(p.small_detail(caption).truncate_to_fit()),
    ])
}

pub(super) fn overview(s: &UiState, p: &Palette) -> Option<El> {
    let app = &s.app;
    let targets: Vec<_> = app.chain_targets().collect();
    if targets.is_empty() {
        return None;
    }
    let active = s
        .chain_target
        .as_ref()
        .and_then(|name| targets.iter().position(|node| &node.name == name))
        .or_else(|| {
            app.connections
                .connections
                .iter()
                .filter_map(|conn| conn.chains.first())
                .find_map(|name| targets.binary_search_by(|node| node.name.cmp(name)).ok())
        })
        .unwrap_or(0);
    let target = *targets.get(active)?;
    let path = app.configured_path(&target.name);
    let unavailable = if !app.core_is_serving() {
        Some("内核未运行")
    } else if app.mode == OutboundMode::Direct {
        Some("直连模式")
    } else {
        s.connections.paused.then_some("连接列表已暂停")
    };
    let mut hosts = std::collections::BTreeSet::new();
    let mut destination = None;
    let context = if let Some(reason) = unavailable {
        reason.to_owned()
    } else {
        let mut count = 0;
        let mut policy = None;
        for conn in &app.connections.connections {
            if conn.chains.first() != Some(&target.name) {
                continue;
            }
            let host = conn.metadata.display_host();
            if s.chain_expanded {
                hosts.insert(host);
            }
            destination = Some(match destination {
                Some(previous) if previous != host => "多个目标",
                _ => host,
            });
            if count == 0 {
                policy = conn.chains.last().filter(|g| *g != &target.name);
            } else if conn.chains.last() != policy {
                policy = None;
            }
            count += 1;
        }
        match policy {
            Some(group) => format!("{group} · {count} 条连接"),
            None if count == 0 => "暂无连接".into(),
            None => format!("出口有 {count} 条连接"),
        }
    };

    let mut head = full_row(8.0).children([
        p.strong("链式代理"),
        tag("配置路径", p),
        p.detail(context).flexible().truncate(),
    ]);
    if targets.len() > 1 {
        let next = targets[(active + 1) % targets.len()].name.clone();
        head.push_child(p.button(
            "ov-chain-next",
            Ghost(false),
            &icons::ARROW_RIGHT,
            &format!("下一条  {}/{}", active + 1, targets.len()),
            move |st| st.chain_target = Some(next.clone()),
        ));
    }
    let testing = app.testing_group.as_ref() == Some(&target.name);
    if app.core_is_serving() {
        let exit = target.name.clone();
        let subscription_id = app.settings.active_subscription_id.clone();
        let probe = move |st: &mut UiState| {
            st.send_action(UiCommand::TestChainDelay {
                subscription_id: subscription_id.clone(),
                exit: exit.clone(),
            });
        };
        head.push_child(p.delay_button("ov-chain-test", Tonal, "链路测速", testing, false, probe));
    }
    let pinned = target.name.clone();
    head.push_child(p.button(
        "ov-chain-details",
        Ghost(false),
        crate::widgets::disclosure_icon(s.chain_expanded),
        if s.chain_expanded { "收起" } else { "详情" },
        move |st| {
            st.chain_target = Some(pinned.clone());
            st.chain_expanded = !st.chain_expanded;
        },
    ));

    let mut panel = col()
        .insets(18.0, 16.0)
        .gap(16.0)
        .ambient_glow(
            [0.88, 0.85],
            [250.0, 138.0],
            p.accent_fill.alpha(if p.dark { 0.11 } else { 0.065 }),
        )
        .child(head);
    let hops = path.as_deref().unwrap_or_default();
    if let [front, middle @ .., exit] = hops {
        let remote = |key, hop: &meowoo_model::proxy_chain::ChainHop<'_>, role: &str, active| {
            let node = hop.node;
            let source = if node.is_group() {
                "动态选择"
            } else {
                hop.group.unwrap_or(&node.proxy_type)
            };
            let badge = country_badge_box(country_badge(&node.name), active, true, p);
            station(key, badge, &node.name, &format!("{role} · {source}"), p)
                .min_w(130.0)
                .grow(1.0)
        };
        let local_icon = el()
            .size(36.0, 32.0)
            .radius(8.0)
            .fill(p.tag_bg)
            .center()
            .child(icon(&icons::COMPUTER, 20.0).color(p.ink2));
        let mut lane = full_row(8.0).key("ov-chain-path").pb(4.0).children([
            station("ov-chain-local", local_icon, "本机", "起点", p).w(78.0),
            link(p, 0),
            remote("ov-chain-front", front, "前置", false),
            link(p, middle.len()),
            remote("ov-chain-exit", exit, "出口", true),
        ]);
        if let Some(host) = destination {
            let globe = dot(30.0, p.good_soft)
                .center()
                .child(icon(&icons::PROXIES, 19.0).color(p.good_ink));
            lane.extend_children([
                link(p, 0),
                station("ov-chain-destination", globe, host, "连接目标", p)
                    .min_w(142.0)
                    .grow(1.0),
            ]);
        }
        panel.push_child(lane);
    } else {
        let status = if path.is_none() {
            "路径信息不完整，请检查前置代理"
        } else {
            "前置代理当前为直连或已跳过"
        };
        panel.push_child(
            styled_text(
                format!("{} · {status}", target.name),
                sans(13.0, 500.0),
                p.warn_ink,
            )
            .wrap(),
        );
    }
    if s.chain_expanded {
        let mut lines = stack(10.0).key("ov-chain-full").section_break(12.0, p);
        let mut actions = full_row(12.0).child(
            p.detail(format!(
                "{} · 按配置和策略组当前选择推算，实际中转可能变化。",
                target.name
            ))
            .flexible()
            .wrap(),
        );
        if !target.is_group() && app.settings.active_subscription_id.is_some() {
            let name = target.name.clone();
            actions.push_child(p.ghost("ov-chain-edit", "调整前置代理", true, move |st| {
                open(st, Some(name.clone()))
            }));
        }
        for (index, hop) in hops.iter().enumerate() {
            let source = hop.group.map_or_else(String::new, |g| format!(" · {g}"));
            let label = format!("{} · {}{source}", hop.node.name, hop.node.proxy_type);
            let step = format!("{:02}", index + 1);
            lines.push_child(row_strip(12.0).children([
                styled_text(step, mono(12.0, 500.0), p.accent_text),
                p.emphasis(label).flexible().wrap(),
            ]));
        }
        if destination.is_some() {
            let mut summary = String::from("连接目标 · ");
            table::append_joined(&mut summary, hosts.iter().take(5).copied(), "、");
            if hosts.len() > 5 {
                summary.push_str(&format!(" 等 {} 个目标", hosts.len()));
            }
            lines.push_child(p.emphasis(summary).wrap());
        }
        panel.push_child(lines.child(actions));
    }
    Some(panel.in_page_card("ov-chain-card", p))
}

pub(crate) struct ChainEditor {
    subscription_id: String,
    exit: Option<String>,
    front: Option<String>,
}

pub(super) fn open(s: &mut UiState, exit: Option<String>) {
    let Some(subscription_id) = s.app.settings.active_subscription_id.clone() else {
        return;
    };
    s.go(Page::Proxies);
    s.chain_search.clear();
    s.chain_editor = Some(ChainEditor {
        subscription_id,
        exit,
        front: None,
    });
}

fn apply(s: &mut UiState, reset: bool) {
    let Some(edit) = &s.chain_editor else { return };
    let Some(exit) = edit.exit.clone() else {
        return;
    };
    let front = if reset { None } else { edit.front.clone() };
    if s.dispatch(UiCommand::SetDialerProxy {
        subscription_id: edit.subscription_id.clone(),
        exit: exit.clone(),
        front,
    }) {
        s.chain_target = Some(exit);
        s.go(Page::Overview);
    }
}

pub(super) fn editor(s: &UiState, edit: &ChainEditor, p: &Palette) -> El {
    let app = &s.app;
    let mut header = full_row(10.0).children([
        p.button(
            "chain-close",
            Ghost(false),
            &icons::CLOSE,
            "返回代理",
            |st| st.chain_editor = None,
        ),
        styled_text("链式代理", sans(18.0, 600.0), p.ink).grow(1.0),
    ]);
    if app.settings.active_subscription_id.as_ref() != Some(&edit.subscription_id) {
        return col()
            .gap(16.0)
            .child(header)
            .child(text("订阅已切换，请返回代理重新选择。").color(p.warn_ink));
    }
    let nodes = &app.proxies.proxies;
    let exit = edit.exit.as_deref();
    let blocked = exit
        .map(|name| app.proxies.blocked_fronts(name, &app.proxy_dialers))
        .unwrap_or_default();
    let selectable =
        |n: &ProxyNode| n.is_chain_candidate(exit.is_some()) && !blocked.contains(n.name.as_str());
    let hit = crate::search_for(s.chain_search.text.trim());
    let mut body = stack(16.0);
    if let Some(name) = exit {
        header.push_child(p.ghost("chain-change-exit", "更换出口", false, |st| {
            open(st, None)
        }));
        if app
            .settings
            .dialer_overrides(&edit.subscription_id)
            .is_some_and(|map| map.contains_key(name))
        {
            header.push_child(p.ghost("chain-restore", "恢复订阅配置", false, |st| {
                apply(st, true)
            }));
        }
        if nodes
            .get(name)
            .is_some_and(|node| node.is_chain_candidate(false))
            && edit
                .front
                .as_ref()
                .and_then(|n| nodes.get(n))
                .is_some_and(selectable)
        {
            header.push_child(p.button(
                "chain-save",
                Primary,
                &icons::CHECK,
                "应用前置代理",
                |st| apply(st, false),
            ));
        }
        let front = edit
            .front
            .as_ref()
            .or_else(|| app.proxy_dialers.get(name))
            .map_or("未设置", String::as_str);
        body.push_child(
            col()
                .padding(16.0)
                .gap(8.0)
                .children([
                    p.headline(format!("本机   →   {front}   →   {name}"))
                        .wrap(),
                    p.detail("仅对当前订阅生效。所有使用此出口的规则都会经过前置代理。")
                        .wrap(),
                ])
                .in_card(p)
                .w_full(),
        );
    }
    let (title, list_key) = if exit.is_some() {
        ("选择前置节点或策略组 · 已排除循环路径", "chain-front-list")
    } else {
        ("选择出口节点 · 可通过 YAML 导入自有节点", "chain-exit-list")
    };
    body.push_child(
        split_row(0.0)
            .child(styled_text(title, sans(13.0, 500.0), p.ink2))
            .child(SearchField::CHAINS.render(&s.chain_search, "搜索名称或协议", 200.0, p)),
    );
    let candidates = nodes
        .values()
        .filter(|node| selectable(node) && (hit(&node.name) || hit(&node.proxy_type)));
    let mut list = col().padding(8.0).gap(4.0);
    let mut found = false;
    for node in candidates {
        found = true;
        let name = node.name.clone();
        let selected = edit.front.as_ref() == Some(&name);
        let mut item = full_row(12.0)
            .key(format!("chain-pick-{name}"))
            .h(40.0)
            .px(12.0)
            .radius(8.0)
            .hover(p.row_hover)
            .cursor(Cursor::Pointer)
            .children([
                if node.is_group() {
                    icon(&icons::PROXIES, 18.0).color(p.accent_text)
                } else {
                    country_badge_box(country_badge(&name), selected, false, p)
                },
                p.title(&name).flexible().truncate(),
                p.mono_detail(&node.proxy_type),
            ])
            .on_press(move |st: &mut UiState| {
                if let Some(edit) = &mut st.chain_editor {
                    if edit.exit.is_some() {
                        edit.front = Some(name.clone());
                    } else {
                        edit.exit = Some(name.clone());
                        st.chain_search.clear();
                    }
                }
            });
        if selected {
            item = item
                .fill(p.nav_active)
                .child(icon(&icons::CHECK, 14.0).color(p.accent_text));
        }
        list.push_child(item);
    }
    if !found {
        list.push_child(styled_text("没有符合条件的节点", sans(13.0, 400.0), p.ink2).padding(16.0));
    }
    table::page(16.0).key("chain-editor").children([
        header,
        body,
        table::scroll_column(list_key).child(list.in_card(p).w_full()),
    ])
}
