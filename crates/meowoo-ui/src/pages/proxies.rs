//! Proxies page: strategy group sidebar + node cards grid + empty onboarding + filtered no-match.

#[cfg(test)]
use std::cell::Cell;

use crate::layout::{
    ElementExt, dot, flex_col, full_row, inline_row, row_strip, split_row, stack, styled_text,
};
use meowoo_model::api::DelayStatus;
use meowoo_model::format::{classify_region, country_badge, format_relative_time};
use meowoo_model::{
    MultiplierSource, NodeMultiplier, OutboundMode, Page, ProxyNode, ProxySort, RegionFilter,
    StatsUsageConfig, UiCommand, resolve_node_multiplier,
};
use rune::{Anim, Drag, El, Phase, Shadow, Tx, col, el, icon, memo, row, text};

#[cfg(test)]
thread_local! {
    static PROXY_GRID_BUILDS: Cell<usize> = const { Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_proxy_grid_build_count() {
    PROXY_GRID_BUILDS.with(|c| c.set(0));
}

#[cfg(test)]
pub(crate) fn proxy_grid_build_count() -> usize {
    PROXY_GRID_BUILDS.with(Cell::get)
}

use crate::icons;
use crate::state::{GroupDrag, UiState};
use crate::theme::{Palette, R_LG, motion, sans};
use crate::widgets::ButtonStyle::{Ghost, Primary, Tonal};
use crate::widgets::{SearchField, chip, country_badge_box, latency_meter, shimmer_bar, tag};

const GROUP_ROW_GAP: f32 = 2.0;

#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
pub(crate) enum NodeFilter {
    #[default]
    All,
    Favorites,
    Recent,
    LowMultiplier,
}

impl NodeFilter {
    fn label(self) -> &'static str {
        match self {
            Self::All => "全部",
            Self::Favorites => "收藏",
            Self::Recent => "最近使用",
            Self::LowMultiplier => "低倍率 <1x",
        }
    }
}

impl UiState {
    fn drag_group(&mut self, index: usize, group_count: usize, d: &Drag, tx: &mut Tx) {
        let proxy = &mut self.proxy;
        match d.phase {
            Phase::Down => {
                proxy.drop_swallows_press = false;
                proxy.drag = Some(GroupDrag::press(index));
            }
            Phase::Move => {
                if let Some(drag) = proxy.drag.as_mut() {
                    tx.animated();
                    drag.follow(group_count, d.dy, d.h, GROUP_ROW_GAP);
                }
            }
            Phase::Up => {
                let drop = proxy
                    .drag
                    .take()
                    .filter(|drag| drag.dragging && !d.cancelled());
                // Rune queues this release's `on_press` only when it lands inside
                // the row, so only then is there a press to swallow.
                let inside = (0.0..=d.w).contains(&d.x) && (0.0..=d.h).contains(&d.y);
                proxy.drop_swallows_press = drop.is_some() && inside;
                if let Some(drag) = drop {
                    self.move_proxy_group(drag.from, drag.to);
                }
            }
        }
    }

    pub(crate) fn clear_proxy_filters(&mut self) {
        self.proxy.node_filter = NodeFilter::All;
        self.proxy.region = RegionFilter::All;
        self.proxy.search.clear();
    }

    pub fn go_to_proxy_group(&mut self, group: Option<String>) {
        self.go(Page::Proxies);
        self.proxy.focus_group = true;
        self.clear_proxy_filters();
        self.proxy.selected_group = group
            .filter(|name| self.app.proxy_page_group(name).is_some())
            .or_else(|| self.app.default_proxy_group().map(|g| g.name.clone()));
    }

    pub fn go_to_low_multiplier_nodes(&mut self) {
        let app = &self.app;
        let cfg = crate::state::usage_config(&app.settings, app.settings.active_rule_scope_key());
        let nodes = &app.proxies.proxies;
        let eligible = |group: &&ProxyNode| {
            group.is_selectable()
                && group.all.iter().flatten().any(|name| {
                    nodes.get(name).is_some_and(ProxyNode::is_leaf_node)
                        && multiplier(name, &cfg).is_some_and(|m| m < NodeMultiplier::ONE)
                })
        };
        let target = app
            .default_proxy_group()
            .filter(eligible)
            .or_else(|| app.ordered_groups().into_iter().find(eligible))
            .map(|group| group.name.clone());
        self.go_to_proxy_group(target);
        self.proxy.node_filter = NodeFilter::LowMultiplier;
    }
}

fn multiplier(name: &str, cfg: &StatsUsageConfig) -> Option<NodeMultiplier> {
    let (value, source) = resolve_node_multiplier(name, cfg);
    matches!(
        source,
        MultiplierSource::ManualOverride | MultiplierSource::AutoParsed
    )
    .then_some(value)
}

#[derive(Hash)]
struct Member<'a> {
    name: &'a str,
    kind: &'a str,
    leaf: bool,
    favorite: bool,
    multiplier: Option<NodeMultiplier>,
    delay: DelayStatus,
    last_success: Option<&'a str>,
}

