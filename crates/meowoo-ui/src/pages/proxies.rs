//! Proxies page: strategy group sidebar + node cards grid + empty onboarding + filtered no-match.

#[cfg(test)]
use std::cell::Cell;
use std::hash::{Hash, Hasher};
use std::path::Path;

use meowoo_model::api::DelayStatus;
use meowoo_model::format::{
    classify_region, country_badge, format_relative_time, redact_subscription_url,
};
use meowoo_model::{
    MultiplierSource, NodeMultiplier, OutboundMode, PROXY_URI_SCHEMES, Page, ProxyNode, ProxySort,
    RegionFilter, StatsUsageConfig, ToastLevel, UiCommand, resolve_node_multiplier,
};
use rune::{
    Anim, Color, Cursor, Drag, El, FileDialogOptions, Icon, LoopSpec, Phase, Shadow, Span, Tx, col,
    el, icon, memo, row, text,
};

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
use crate::theme::{Palette, R_LG, R_MD, mono, motion, sans};
use crate::widgets::{
    button_ghost, button_primary_busy, button_tonal, card, chip, contains_ascii_case_insensitive,
    country_badge_box, latency_meter, search_box, shimmer_bar, tag, themed_text_input,
};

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
    pub(crate) fn clear_proxy_filters(&mut self) {
        self.node_filter = NodeFilter::All;
        self.app.proxy_region = RegionFilter::All;
        self.app.proxy_search.clear();
        self.proxy_search_edit.clear();
    }

    pub fn go_to_proxy_group(&mut self, group: Option<String>) {
        self.go(Page::Proxies);
        self.clear_proxy_filters();
        self.app.selected_group = group
            .filter(|name| self.app.proxy_page_group(name).is_some())
            .or_else(|| self.app.default_proxy_group().map(|g| g.name.clone()));
    }

    pub fn go_to_low_multiplier_nodes(&mut self) {
        let cfg = self
            .app
            .settings
            .usage_estimate_for(self.app.settings.active_subscription_id.as_deref());
        let target = self
            .app
            .default_proxy_group()
            .into_iter()
            .chain(self.app.ordered_groups())
            .find(|group| {
                group.is_selectable()
                    && group.all.iter().flatten().any(|name| {
                        self.app
                            .proxies
                            .proxies
                            .get(name)
                            .is_some_and(ProxyNode::is_leaf_node)
                            && multiplier(name, &cfg).is_some_and(|m| m < NodeMultiplier::ONE)
                    })
            })
            .map(|group| group.name.clone());
        self.go_to_proxy_group(target);
        self.node_filter = NodeFilter::LowMultiplier;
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
    let default_cfg = StatsUsageConfig::default();
    let cfg = settings
        .usage_estimates
        .get(settings.active_rule_scope_key())
        .unwrap_or(&default_cfg);
    let search = s.app.proxy_search.trim();
    let recent = settings.recent_nodes();
    let mut members: Vec<_> = group
        .into_iter()
        .flat_map(|g| g.all.iter().flatten())
        .filter_map(|name| {
            let info = s.app.proxies.proxies.get(name);
            let leaf = info.is_some_and(ProxyNode::is_leaf_node);
            let kind = info.map_or("未知", |n| n.proxy_type.as_str());
            if let RegionFilter::Region(region) = s.app.proxy_region
                && (!leaf || classify_region(name) != region)
            {
                return None;
            }
            if !search.is_empty()
                && !contains_ascii_case_insensitive(name, search)
                && !contains_ascii_case_insensitive(kind, search)
            {
                return None;
            }
            let favorite = leaf && settings.favorite_nodes().contains(name);
            let multiplier = if leaf { multiplier(name, cfg) } else { None };
            let matches = match s.node_filter {
                NodeFilter::All => true,
                NodeFilter::Favorites => favorite,
                NodeFilter::Recent => leaf && recent.contains(name),
                NodeFilter::LowMultiplier => multiplier.is_some_and(|m| m < NodeMultiplier::ONE),
            };
            matches.then(|| Member {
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
    if s.app.proxy_sort == ProxySort::DelayAsc {
        members.sort_by_key(|m| match m.delay {
            DelayStatus::Success(ms) => u32::from(ms),
            _ => u32::MAX,
        });
    } else if s.node_filter == NodeFilter::Recent {
        members.sort_by_key(|m| recent.iter().position(|name| name == m.name));
    }
    members
}

fn node_grid_version(
    s: &UiState,
    group_name: &str,
    current_now: &str,
    members: &[Member<'_>],
    testing: bool,
    cols: usize,
    p: &Palette,
) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    group_name.hash(&mut hasher);
    current_now.hash(&mut hasher);
    testing.hash(&mut hasher);
    cols.hash(&mut hasher);
    s.app.proxy_region.hash(&mut hasher);
    s.app.proxy_search.trim().hash(&mut hasher);
    s.app.proxy_sort.hash(&mut hasher);
    s.node_filter.hash(&mut hasher);
    s.proxy_names_expanded.hash(&mut hasher);
    (crate::state::unix_now() / 60).hash(&mut hasher);
    (p.dark, p.translucent, p.appearance_matched).hash(&mut hasher);
    members.hash(&mut hasher);
    hasher.finish()
}

fn expandable_name(label: El, expanded: bool) -> El {
    let label = label.min_w(0.0);
    if expanded {
        label.wrap_anywhere().shrink()
    } else {
        label.truncate()
    }
}

pub fn view(s: &UiState, p: &Palette, content_w: f32, content_h: f32) -> El {
    if s.app.proxies.leaf_node_count() == 0 {
        return empty_state_view(s, p, content_w, content_h);
    }

    if let Some(editor) = &s.chain_editor {
        return super::chains::editor(s, editor, p);
    }
    let narrow = content_w < 860.0;
    let groups = s.app.ordered_groups();
    let group_count = groups.len();
    let global = s.app.global_proxy_group();
    let pinned = usize::from(global.is_some());
    let group_drag = s.group_drag.filter(|d| d.dragging);
    let active_group = s.app.selected_proxy_group();
    let active_group_name = active_group.map_or("暂无策略组", |g| g.name.as_str());

    let group_rows: Vec<El> = global
        .into_iter()
        .chain(groups)
        .enumerate()
        .map(|(position, g)| {
            let index = position.checked_sub(pinned);
            let selected = g.name == active_group_name;
            let name_clone = g.name.clone();
            let grp_icon = match g.proxy_type.as_str() {
                _ if index.is_none() => &icons::PROXIES,
                "URLTest" => &icons::BOLT,
                "Fallback" => &icons::SHIELD,
                _ => &icons::ARROW_RIGHT,
            };
            let current_member = g.now.as_deref().unwrap_or("—");

            let mut item = row()
                .key(format!("grp-{}", g.name))
                .w_full()
                .px(10.0)
                .py(9.0)
                .radius(8.0)
                .continuous_corners()
                .items_center()
                .gap(10.0)
                .hover_motion(motion::HOVER_IN, motion::HOVER_OUT)
                .press_scale(0.98)
                .cursor(Cursor::Pointer)
                .on_press(move |st: &mut UiState| {
                    if std::mem::take(&mut st.group_drop_swallows_press) {
                        return;
                    }
                    st.app.selected_group = Some(name_clone.clone());
                    st.app.proxy_region = RegionFilter::All;
                })
                .child(
                    el().size(28.0, 28.0)
                        .radius(7.0)
                        .continuous_corners()
                        .fill(if selected { p.accent_soft } else { p.tag_bg })
                        .center()
                        .child(icon(grp_icon, 14.0).color(if selected {
                            p.accent
                        } else {
                            p.ink2
                        })),
                )
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(2.0)
                        .child(
                            text(&g.name)
                                .font(sans(13.0, 500.0))
                                .color(p.ink)
                                .truncate(),
                        )
                        .child(
                            text(current_member)
                                .font(sans(11.0, 400.0))
                                .color(p.ink3)
                                .truncate(),
                        ),
                )
                .child(
                    text(if index.is_none() {
                        "全局出口"
                    } else {
                        &g.proxy_type
                    })
                    .font(sans(10.0, 400.0))
                    .color(p.ink3),
                )
                .position_in_set(position + 1, group_count + pinned);
            if let Some(index) = index {
                item = item
                    .offset(0.0, group_drag.map_or(0.0, |d| d.shift(index)))
                    .on_drag(
                        move |st: &mut UiState, d: &mut Drag, tx: &mut Tx| match d.phase {
                            Phase::Down => {
                                st.group_drop_swallows_press = false;
                                st.group_drag = Some(GroupDrag::press(index));
                            }
                            Phase::Move => {
                                if let Some(drag) = st.group_drag.as_mut() {
                                    tx.animated();
                                    drag.follow(group_count, d.dy, d.h, GROUP_ROW_GAP);
                                }
                            }
                            Phase::Up => {
                                let drop = st.group_drag.take().filter(|drag| drag.dragging);
                                // Rune queues this release's `on_press` only when it lands inside
                                // the row, so only then is there a press to swallow.
                                let inside =
                                    (0.0..=d.w).contains(&d.x) && (0.0..=d.h).contains(&d.y);
                                st.group_drop_swallows_press =
                                    drop.is_some() && !d.cancelled() && inside;
                                if let Some(drag) = drop
                                    && !d.cancelled()
                                {
                                    st.move_proxy_group(drag.from, drag.to);
                                }
                            }
                        },
                    );
            }

            let lifted = group_drag.is_some_and(|d| Some(d.from) == index);
            if lifted {
                // Follows the pointer exactly and paints over the rows it passes.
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
                item = item.fill(p.nav_active).border(1.0, p.line).child(
                    el().key("px-group-indicator")
                        .matched("px-group-active")
                        .size(2.5, 18.0)
                        .radius(1.25)
                        .fill(p.accent_fill)
                        .absolute(0.0, 15.0)
                        .motion(motion::INDICATOR)
                        .a11y_hidden(),
                );
            } else if lifted {
                item = item.fill(p.card_hover).border(1.0, p.line);
            } else {
                item = item.hover(p.nav_hover);
            }
            item
        })
        .collect();

    let mut groups_card = card(p)
        .key("px-groups-card")
        .w(if narrow { 196.0 } else { 248.0 })
        .padding(8.0)
        .gap(GROUP_ROW_GAP);
    if let Some(sub) = s.app.active_subscription() {
        groups_card = groups_card.child(
            col()
                .key("px-subscription")
                .w_full()
                .min_w(0.0)
                .px(10.0)
                .py(6.0)
                .gap(3.0)
                .child(text("当前订阅").font(sans(11.0, 400.0)).color(p.ink3))
                .child(expandable_name(
                    text(&sub.name)
                        .w_full()
                        .font(sans(13.0, 500.0))
                        .color(p.ink),
                    s.proxy_names_expanded,
                )),
        );
    }
    let groups_card = groups_card
        .child(
            row()
                .w_full()
                .px(10.0)
                .pt(8.0)
                .pb(6.0)
                .gap(8.0)
                .items_center()
                .child(
                    text("策略组")
                        .font(sans(11.0, 400.0))
                        .color(p.ink3)
                        .grow(1.0),
                )
                .child(
                    text("拖动排序")
                        .key("px-groups-reorder-hint")
                        .font(sans(10.5, 400.0))
                        .color(p.ink3.alpha(0.75)),
                )
                .child(
                    text((group_count + pinned).to_string())
                        .font(mono(11.0, 400.0))
                        .color(p.ink3),
                ),
        )
        .children(group_rows)
        .into_el();

    let scope = match s.app.mode {
        OutboundMode::Global if active_group_name == "GLOBAL" => "全局出口",
        OutboundMode::Global => "分组策略",
        OutboundMode::Direct => "直连模式",
        OutboundMode::Rule if s.app.primary_group_name().as_deref() == Some(active_group_name) => {
            "主策略"
        }
        OutboundMode::Rule => "仅此服务",
    };
    let kind_label = match active_group.map(|g| g.proxy_type.as_str()) {
        Some("URLTest") => "延迟最低",
        Some("Fallback") => "故障转移",
        _ => "手动选择",
    };
    let current_now = active_group.and_then(|g| g.now.as_deref()).unwrap_or("—");

    let members = filtered_members(s, active_group);
    let visible_members = members.len();
    let visible_nodes = members.iter().filter(|member| member.leaf).count();
    let testing = s.app.testing_group.as_deref() == Some(active_group_name);
    let core_running = s.app.core_status.is_running();
    let test_group_name = active_group_name.to_owned();
    let sort_active = s.app.proxy_sort == ProxySort::DelayAsc;

    let head = row()
        .key("px-group-header")
        .w_full()
        .min_w(0.0)
        .items_start()
        .gap(8.0)
        .px(4.0)
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(6.0)
                .child(expandable_name(
                    text(active_group_name)
                        .key("px-group-title")
                        .w_full()
                        .font(sans(24.0, 600.0).lh(29.0))
                        .color(p.ink),
                    s.proxy_names_expanded,
                ))
                .child(
                    row()
                        .w_full()
                        .flex_wrap()
                        .items_center()
                        .gap(6.0)
                        .child(tag(scope, p))
                        .child(tag(kind_label, p))
                        .child(
                            text(format!("{visible_members} 个选项 · {visible_nodes} 个节点"))
                                .key("px-member-count")
                                .font(sans(12.0, 400.0))
                                .color(p.ink3),
                        ),
                )
                .child(
                    row()
                        .w_full()
                        .gap(6.0)
                        .items_start()
                        .child(text("当前使用").font(sans(12.0, 400.0)).color(p.ink3))
                        .child(expandable_name(
                            text(current_now)
                                .key("px-current-member")
                                .grow(1.0)
                                .font(sans(12.0, 500.0))
                                .color(p.ink2),
                            s.proxy_names_expanded,
                        )),
                ),
        )
        .child(
            col()
                .gap(6.0)
                .items_end()
                .child(
                    row()
                        .items_center()
                        .gap(8.0)
                        .child(button_ghost(
                            "px-sort",
                            Some(&icons::SORT),
                            "按延迟排序",
                            sort_active,
                            false,
                            p,
                            |st| {
                                st.app.proxy_sort = match st.app.proxy_sort {
                                    ProxySort::ConfigOrder => ProxySort::DelayAsc,
                                    ProxySort::DelayAsc => ProxySort::ConfigOrder,
                                };
                            },
                        ))
                        .child(button_primary_busy(
                            "px-test",
                            if testing {
                                &icons::REFRESH
                            } else {
                                &icons::BOLT
                            },
                            if testing { "测速中" } else { "测速" },
                            testing,
                            !core_running,
                            p,
                            move |st| {
                                if st.app.testing_group.as_deref() == Some(test_group_name.as_str())
                                    || !st.app.core_status.is_running()
                                {
                                    return;
                                }
                                let has_nodes = st
                                    .app
                                    .proxies
                                    .proxies
                                    .get(&test_group_name)
                                    .and_then(|g| g.all.as_ref())
                                    .is_some_and(|a| !a.is_empty());
                                if has_nodes
                                    && st.dispatch(UiCommand::TestGroupDelay {
                                        group: test_group_name.clone(),
                                    })
                                {
                                    st.app.testing_group = Some(test_group_name.clone());
                                }
                            },
                        )),
                )
                .child(button_ghost(
                    "px-expand-names",
                    None,
                    if s.proxy_names_expanded {
                        "收起名称"
                    } else {
                        "展开名称"
                    },
                    s.proxy_names_expanded,
                    false,
                    p,
                    |st| st.proxy_names_expanded = !st.proxy_names_expanded,
                )),
        );

    let chips: Vec<El> = s
        .app
        .selected_group_region_counts()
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
                s.app.proxy_region == rf,
                p,
                move |st| st.app.proxy_region = rf,
            )
        })
        .collect();

    let filters = [
        ("px-favorites", NodeFilter::Favorites),
        ("px-recent", NodeFilter::Recent),
        ("px-low-multiplier", NodeFilter::LowMultiplier),
    ]
    .into_iter()
    .map(|(key, filter)| {
        chip(
            key,
            filter.label(),
            None,
            s.node_filter == filter,
            p,
            move |st| {
                st.node_filter = if st.node_filter == filter {
                    NodeFilter::All
                } else {
                    filter
                };
            },
        )
    });
    let tools = col()
        .w_full()
        .gap(8.0)
        .child(row().w_full().flex_wrap().gap(6.0).children(chips))
        .child(
            row()
                .w_full()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(10.0)
                .child(
                    row()
                        .grow(1.0)
                        .min_w(0.0)
                        .flex_wrap()
                        .gap(6.0)
                        .children(filters),
                )
                .child(search_box(
                    "px-search",
                    &s.proxy_search_edit,
                    "搜索节点",
                    if narrow { 176.0 } else { 200.0 },
                    p,
                    |st| &mut st.proxy_search_edit,
                    |st, _| st.app.proxy_search = st.proxy_search_edit.text.clone(),
                )),
        );

    // Adapt grid columns cleanly: 2 columns at min-size (960x640), 3 columns on wider windows.
    let cols = if content_w < 960.0 { 2 } else { 3 };
    let grid_ver = node_grid_version(
        s,
        active_group_name,
        current_now,
        &members,
        testing,
        cols,
        p,
    );
    let node_grid = memo("px-node-grid", grid_ver, || {
        #[cfg(test)]
        PROXY_GRID_BUILDS.with(|c| c.set(c.get() + 1));
        let mut grid_rows = Vec::new();
        for chunk in members.chunks(cols) {
            let mut r = row().w_full().gap(10.0);
            for member in chunk {
                r = r.child(node_card(
                    s,
                    active_group_name,
                    member,
                    member.name == current_now,
                    testing,
                    p,
                ));
            }
            for _ in chunk.len()..cols {
                r = r.child(el().grow(1.0).min_w(0.0));
            }
            grid_rows.push(r);
        }
        if grid_rows.is_empty() {
            grid_rows.push(nodes_empty_box(s, p));
        }
        col()
            .key("px-node-grid")
            .w_full()
            .gap(10.0)
            .children(grid_rows)
    });

    let mut right_panel = col()
        .grow(1.0)
        .min_w(0.0)
        .gap(16.0)
        .child(head)
        .child(tools);
    if testing {
        right_panel = right_panel.child(shimmer_bar("px-test-shimmer", p));
    }
    let right_panel = right_panel.child(node_grid);

    row()
        .w_full()
        .items_start()
        .gap(16.0)
        .child(if s.app.settings.active_subscription_id.is_some() {
            col()
                .w(if narrow { 196.0 } else { 248.0 })
                .gap(12.0)
                .child(groups_card)
                .child(
                    crate::widgets::button_tonal(
                        "px-chains",
                        Some(&icons::LINK),
                        "链式代理",
                        p,
                        |st| super::chains::open(st, None),
                    )
                    .w_full(),
                )
        } else {
            groups_card
        })
        .child(right_panel)
}

