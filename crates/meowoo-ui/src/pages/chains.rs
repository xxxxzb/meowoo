//! Quiet dashboard: path first, policy and measurements second. Use the card palette,
//! 16/12/8 spacing and accent_text for the exit. The primary action probes the chain.

use meowoo_model::{OutboundMode, Page, ProxyNode, UiCommand, format::country_badge};
use rune::{Cursor, El, col, el, icon, row, text};

use crate::icons;
use crate::state::UiState;
use crate::theme::{Palette, mono, sans};
use crate::widgets::{
    button_ghost, button_primary, button_tonal_busy, card, contains_ascii_case_insensitive,
    country_badge_box, search_box, tag,
};

fn link(p: &Palette, extra: usize) -> El {
    let line = || el().grow(1.0).h(1.0).fill(p.accent_line);
    let mut arrow = row().min_w(28.0).grow(0.25).items_center().child(line());
    if extra > 0 {
        arrow = arrow
            .child(
                text(format!("+{extra}"))
                    .font(mono(11.0, 500.0))
                    .color(p.accent_text)
                    .px(4.0),
            )
            .child(line());
    }
    arrow.child(icon(&icons::CHEVRON_RIGHT, 14.0).color(p.accent_text))
}

fn station(key: &str, symbol: El, name: &str, caption: &str, p: &Palette) -> El {
    row()
        .key(key)
        .gap(10.0)
        .items_center()
        .min_w(0.0)
        .child(symbol)
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(3.0)
                .child(
                    text(name)
                        .font(sans(15.0, 600.0))
                        .color(p.ink)
                        .truncate()
                        .min_w(0.0),
                )
                .child(
                    text(caption)
                        .font(sans(11.5, 400.0))
                        .color(p.ink2)
                        .truncate()
                        .min_w(0.0),
                ),
        )
}