fn filtered_members<'a>(s: &'a UiState, group: Option<&'a ProxyNode>) -> Vec<Member<'a>> {
    let settings = &s.app.settings;
    let cfg = crate::state::usage_config(settings, settings.active_rule_scope_key());
    let hit = crate::search_for(s.proxy.search.text.trim());
    let recent = settings.recent_nodes();
    let favorites = settings.favorite_nodes();
    let mut members: Vec<_> = group
        .into_iter()
        .flat_map(|g| g.all.iter().flatten())
        .filter_map(|name| {
            let info = s.app.proxies.proxies.get(name);
            let leaf = info.is_some_and(ProxyNode::is_leaf_node);
            let kind = info.map_or("未知", |n| n.proxy_type.as_str());
            if let RegionFilter::Region(region) = s.proxy.region
                && (!leaf || classify_region(name) != region)
            {
                return None;
            }
            if !hit(name) && !hit(kind) {
                return None;
            }
            let favorite = leaf && favorites.contains(name);
            match s.proxy.node_filter {
                NodeFilter::Favorites if !favorite => return None,
                NodeFilter::Recent if !leaf || !recent.contains(name) => return None,
                _ => {}
            }
            let multiplier = if leaf { multiplier(name, &cfg) } else { None };
            if s.proxy.node_filter == NodeFilter::LowMultiplier
                && multiplier.is_none_or(|m| m >= NodeMultiplier::ONE)
            {
                return None;
            }
            Some(Member {
                name,
                kind,
                leaf,
                favorite,
                multiplier,
                delay: info.map_or(DelayStatus::Untested, |n| n.delay_status(false)),
                last_success: info.and_then(ProxyNode::last_success_time),
            })
        })
        .collect();
    if s.proxy.sort == ProxySort::DelayAsc {
        members.sort_by_key(|m| match m.delay {
            DelayStatus::Success(ms) => u32::from(ms),
            _ => u32::MAX,
        });
    } else if s.proxy.node_filter == NodeFilter::Recent {
        members.sort_by_key(|m| recent.iter().position(|name| name == m.name));
    }
    members
}

fn expandable_name(label: El, expanded: bool) -> El {
    let label = label.min_w(0.0);
    if expanded {
        label.wrap_anywhere().shrink()
    } else {
        label.truncate_middle()
    }
}