fn empty_state_view(s: &UiState, p: &Palette, content_w: f32, content_h: f32) -> El {
    let narrow = content_w < 860.0;
    let inner_w = (content_w - 48.0).max(320.0);
    let inner_h = (content_h - 48.0).max(500.0);
    let group_w = if narrow { 196.0 } else { 248.0 };
    let cols = if narrow { 2 } else { 3 };
    let rows = 6usize;

    // Background dashed skeleton aligned to the populated Proxies layout.
    let ghost_rows: Vec<El> = (0..rows)
        .map(|_| {
            let cells: Vec<El> = (0..cols)
                .map(|_| {
                    el().grow(1.0)
                        .h_full()
                        .min_w(0.0)
                        .radius(12.0)
                        .border(1.0, p.dashed_line)
                        .border_dash(4.0, 3.0)
                })
                .collect();
            row()
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .gap(10.0)
                .children(cells)
        })
        .collect();

    let ghost_layer = row()
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .gap(16.0)
        .child(
            el().w(group_w)
                .h_full()
                .radius(R_LG)
                .border(1.0, p.dashed_line)
                .border_dash(4.0, 3.0),
        )
        .child(
            col()
                .grow(1.0)
                .h_full()
                .min_w(0.0)
                .gap(10.0)
                .children(ghost_rows),
        );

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
        .radius(16.0)
        .fill(p.accent_soft)
        .border(1.0, p.accent_line)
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

    let has_err = s.app.empty_sub_error.is_some();
    let busy = s.app.sub_importing;

    let mut url_field = row()
        .key("pe-field")
        .grow(1.0)
        .shrink()
        .h(40.0)
        .px(14.0)
        .radius(10.0)
        .continuous_corners()
        .fill(p.field_bg)
        .border(1.0, if has_err { p.bad } else { p.field_line })
        .focus_within_ring(2.5, 1.0, p.focus_ring_color())
        .items_center()
        .gap(10.0)
        .child(icon(&icons::LINK, 15.0).color(p.ink3))
        .child(
            themed_text_input(&s.empty_sub_url_edit, mono(13.0, 400.0), p)
                .key("pe-url-in")
                .single_line()
                .grow(1.0)
                .shrink()
                .placeholder("粘贴订阅链接 https://…", p.ink3)
                .on_edit(|st: &mut UiState| &mut st.empty_sub_url_edit)
                .on_input_change(|st: &mut UiState, _| {
                    st.app.empty_sub_error = None;
                })
                .on_submit(|st, _| submit_empty_subscription(st)),
        );
    if has_err {
        url_field = url_field.box_shadow(Shadow {
            x: 0.0,
            y: 0.0,
            blur: 0.0,
            spread: 3.0,
            color: p.bad_soft,
            inset: false,
        });
    } else if !p.dark {
        url_field = url_field.box_shadow(Shadow {
            x: 0.0,
            y: 1.0,
            blur: 2.0,
            spread: 0.0,
            color: p.shadow_color(0.06),
            inset: true,
        });
    }

    let mut add_btn = el()
        .key("pe-add-btn")
        .h(40.0)
        .px(18.0)
        .radius(10.0)
        .fill(p.accent_fill)
        .box_shadow(Shadow {
            x: 0.0,
            y: 1.0,
            blur: 0.0,
            spread: 0.0,
            color: Color::WHITE.alpha(0.35),
            inset: true,
        })
        .box_shadow(Shadow {
            x: 0.0,
            y: 2.0,
            blur: 8.0,
            spread: -2.0,
            color: p.accent_fill.alpha(if p.dark { 0.40 } else { 0.45 }),
            inset: false,
        })
        .center()
        .continuous_corners()
        .press_scale(0.97)
        .hover_motion(motion::HOVER_IN, motion::HOVER_OUT)
        .child(
            row()
                .items_center()
                .gap(6.0)
                .child({
                    let mut ic = icon(if busy { &icons::REFRESH } else { &icons::PLUS }, 14.0)
                        .color(p.accent_ink);
                    if busy {
                        ic = ic.looping(LoopSpec::rotation(0.95));
                    }
                    ic
                })
                .child(
                    text(if busy {
                        "正在拉取…"
                    } else {
                        "添加订阅"
                    })
                    .font(sans(13.0, 500.0))
                    .color(p.accent_ink),
                ),
        );
    if busy {
        add_btn = add_btn.opacity(0.75);
    } else {
        add_btn = add_btn
            .hover(p.accent_2)
            .cursor(Cursor::Pointer)
            .on_press(submit_empty_subscription);
    }

    let input_row = row()
        .w_full()
        .mt(28.0)
        .gap(10.0)
        .items_center()
        .child(url_field)
        .child(add_btn);

    let mut msg_row = row().key("pe-msg").w_full().min_h(16.0).mt(6.0).pl(4.0);
    if busy {
        msg_row = msg_row.child(shimmer_bar("pe-import-shimmer", p));
    } else if let Some(msg) = &s.app.empty_sub_error {
        msg_row = msg_row.child(
            text(msg)
                .font(sans(11.0, 400.0).lh(16.0))
                .color(p.bad_ink)
                .w_full()
                .min_w(0.0)
                .wrap(),
        );
    }

    let alt_row = row()
        .mt(2.0)
        .items_center()
        .gap(4.0)
        .child(text("或者").font(sans(12.0, 400.0)).color(p.ink3))
        .child(empty_alt_button(
            "pe-import-file",
            &icons::FILE,
            "导入配置文件",
            busy,
            p,
            |_, tx| {
                let opts = FileDialogOptions {
                    title: "选择配置文件".into(),
                    ..Default::default()
                }
                .filter("YAML 配置文件", &["yaml", "yml", "txt", "conf"]);
                tx.open_file(opts, |st: &mut UiState, result, _| match result {
                    Ok(Some(path)) => import_local_config_file(st, &path),
                    Ok(None) => {}
                    Err(err) => {
                        st.show_toast_with_detail(
                            ToastLevel::Error,
                            "无法打开文件选择器",
                            Some("请检查系统文件访问权限后重试。".into()),
                            Some(err.to_string()),
                        );
                    }
                });
            },
        ))
        .child(empty_alt_button(
            "pe-paste",
            &icons::CLIPBOARD,
            "从剪贴板粘贴",
            busy,
            p,
            |_, tx| {
                tx.read_clipboard(|st: &mut UiState, content, tx| {
                    handle_clipboard_paste(st, content.text(), tx);
                });
            },
        ));

    let body = col()
        .w(520.0_f32.min(inner_w))
        .items_center()
        .child(hero_icon)
        .child(
            text("还没有节点")
                .font(sans(28.0, 600.0).lh(34.0))
                .color(p.ink)
                .mt(24.0),
        )
        .child(
            col()
                .mt(10.0)
                .items_center()
                .child(
                    text("添加订阅或导入配置文件后，策略组和节点会显示在这里。")
                        .font(sans(13.0, 400.0).lh(22.0))
                        .color(p.ink2),
                )
                .child(
                    text("在那之前，所有流量都直接连接，不经过任何代理。")
                        .font(sans(13.0, 400.0).lh(22.0))
                        .color(p.ink2),
                ),
        )
        .child(input_row)
        .child(msg_row)
        .child(alt_row);

    let step_item = |num: &str, label: &str, active: bool| {
        let badge = if active {
            el().size(18.0, 18.0)
                .radius(9.0)
                .fill(p.accent_fill)
                .center()
                .child(text(num).font(mono(10.0, 500.0)).color(p.accent_ink))
        } else {
            el().size(18.0, 18.0)
                .radius(9.0)
                .border(1.0, p.step_line)
                .center()
                .child(text(num).font(mono(10.0, 400.0)).color(p.ink3))
        };
        row()
            .items_center()
            .gap(8.0)
            .child(badge)
            .child(text(label).font(sans(12.0, 400.0)).color(p.ink2))
    };
    let step_link = || el().size(20.0, 1.0).fill(p.step_line);

    let mut steps_card = row()
        .mt(40.0)
        .px(18.0)
        .py(12.0)
        .gap(14.0)
        .radius(R_MD)
        .gradient(p.card_top, p.card_bot)
        .border(1.0, p.line)
        .items_center()
        .child(step_item("1", "添加订阅", true))
        .child(step_link())
        .child(step_item("2", "自动拉取节点并测速", false))
        .child(step_link())
        .child(step_item("3", "在这里选择出口", false));
    if let Some(sh) = p.card_shadow {
        steps_card = steps_card.box_shadow(sh);
    }

    let note = text("支持 Clash / mihomo 格式的订阅链接和 YAML 配置文件")
        .font(sans(11.0, 400.0))
        .color(p.ink3)
        .mt(16.0);

    let foreground = el().w_full().h_full().center().child(
        col()
            .items_center()
            .child(body)
            .child(steps_card)
            .child(note),
    );

    el().key("px-empty")
        .w_full()
        .h(inner_h)
        .child(ghost_layer)
        .child(radial_scrim)
        .child(foreground)
}