pub(super) fn overview(s: &UiState, p: &Palette) -> Option<El> {
    let app = &s.app;
    let targets: Vec<_> = app.chain_targets().collect();
    if targets.is_empty() {
        return None;
    }
    let active = targets
        .iter()
        .position(|node| Some(&node.name) == s.chain_target.as_ref())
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
    let matches = || {
        app.connections
            .connections
            .iter()
            .filter(|c| c.chains.first() == Some(&target.name))
    };
    let count = matches().count();
    let live = app.core_is_serving() && app.mode != OutboundMode::Direct && !app.conn_paused;
    let destination = matches().next().filter(|_| live).map(|c| {
        let name = c.metadata.display_host();
        if matches().all(|other| other.metadata.display_host() == name) {
            name
        } else {
            "多个目标"
        }
    });
    let context = if !app.core_is_serving() {
        "内核未运行".into()
    } else if app.mode == OutboundMode::Direct {
        "直连模式".into()
    } else if app.conn_paused {
        "连接列表已暂停".into()
    } else if count == 0 {
        "暂无连接".into()
    } else {
        let policy = matches()
            .next()
            .and_then(|c| c.chains.last())
            .filter(|g| *g != &target.name && matches().all(|c| c.chains.last() == Some(*g)));
        policy.map_or_else(
            || format!("出口有 {count} 条连接"),
            |g| format!("{g} · {count} 条连接"),
        )
    };

    let mut head = row()
        .w_full()
        .items_center()
        .gap(8.0)
        .child(text("链式代理").font(sans(13.0, 600.0)).color(p.ink))
        .child(tag("配置路径", p))
        .child(
            text(context)
                .grow(1.0)
                .font(sans(12.0, 400.0))
                .color(p.ink2)
                .min_w(0.0)
                .truncate(),
        );
    if targets.len() > 1 {
        let next = targets[(active + 1) % targets.len()].name.clone();
        head = head.child(button_ghost(
            "ov-chain-next",
            Some(&icons::ARROW_RIGHT),
            &format!("下一条  {}/{}", active + 1, targets.len()),
            false,
            false,
            p,
            move |st| {
                st.chain_target = Some(next.clone());
            },
        ));
    }
    let testing = app.testing_group.as_ref() == Some(&target.name);
    if app.core_is_serving() {
        let exit = target.name.clone();
        let subscription_id = app.settings.active_subscription_id.clone();
        head = head.child(button_tonal_busy(
            "ov-chain-test",
            if testing {
                &icons::REFRESH
            } else {
                &icons::BOLT
            },
            if testing { "测速中" } else { "链路测速" },
            testing,
            p,
            move |st| {
                st.dispatch(UiCommand::TestChainDelay {
                    subscription_id: subscription_id.clone(),
                    exit: exit.clone(),
                });
            },
        ));
    }
    let pinned = target.name.clone();
    head = head.child(button_ghost(
        "ov-chain-details",
        Some(if s.chain_expanded {
            &icons::CHEVRON_DOWN
        } else {
            &icons::CHEVRON_RIGHT
        }),
        if s.chain_expanded { "收起" } else { "详情" },
        false,
        false,
        p,
        move |st| {
            st.chain_target = Some(pinned.clone());
            st.chain_expanded = !st.chain_expanded;
        },
    ));

    let mut panel = card(p)
        .key("ov-chain-card")
        .w_full()
        .px(18.0)
        .py(16.0)
        .gap(16.0)
        .ambient_glow(
            [0.88, 0.85],
            [250.0, 138.0],
            p.accent_fill.alpha(if p.dark { 0.11 } else { 0.065 }),
        )
        .child(head);
    let hops = path.as_deref().unwrap_or_default();
    if let [front, middle @ .., exit] = hops {
        let detail = |hop: &meowoo_model::proxy_chain::ChainHop<'_>, role: &str| {
            let source = if hop.node.is_group() {
                "动态选择"
            } else {
                hop.group.unwrap_or(&hop.node.proxy_type)
            };
            format!("{role} · {source}")
        };
        let local_icon = el()
            .size(36.0, 32.0)
            .radius(8.0)
            .fill(p.tag_bg)
            .center()
            .child(icon(&icons::COMPUTER, 20.0).color(p.ink2));
        let mut lane = row()
            .key("ov-chain-path")
            .w_full()
            .items_center()
            .gap(8.0)
            .pb(4.0)
            .child(station("ov-chain-local", local_icon, "本机", "起点", p).w(78.0))
            .child(link(p, 0))
            .child(
                station(
                    "ov-chain-front",
                    country_badge_box(country_badge(&front.node.name), false, true, p),
                    &front.node.name,
                    &detail(front, "前置"),
                    p,
                )
                .min_w(130.0)
                .grow(1.0),
            )
            .child(link(p, middle.len()))
            .child(
                station(
                    "ov-chain-exit",
                    country_badge_box(country_badge(&exit.node.name), true, true, p),
                    &exit.node.name,
                    &detail(exit, "出口"),
                    p,
                )
                .min_w(130.0)
                .grow(1.0),
            );
        if let Some(host) = destination {
            let globe = el()
                .size(30.0, 30.0)
                .radius(15.0)
                .center()
                .fill(p.good_soft)
                .child(icon(&icons::PROXIES, 19.0).color(p.good_ink));
            lane = lane.child(link(p, 0)).child(
                station("ov-chain-destination", globe, host, "连接目标", p)
                    .min_w(142.0)
                    .grow(1.0),
            );
        }
        panel = panel.child(lane);
    } else {
        let status = if path.is_none() {
            "路径信息不完整，请检查前置代理"
        } else {
            "前置代理当前为直连或已跳过"
        };
        panel = panel.child(
            text(format!("{} · {status}", target.name))
                .font(sans(13.0, 500.0))
                .color(p.warn_ink)
                .wrap(),
        );
    }
    if s.chain_expanded {
        let mut lines = col()
            .key("ov-chain-full")
            .w_full()
            .gap(10.0)
            .pt(12.0)
            .border_sides([1.0, 0.0, 0.0, 0.0], p.line);
        let mut actions = row().w_full().items_center().gap(12.0).child(
            text(format!(
                "{} · 按配置和策略组当前选择推算，实际中转可能变化。",
                target.name
            ))
            .font(sans(12.0, 400.0))
            .color(p.ink2)
            .grow(1.0)
            .min_w(0.0)
            .wrap(),
        );
        if !target.is_group() && app.settings.active_subscription_id.is_some() {
            let name = target.name.clone();
            actions = actions.child(button_ghost(
                "ov-chain-edit",
                None,
                "调整前置代理",
                true,
                false,
                p,
                move |st| open(st, Some(name.clone())),
            ));
        }
        for (index, hop) in hops.iter().enumerate() {
            let source = hop.group.map_or_else(String::new, |g| format!(" · {g}"));
            lines = lines.child(
                row()
                    .w_full()
                    .gap(12.0)
                    .child(
                        text(format!("{:02}", index + 1))
                            .font(mono(12.0, 500.0))
                            .color(p.accent_text),
                    )
                    .child(
                        text(format!(
                            "{} · {}{source}",
                            hop.node.name, hop.node.proxy_type
                        ))
                        .font(sans(12.5, 500.0))
                        .color(p.ink)
                        .min_w(0.0)
                        .grow(1.0)
                        .wrap(),
                    ),
            );
        }
        if destination.is_some() {
            let hosts: std::collections::BTreeSet<_> =
                matches().map(|c| c.metadata.display_host()).collect();
            let mut summary = hosts.iter().copied().take(5).collect::<Vec<_>>().join("、");
            if hosts.len() > 5 {
                summary.push_str(&format!(" 等 {} 个目标", hosts.len()));
            }
            lines = lines.child(
                text(format!("连接目标 · {summary}"))
                    .font(sans(12.5, 500.0))
                    .color(p.ink)
                    .wrap(),
            );
        }
        panel = panel.child(lines.child(actions));
    }
    Some(panel.into_el())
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
    let mut header = row()
        .w_full()
        .items_center()
        .gap(10.0)
        .child(button_ghost(
            "chain-close",
            Some(&icons::CLOSE),
            "返回代理",
            false,
            false,
            p,
            |st| st.chain_editor = None,
        ))
        .child(
            text("链式代理")
                .font(sans(18.0, 600.0))
                .color(p.ink)
                .grow(1.0),
        );
    if app.settings.active_subscription_id.as_ref() != Some(&edit.subscription_id) {
        return col()
            .gap(16.0)
            .child(header)
            .child(text("订阅已切换，请返回代理重新选择。").color(p.warn_ink));
    }
    let exit = edit.exit.as_deref();
    let blocked = exit
        .map(|name| app.proxies.blocked_fronts(name, &app.proxy_dialers))
        .unwrap_or_default();
    let selectable =
        |n: &ProxyNode| n.is_chain_candidate(exit.is_some()) && !blocked.contains(n.name.as_str());
    let query = s.chain_search.text.trim();
    let mut body = col().w_full().gap(16.0);
    if let Some(name) = exit {
        header = header.child(button_ghost(
            "chain-change-exit",
            None,
            "更换出口",
            false,
            false,
            p,
            |st| open(st, None),
        ));
        if app
            .settings
            .dialer_overrides
            .get(&edit.subscription_id)
            .is_some_and(|map| map.contains_key(name))
        {
            header = header.child(button_ghost(
                "chain-restore",
                None,
                "恢复订阅配置",
                false,
                false,
                p,
                |st| apply(st, true),
            ));
        }
        if app
            .proxies
            .proxies
            .get(name)
            .is_some_and(|node| node.is_chain_candidate(false))
            && edit
                .front
                .as_ref()
                .and_then(|n| app.proxies.proxies.get(n))
                .is_some_and(selectable)
        {
            header = header.child(button_primary(
                "chain-save",
                Some(&icons::CHECK),
                "应用前置代理",
                p,
                |st| apply(st, false),
            ));
        }
        let front = edit
            .front
            .as_ref()
            .or_else(|| app.proxy_dialers.get(name))
            .map_or("未设置", String::as_str);
        body = body.child(
            card(p)
                .w_full()
                .padding(16.0)
                .gap(8.0)
                .child(
                    text(format!("本机   →   {front}   →   {name}"))
                        .font(sans(16.0, 600.0))
                        .color(p.ink)
                        .wrap(),
                )
                .child(
                    text("仅对当前订阅生效。所有使用此出口的规则都会经过前置代理。")
                        .font(sans(12.0, 400.0))
                        .color(p.ink2)
                        .wrap(),
                )
                .into_el(),
        );
    }
    let title = if exit.is_some() {
        "选择前置节点或策略组 · 已排除循环路径"
    } else {
        "选择出口节点 · 可通过 YAML 导入自有节点"
    };
    body = body.child(
        row()
            .w_full()
            .items_center()
            .justify_between()
            .child(text(title).font(sans(13.0, 500.0)).color(p.ink2))
            .child(search_box(
                "chain-search",
                &s.chain_search,
                "搜索名称或协议",
                200.0,
                p,
                |st| &mut st.chain_search,
                |_, _| {},
            )),
    );
    let candidates = app.proxies.proxies.values().filter(|node| {
        selectable(node)
            && (query.is_empty()
                || contains_ascii_case_insensitive(&node.name, query)
                || contains_ascii_case_insensitive(&node.proxy_type, query))
    });
    let mut list = card(p).w_full().padding(8.0).gap(4.0);
    let mut found = false;
    for node in candidates {
        found = true;
        let name = node.name.clone();
        let selected = edit.front.as_ref() == Some(&name);
        let mut item = row()
            .key(format!("chain-pick-{name}"))
            .w_full()
            .h(40.0)
            .px(12.0)
            .items_center()
            .gap(12.0)
            .radius(8.0)
            .hover(p.row_hover)
            .cursor(Cursor::Pointer)
            .child(if node.is_group() {
                icon(&icons::PROXIES, 18.0).color(p.accent_text)
            } else {
                country_badge_box(country_badge(&name), selected, false, p)
            })
            .child(
                text(&name)
                    .font(sans(13.0, 500.0))
                    .color(p.ink)
                    .grow(1.0)
                    .min_w(0.0)
                    .truncate(),
            )
            .child(text(&node.proxy_type).font(mono(11.0, 400.0)).color(p.ink2))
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
        list = list.child(item);
    }
    if !found {
        list = list.child(
            text("没有符合条件的节点")
                .font(sans(13.0, 400.0))
                .color(p.ink2)
                .padding(16.0),
        );
    }
    col()
        .key("chain-editor")
        .w_full()
        .h_full()
        .min_h(0.0)
        .gap(16.0)
        .child(header)
        .child(body)
        .child(
            col()
                .key(if exit.is_some() {
                    "chain-front-list"
                } else {
                    "chain-exit-list"
                })
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(rune::ScrollSpec {
                    stick_bottom: false,
                })
                .child(list.into_el()),
        )
}