fn group_sidebar(
    s: &UiState,
    p: &Palette,
    groups: Vec<&ProxyNode>,
    active_group_name: &str,
    group_width: f32,
) -> El {
    let group_count = groups.len();
    let global = s.app.global_proxy_group();
    let pinned = usize::from(global.is_some());
    let group_drag = s.proxy.drag.filter(|d| d.dragging);

    let group_rows = global
        .into_iter()
        .chain(groups)
        .enumerate()
        .map(|(position, g)| {
            let index = position.checked_sub(pinned);
            let selected = g.name == active_group_name;
            let name = g.name.clone();
            let (grp_icon, kind) = match g.proxy_type.as_str() {
                _ if index.is_none() => (&icons::PROXIES, "全局出口"),
                kind @ "URLTest" => (&icons::BOLT, kind),
                kind @ "Fallback" => (&icons::SHIELD, kind),
                kind => (&icons::ARROW_RIGHT, kind),
            };
            let current_member = g.now.as_deref().unwrap_or("—");

            let mut item = full_row(10.0)
                .key(format!("grp-{}", g.name))
                .insets(10.0, 9.0)
                .rounded(8.0)
                .pressable(0.98)
                .on_press(move |st: &mut UiState| {
                    if std::mem::take(&mut st.proxy.drop_swallows_press) {
                        return;
                    }
                    st.proxy.selected_group = Some(name.clone());
                    st.proxy.region = RegionFilter::All;
                })
                .children([
                    p.selection_icon(grp_icon, selected, 28.0, 14.0),
                    flex_col(2.0)
                        .child(p.title(&g.name).truncate())
                        .child(p.caption(current_member).truncate()),
                    styled_text(kind, sans(10.0, 400.0), p.ink3),
                ])
                .position_in_set(position + 1, group_count + pinned);
            if let Some(index) = index {
                item = item
                    .offset(0.0, group_drag.map_or(0.0, |d| d.shift(index)))
                    .on_drag(move |st: &mut UiState, d: &mut Drag, tx: &mut Tx| {
                        st.drag_group(index, group_count, d, tx)
                    });
            }

            let lifted = group_drag.is_some_and(|d| Some(d.from) == index);
            if lifted {
                item = item
                    .raise()
                    .offset_motion(Anim::INSTANT)
                    .box_shadow(Shadow {
                        x: 0.0,
                        y: 6.0,
                        blur: 18.0,
                        spread: 0.0,
                        color: p.shadow_color(if p.dark { 0.45 } else { 0.16 }),
                        inset: false,
                    });
            }

            if selected {
                item.fill(p.nav_active).border(1.0, p.line).child(
                    el().key("px-group-indicator")
                        .matched("px-group-active")
                        .size(2.5, 18.0)
                        .radius(1.25)
                        .fill(p.accent_fill)
                        .absolute(0.0, 15.0)
                        .motion(motion::INDICATOR)
                        .a11y_hidden(),
                )
            } else if lifted {
                item.fill(p.card_hover).border(1.0, p.line)
            } else {
                item.hover(p.nav_hover)
            }
        });

    let mut groups_card = col().padding(8.0).gap(GROUP_ROW_GAP);
    if let Some(sub) = s.app.active_subscription() {
        groups_card.push_child(
            stack(3.0)
                .key("px-subscription")
                .min_w(0.0)
                .insets(10.0, 6.0)
                .children([
                    p.caption("使用中"),
                    expandable_name(
                        p.title(s.app.settings.subscription_label(sub))
                            .full_width("px-active-subscription"),
                        s.proxy.names_expanded,
                    ),
                ]),
        );
    }
    let groups_card = groups_card
        .child(
            full_row(8.0).px(10.0).pt(8.0).pb(6.0).children([
                p.caption("策略组").grow(1.0),
                styled_text("拖动排序", sans(10.5, 400.0), p.ink3.alpha(0.75))
                    .key("px-groups-reorder-hint"),
                p.mono_caption((group_count + pinned).to_string()),
            ]),
        )
        .children(group_rows)
        .in_card(p)
        .key("px-groups-card")
        .w(group_width);

    if s.app.settings.active_subscription_id.is_some() {
        col().w(group_width).gap(12.0).children([
            groups_card,
            p.button("px-chains", Tonal, &icons::LINK, "链式代理", |st| {
                super::chains::open(st, None)
            })
            .w_full(),
        ])
    } else {
        groups_card
    }
}

fn toggle<T: PartialEq + Default>(current: &mut T, choice: T) {
    *current = if *current == choice {
        T::default()
    } else {
        choice
    };
}

fn group_filters(s: &UiState, p: &Palette, active_group: Option<&ProxyNode>, narrow: bool) -> El {
    let chips = active_group
        .map(|group| s.app.group_region_counts(group))
        .unwrap_or_default()
        .into_iter()
        .map(|(rf, count)| {
            let label = match rf {
                RegionFilter::All => "全部",
                RegionFilter::Region(code) => code.label(),
            };
            chip(
                format!("region-{label}"),
                label,
                Some(count),
                s.proxy.region == rf,
                p,
                move |st| st.proxy.region = rf,
            )
        });

    let filters = [
        ("px-favorites", NodeFilter::Favorites),
        ("px-recent", NodeFilter::Recent),
        ("px-low-multiplier", NodeFilter::LowMultiplier),
    ]
    .into_iter()
    .map(|(key, filter)| {
        let active = s.proxy.node_filter == filter;
        chip(key, filter.label(), None, active, p, move |st| {
            toggle(&mut st.proxy.node_filter, filter)
        })
    });
    stack(8.0).children([
        row_strip(6.0).flex_wrap().children(chips),
        split_row(10.0).flex_wrap().children([
            row().flexible().flex_wrap().gap(6.0).children(filters),
            SearchField::PROXIES.render(
                &s.proxy.search,
                "搜索节点",
                if narrow { 176.0 } else { 200.0 },
                p,
            ),
        ]),
    ])
}