fn empty_alt_button(
    key: &'static str,
    ic: &'static Icon,
    label: &'static str,
    disabled: bool,
    p: &Palette,
    on_press: impl Fn(&mut UiState, &mut Tx) + 'static,
) -> El {
    let mut b = el().key(key).h(28.0).px(10.0).radius(7.0).center().child(
        row()
            .items_center()
            .gap(6.0)
            .child(icon(ic, 14.0).color(p.ink2))
            .child(text(label).font(sans(12.0, 500.0)).color(p.ink2)),
    );
    if disabled {
        b = b.opacity(0.6);
    } else {
        b = b
            .hover(p.nav_hover)
            .cursor(Cursor::Pointer)
            .on_press_tx(on_press);
    }
    b
}

fn nodes_empty_box(s: &UiState, p: &Palette) -> El {
    let mut parts = Vec::new();
    if s.node_filter != NodeFilter::All {
        parts.push(s.node_filter.label().to_owned());
    }
    if let RegionFilter::Region(code) = s.app.proxy_region {
        parts.push(code.label().to_string());
    }
    let trimmed_search = s.app.proxy_search.trim();
    if !trimmed_search.is_empty() {
        parts.push(format!("「{trimmed_search}」"));
    }

    let content = if parts.is_empty() {
        col().items_center().child(
            text("该策略组暂无节点")
                .font(sans(12.0, 400.0))
                .color(p.ink3),
        )
    } else {
        let what = parts.join(" · ");
        let prefix = "没有符合 ";
        let full = format!("{prefix}{what} 的节点");
        let highlight = Span::new(prefix.len(), prefix.len() + what.len())
            .weight(500.0)
            .color(p.ink2);
        col()
            .items_center()
            .gap(12.0)
            .child(
                text(full)
                    .font(sans(12.0, 400.0))
                    .color(p.ink3)
                    .spans(vec![highlight]),
            )
            .child(button_tonal(
                "px-clear-filter",
                None,
                "清除筛选",
                p,
                UiState::clear_proxy_filters,
            ))
    };

    el().key("px-nodes-empty")
        .w_full()
        .py(56.0)
        .radius(12.0)
        .border(1.0, p.dashed_line)
        .border_dash(4.0, 3.0)
        .center()
        .child(content)
}

fn submit_empty_subscription(st: &mut UiState) {
    if st.app.sub_importing {
        return;
    }
    let raw = st.empty_sub_url_edit.text.trim().to_string();
    if raw.is_empty() {
        st.app.empty_sub_error = Some("先粘贴一个订阅链接".into());
        return;
    }
    let lower = raw.to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        st.app.empty_sub_error = Some("订阅链接需要以 http:// 或 https:// 开头".into());
        return;
    }
    st.app.empty_sub_error = None;
    let name = subscription_name_from_url(&raw);
    if st.dispatch(UiCommand::AddRemoteSubscription { name, url: raw }) {
        st.app.sub_importing = true;
    }
}

fn import_local_config_file(st: &mut UiState, path: &Path) {
    if st.app.sub_importing {
        return;
    }
    let name = path
        .file_stem()
        .and_then(|s| s.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("本地配置")
        .to_string();
    st.app.empty_sub_error = None;
    if st.dispatch(UiCommand::AddLocalProfile {
        name,
        path: path.to_string_lossy().into_owned(),
    }) {
        st.app.sub_importing = true;
    }
}

fn handle_clipboard_paste(st: &mut UiState, raw: &str, tx: &mut Tx) {
    if st.app.sub_importing {
        return;
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        st.app.empty_sub_error = Some("剪贴板里没有内容".into());
        tx.focus("pe-url-in", false);
        return;
    }
    let lower = trimmed.to_ascii_lowercase();
    let is_proxy_uri = PROXY_URI_SCHEMES.iter().any(|s| lower.starts_with(s));
    let is_clash_yaml = trimmed.contains('\n')
        && (trimmed.contains("proxies:")
            || trimmed.contains("proxy-groups:")
            || trimmed.contains("proxy-providers:"));
    if is_proxy_uri || is_clash_yaml {
        st.app.empty_sub_error = None;
        if st.dispatch(UiCommand::AddProxyLinks {
            name: "剪贴板导入".into(),
            content: trimmed.to_string(),
        }) {
            st.app.sub_importing = true;
        }
        return;
    }
    st.empty_sub_url_edit.replace_text(trimmed);
    st.app.empty_sub_error = None;
    tx.focus("pe-url-in", false);
}

fn subscription_name_from_url(url: &str) -> String {
    let redacted = redact_subscription_url(url);
    let host = redacted
        .strip_prefix("https://")
        .or_else(|| redacted.strip_prefix("http://"))
        .unwrap_or(&redacted)
        .trim();
    if host.is_empty() {
        "订阅".into()
    } else {
        host.to_string()
    }
}

fn node_card(
    s: &UiState,
    group_name: &str,
    member: &Member<'_>,
    selected: bool,
    testing: bool,
    p: &Palette,
) -> El {
    let node_name = member.name;
    let g = group_name.to_string();
    let n = node_name.to_string();

    let mut top = row()
        .w_full()
        .items_center()
        .gap(6.0)
        .child(if member.leaf {
            country_badge_box(country_badge(node_name), selected, false, p)
        } else {
            icon(&icons::ARROW_RIGHT, 16.0).color(p.ink2)
        })
        .child(expandable_name(
            text(node_name)
                .font(sans(13.0, 500.0))
                .color(p.ink)
                .grow(1.0),
            s.proxy_names_expanded,
        ));
    if selected {
        top = top.child(
            el().key(format!("px-check-badge-{group_name}"))
                .matched(format!("px-check-{group_name}"))
                .size(16.0, 16.0)
                .radius(8.0)
                .fill(p.accent_fill)
                .center()
                .motion(motion::INDICATOR)
                .child(icon(&icons::CHECK, 10.0).color(p.accent_ink)),
        );
    }

    if member.leaf {
        let name = node_name.to_owned();
        let action = if member.favorite {
            "取消收藏"
        } else {
            "收藏"
        };
        top = top.child(
            el().key(format!("px-favorite-{node_name}"))
                .role("button")
                .label(format!("{action} {node_name}"))
                .size(24.0, 24.0)
                .radius(6.0)
                .center()
                .cursor(Cursor::Pointer)
                .hover(p.nav_hover)
                .on_press(move |st: &mut UiState| {
                    let mut settings = st.app.settings.clone();
                    settings.toggle_favorite_node(&name);
                    st.dispatch(UiCommand::SaveSettings(settings));
                })
                .child(
                    text(if member.favorite { "★" } else { "☆" })
                        .font(sans(17.0, 500.0))
                        .color(if member.favorite {
                            p.accent_text
                        } else {
                            p.ink2
                        }),
                ),
        );
    }

    let mut bottom = row().w_full().items_center().gap(6.0).child(
        text(member.kind)
            .font(sans(11.5, 400.0))
            .color(p.ink2)
            .min_w(0.0)
            .grow(1.0)
            .truncate(),
    );
    if member.leaf || member.delay != DelayStatus::Untested {
        bottom = bottom.child(latency_meter(
            if testing {
                DelayStatus::Testing
            } else {
                member.delay
            },
            p,
        ));
    }

    let mut tile = col()
        .key(format!("node-{group_name}-{node_name}"))
        .grow(1.0)
        .min_w(0.0)
        .px(12.0)
        .pt(10.0)
        .pb(12.0)
        .gap(7.0)
        .radius(12.0)
        .continuous_corners()
        .hover_motion(motion::HOVER_IN, motion::HOVER_OUT)
        .press_scale(0.98)
        .cursor(Cursor::Pointer)
        .on_press(move |st: &mut UiState| {
            st.dispatch(UiCommand::SelectProxy {
                group: g.clone(),
                node: n.clone(),
            });
        })
        .child(top)
        .child(bottom);

    if member.leaf {
        let mut meta = row()
            .w_full()
            .items_center()
            .gap(6.0)
            .flex_wrap()
            .child(tag(classify_region(node_name).label(), p))
            .child(tag(
                member
                    .multiplier
                    .map_or_else(|| "倍率 —".to_owned(), |m| format!("倍率 {m}")),
                p,
            ));
        if let Some(time) = member.last_success {
            let ago = format_relative_time(time, crate::state::unix_now() as i64);
            if ago != "—" {
                meta = meta.child(
                    text(format!("最近成功 {ago}"))
                        .font(sans(10.5, 400.0))
                        .color(p.ink3)
                        .min_w(0.0)
                        .truncate(),
                );
            }
        }
        tile = tile.child(meta);
    }

    if selected {
        tile = tile
            .gradient(p.accent_soft, p.accent_soft.alpha(p.accent_soft.a * 0.35))
            .border(1.0, p.accent_line);
    } else {
        tile = tile
            .gradient(p.card_top, p.card_bot)
            .border(1.0, p.line)
            .hover(p.card_hover);
    }
    tile
}