#[derive(Clone, Copy, Hash)]
struct GroupSelection<'a> {
    name: &'a str,
    current: &'a str,
    testing: bool,
}

fn group_header(
    s: &UiState,
    p: &Palette,
    active_group: Option<&ProxyNode>,
    selection: GroupSelection<'_>,
    members: &[Member<'_>],
) -> El {
    let visible_members = members.len();
    let visible_nodes = members.iter().filter(|member| member.leaf).count();
    let is_primary = || {
        s.app
            .primary_chain()
            .iter()
            .any(|name| name == selection.name)
    };
    let scope = match s.app.mode {
        OutboundMode::Global if selection.name == "GLOBAL" => "全局出口",
        OutboundMode::Global => "分组策略",
        OutboundMode::Direct => "直连模式",
        OutboundMode::Rule if is_primary() => "主策略",
        OutboundMode::Rule => "仅此服务",
    };
    let kind_label = match active_group.map(|g| g.proxy_type.as_str()) {
        Some("URLTest") => "延迟最低",
        Some("Fallback") => "故障转移",
        _ => "手动选择",
    };
    let core_running = s.app.core_status.is_running();

    let expanded = s.proxy.names_expanded;
    let expand_label = if expanded {
        "收起名称"
    } else {
        "展开名称"
    };
    let sort = p.button(
        "px-sort",
        Ghost(s.proxy.sort == ProxySort::DelayAsc),
        &icons::SORT,
        "按延迟排序",
        |st| toggle(&mut st.proxy.sort, ProxySort::DelayAsc),
    );
    let test = p.delay_button(
        "px-test",
        Primary,
        "测速",
        selection.testing,
        !core_running,
        s.test_proxy_action(selection.name),
    );

    row_strip(8.0)
        .key("px-group-header")
        .min_w(0.0)
        .items_start()
        .px(4.0)
        .children([
            flex_col(6.0).children([
                expandable_name(
                    styled_text(selection.name, sans(24.0, 600.0).lh(29.0), p.ink)
                        .full_width("px-group-title"),
                    expanded,
                ),
                full_row(6.0).flex_wrap().children([
                    tag(scope, p),
                    tag(kind_label, p),
                    p.note(format!("{visible_members} 个选项 · {visible_nodes} 个节点"))
                        .key("px-member-count"),
                ]),
                row_strip(6.0).items_start().children([
                    p.note("当前使用"),
                    expandable_name(
                        p.label(selection.current)
                            .key("px-current-member")
                            .grow(1.0),
                        expanded,
                    ),
                ]),
            ]),
            col().gap(6.0).items_end().children([
                inline_row(8.0).child(sort).child(test),
                p.ghost("px-expand-names", expand_label, expanded, |st| {
                    st.proxy.names_expanded = !st.proxy.names_expanded
                }),
            ]),
        ])
}

pub fn view(
    s: &UiState,
    p: &Palette,
    content_w: f32,
    content_h: f32,
    leaf_count: usize,
    groups: Vec<&ProxyNode>,
) -> El {
    let narrow = content_w < 860.0;
    if leaf_count == 0 {
        return empty_state_view(s, p, content_w, content_h, narrow);
    }

    if let Some(editor) = &s.chain_editor {
        return super::chains::editor(s, editor, p);
    }
    let active_group = s.proxy.group(&s.app);
    let name = active_group.map_or("暂无策略组", |g| g.name.as_str());
    let selection = GroupSelection {
        name,
        current: active_group.and_then(|g| g.now.as_deref()).unwrap_or("—"),
        testing: s.app.testing_group.as_deref() == Some(name),
    };
    let sidebar = group_sidebar(s, p, groups, name, sidebar_width(narrow));
    let members = filtered_members(s, active_group);
    let head = group_header(s, p, active_group, selection, &members);
    let tools = group_filters(s, p, active_group, narrow);

    let cols = if content_w < 960.0 { 2 } else { 3 };
    let grid_ver = (
        selection,
        cols,
        (
            s.proxy.region,
            s.proxy.search.text.trim(),
            s.proxy.sort,
            s.proxy.node_filter,
            s.proxy.names_expanded,
        ),
        s.app.uptime_secs / 60,
        (p.dark, p.translucent, p.appearance_matched),
        &members,
    );
    let node_grid = memo(s.proxy_selection_key("px-node-grid"), grid_ver, || {
        #[cfg(test)]
        PROXY_GRID_BUILDS.with(|c| c.set(c.get() + 1));
        if members.is_empty() {
            return stack(10.0).child(nodes_empty_box(s, p));
        }
        let cards = members
            .iter()
            .map(|member| node_card(s, selection, member, p));
        super::card_grid(cards, cols)
    });

    let right_panel = flex_col(16.0)
        .child(head)
        .child(tools)
        .children(selection.testing.then(|| shimmer_bar("px-test-shimmer", p)))
        .child(node_grid);

    let panels = row_strip(16.0)
        .items_start()
        .child(sidebar)
        .child(right_panel);
    if let Some(success) = super::subscription_import::success(s, p) {
        stack(14.0).child(success).child(panels)
    } else {
        panels
    }
}

fn sidebar_width(narrow: bool) -> f32 {
    if narrow { 196.0 } else { 248.0 }
}

fn empty_state_view(s: &UiState, p: &Palette, content_w: f32, content_h: f32, narrow: bool) -> El {
    let inner_w = (content_w - 48.0).max(320.0);
    let inner_h = (content_h - 48.0).max(500.0);
    let cols = if narrow { 2 } else { 3 };
    let rows = 6usize;

    let outline = |radius| {
        el().h_full()
            .radius(radius)
            .border(1.0, p.dashed_line)
            .border_dash(4.0, 3.0)
    };
    let ghost_rows = (0..rows).map(|_| {
        row_strip(10.0)
            .grow(1.0)
            .min_h(0.0)
            .children((0..cols).map(|_| outline(12.0).flexible()))
    });
    let ghost_layer = row()
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .gap(16.0)
        .child(outline(R_LG).w(sidebar_width(narrow)))
        .child(flex_col(10.0).h_full().children(ghost_rows));

    // Radial fade matching CSS `radial-gradient(60% 55% at 50% 48%, transparent 0 45%, #000 85%)`
    // composited over solid `p.win` so center copy sits on a calm surface.
    let radial_scrim = el()
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .radial_gradient(
            [0.5, 0.48],
            [inner_w * 0.60, inner_h * 0.55],
            [
                (0.0, p.win),
                (0.45, p.win),
                (0.85, p.win.alpha(0.0)),
                (1.0, p.win.alpha(0.0)),
            ],
        );

    let hero_icon = el()
        .size(56.0, 56.0)
        .framed(16.0, p.accent_soft, p.accent_line)
        .box_shadow(Shadow {
            x: 0.0,
            y: 10.0,
            blur: 30.0,
            spread: -12.0,
            color: p.accent_fill.alpha(if p.dark { 0.30 } else { 0.45 }),
            inset: false,
        })
        .center()
        .child(icon(&icons::PROXIES_LG, 26.0).color(p.accent));

    let mut body = col().w(556.0_f32.min(inner_w)).items_center().gap(14.0);
    if let Some(success) = super::subscription_import::success(s, p) {
        body.push_child(success);
    } else {
        let hint = if s.app.settings.subscriptions.is_empty() {
            "粘贴订阅或节点分享链接，也可以选择或拖入 Clash / mihomo 配置文件。".to_owned()
        } else {
            format!(
                "正在使用「{}」 · 可在设置中启用其他订阅，或在这里导入。",
                super::subscription_import::current_name(s)
            )
        };
        body.extend_children([
            hero_icon,
            styled_text("还没有节点", sans(26.0, 600.0).lh(34.0), p.ink),
            text(hint)
                .max_w(500.0)
                .max_lines(2)
                .font(sans(13.0, 400.0).lh(20.0))
                .color(p.ink2),
            super::subscription_import::form(s, p, true),
        ]);
        if !s.app.settings.subscriptions.is_empty() {
            body.push_child(p.tonal("pe-manage", "管理订阅", |st| {
                st.go(meowoo_model::Page::Settings)
            }));
        }
    }
    let foreground = el().w_full().h_full().center().child(body);

    el().full_width("px-empty")
        .h(inner_h)
        .children([ghost_layer, radial_scrim, foreground])
}

fn nodes_empty_box(s: &UiState, p: &Palette) -> El {
    let search = s.proxy.search.text.trim();
    let quoted = (!search.is_empty()).then(|| format!("「{search}」"));
    let parts = [
        (s.proxy.node_filter != NodeFilter::All).then(|| s.proxy.node_filter.label()),
        match s.proxy.region {
            RegionFilter::All => None,
            RegionFilter::Region(code) => Some(code.label()),
        },
        quoted.as_deref(),
    ];
    let content = if parts.iter().all(Option::is_none) {
        col().items_center().child(p.note("该策略组暂无节点"))
    } else {
        col().items_center().gap(12.0).children([
            super::table::no_match(parts.into_iter().flatten(), "节点", 12.0, p),
            p.tonal("px-clear-filter", "清除筛选", UiState::clear_proxy_filters),
        ])
    };

    el().full_width("px-nodes-empty")
        .py(56.0)
        .radius(12.0)
        .border(1.0, p.dashed_line)
        .border_dash(4.0, 3.0)
        .center()
        .child(content)
}

fn node_card(s: &UiState, group: GroupSelection<'_>, member: &Member<'_>, p: &Palette) -> El {
    let group_name = group.name;
    let node_name = member.name;
    let selected = group.current == node_name;
    let mut top = full_row(6.0).children([
        if member.leaf {
            country_badge_box(country_badge(node_name), selected, false, p)
        } else {
            icon(&icons::ARROW_RIGHT, 16.0).color(p.ink2)
        },
        expandable_name(p.title(node_name).grow(1.0), s.proxy.names_expanded),
    ]);
    if selected {
        top.push_child(
            dot(16.0, p.accent_fill)
                .key(format!("px-check-badge-{group_name}"))
                .matched(format!("px-check-{group_name}"))
                .center()
                .motion(motion::INDICATOR)
                .child(icon(&icons::CHECK, 10.0).color(p.accent_ink)),
        );
    }

    if member.leaf {
        let name = node_name.to_owned();
        let (action, star, ink) = if member.favorite {
            ("取消收藏", "★", p.accent_text)
        } else {
            ("收藏", "☆", p.ink2)
        };
        top.push_child(
            p.icon_button(
                format!("px-favorite-{node_name}"),
                format!("{action} {node_name}"),
                24.0,
            )
            .on_press(move |st: &mut UiState| {
                st.send_action(UiCommand::ToggleFavoriteNode {
                    subscription_id: st.app.settings.active_subscription_id.clone(),
                    node: name.clone(),
                })
            })
            .child(styled_text(star, sans(17.0, 500.0), ink)),
        );
    }

    let mut bottom = full_row(6.0).child(p.small_detail(member.kind).flexible().truncate());
    if member.leaf || member.delay != DelayStatus::Untested {
        let status = if group.testing {
            DelayStatus::Testing
        } else {
            member.delay
        };
        bottom.push_child(latency_meter(status, p));
    }

    let mut tile = flex_col(7.0)
        .key(format!("node-{group_name}-{node_name}"))
        .px(12.0)
        .pt(10.0)
        .pb(12.0)
        .rounded(12.0)
        .pressable(0.98)
        .on_press(s.select_proxy_action(group_name, node_name.to_owned()))
        .child(top)
        .child(bottom);

    if member.leaf {
        let mut meta = full_row(6.0).flex_wrap().children([
            tag(classify_region(node_name).label(), p),
            tag(
                member
                    .multiplier
                    .map_or_else(|| "倍率 —".to_owned(), |m| format!("倍率 {m}")),
                p,
            ),
        ]);
        if let Some(time) = member.last_success {
            let ago = format_relative_time(time, crate::state::unix_now() as i64);
            if ago != "—" {
                meta.push_child(p.fine_print(format!("最近成功 {ago}")).truncate_to_fit());
            }
        }
        tile.push_child(meta);
    }

    if selected {
        tile.gradient(p.accent_soft, p.accent_soft.alpha(p.accent_soft.a * 0.35))
            .border(1.0, p.accent_line)
    } else {
        tile.gradient(p.card_top, p.card_bot)
            .border(1.0, p.line)
            .hover(p.card_hover)
    }
}
