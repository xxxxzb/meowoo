//! Main window shell: 224pt sidebar + 52pt toolbar + scrollable content + drawer + toast.

#[cfg(test)]
use std::cell::Cell;

use crate::layout::{
    ElementExt, dot, full_row, inline_row, overlay_transition, page_stage, row_strip, split_row,
    stack, styled_text,
};
use meowoo_model::format::{format_count, format_rate_inline, format_uptime};
use meowoo_model::{
    CoreStatus, Page, STATS_RETENTION_DAYS, StatsTab, UiCommand, UpdateRestore, WindowMaterial,
};
use rune::{
    Cursor, Cx, El, LoopSpec, ScrollSpec, Spring, SystemMaterial, Transition, Tx, col, el, icon,
    memo, row,
};

#[cfg(test)]
thread_local! {
    static SIDEBAR_BUILDS: Cell<usize> = const { Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_sidebar_build_count() {
    SIDEBAR_BUILDS.with(|c| c.set(0));
}

#[cfg(test)]
pub(crate) fn sidebar_build_count() -> usize {
    SIDEBAR_BUILDS.with(Cell::get)
}

use crate::state::UiState;
use crate::theme::{Palette, SIDEBAR_WIDTH, TOOLBAR_HEIGHT, mono, motion, sans};
use crate::widgets::{
    brand_mark, mode_switch, pending_update, switch_control, sysproxy_takeover_card, toast_card,
};
use crate::{icons, menubar, pages};

pub fn view(s: &UiState, cx: &mut Cx<UiState>) -> El {
    let system_dark = cx.system_dark();
    let dark = s.resolve_dark(system_dark);
    let window_material = s.app.settings.window_material;
    let is_translucent = window_material != WindowMaterial::Solid;
    let p = Palette::for_mode(dark).with_translucent(is_translucent, dark == system_dark);
    cx.foreground(p.ink);
    cx.focus_ring(2.5, 1.0, p.focus_ring_color());

    if s.app.settings.privacy_mode {
        return privacy_summary(s, &p);
    }
    let surface = |base: El| {
        base.w_full()
            .h_full()
            .fill(p.win)
            .hover_motion_within(motion::HOVER_IN, motion::HOVER_OUT)
    };
    if s.menubar_only {
        return surface(el().key("menubar-scene-root"))
            .center()
            .child(menubar::flyout_card(s, &p, cx.env().scale));
    }

    let [content_w, content_h] = cx.layout_size("content-scroll").unwrap_or([1056.0, 768.0]);

    let leaf_count = s.app.proxies.leaf_node_count();
    let groups = if s.app.page == Page::Proxies && leaf_count > 0 {
        s.app.ordered_groups()
    } else {
        Vec::new()
    };
    let group_count = groups.len();
    let page_body = match s.app.page {
        Page::Overview => pages::overview::view(s, &p),
        Page::Proxies => pages::proxies::view(s, &p, content_w, content_h, leaf_count, groups),
        Page::Connections => pages::connections::view(s, &p),
        Page::Stats => pages::stats::view(s, &p, content_w),
        Page::Rules => pages::rules::view(s, &p, content_w),
        Page::Dns => pages::dns::view(s, &p),
        Page::Logs => pages::logs::view(s, &p),
        Page::Settings => pages::settings::view(s, &p),
    };

    // Pages that manage their own bounded `El::clip_fade` list viewport sit inside a non-scrolling
    // flex container so Rune never nests two vertical scroll viewports (avoiding wheel trapping).
    let self_scrolling_list_page =
        matches!(s.app.page, Page::Connections | Page::Logs | Page::Rules)
            || (s.app.page == Page::Proxies && s.chain_editor.is_some());
    let mut content_area = col().key("content-scroll").grow(1.0).w_full().min_h(0.0);
    let mut page = page_stage(format!("page-{:?}", s.app.page)).padding(24.0);
    if self_scrolling_list_page {
        page = page.h_full().min_h(0.0);
    } else {
        content_area = content_area.scroll(ScrollSpec {
            stick_bottom: false,
        });
    }
    content_area = content_area.child(page.child(page_body));
    let modal_blur = s.app.page == Page::Stats && s.stats_config_modal_open;
    if is_translucent {
        content_area = content_area.fill(p.win.alpha(p.canvas_alpha()));
    }
    if modal_blur {
        content_area = content_area.dim(if dark { 0.84 } else { 0.90 });
    }

    let mut main_col = col()
        .flexible()
        .h_full()
        .min_h(0.0)
        .child(toolbar(s, &p, leaf_count, group_count))
        .child(content_area);
    if !is_translucent {
        main_col = main_col.fill(p.win);
    }

    let stage = row()
        .full_width("window-stage")
        .h_full()
        .blur(if modal_blur { 4.0 } else { 0.0 })
        .blur_motion(motion::SURFACE)
        .child(sidebar(s, &p, leaf_count, cx.env().scale))
        .child(main_col);

    // Full-window native material sits once behind the Metal layer (1 slot of MAX_NATIVE_MATERIALS),
    // letting sidebar, toolbar, canvas, and cards compose a seamless four-tier translucent hierarchy.
    let mut root = surface(row().key("window-root"));
    root = match window_material {
        WindowMaterial::Solid => root,
        WindowMaterial::Glass => root.system_material(SystemMaterial::Glass),
    };
    root = root.child(stage);

    if s.app.page == Page::Connections
        && let Some(drawer) = pages::connections::detail_drawer(s, &p)
    {
        let scrim = el()
            .key("drawer-scrim")
            .grow(1.0)
            .h_full()
            .fill(p.shadow_color(if p.dark { 0.45 } else { 0.18 }))
            .on_press(|st: &mut UiState| st.connections.selected_id = None);
        root = root.child(
            el().absolute(SIDEBAR_WIDTH, TOOLBAR_HEIGHT)
                .w_full()
                .h_full()
                .pr(SIDEBAR_WIDTH)
                .pb(TOOLBAR_HEIGHT)
                .child(row().w_full().h_full().child(scrim).child(drawer)),
        );
    }

    // Stats usage estimation config modal (scrims avoid macOS traffic lights in top-left 84x46pt; Esc handled in on_key)
    if modal_blur {
        root = root
            .child(
                el().key("stats-modal-scrim-top")
                    .pin(Some(84.0), Some(0.0), Some(0.0), None)
                    .h(46.0)
                    .fill(p.shadow_color(if p.dark { 0.48 } else { 0.20 }))
                    .on_press(UiState::close_stats_usage_modal),
            )
            .child(pages::stats::usage_config_modal(s, &p));
    }

    // Floating single-slot notice (takeover confirmation stays at bottom-right and takes precedence;
    // global toast sits bottom-center of the main content area so right-aligned controls stay clear
    // even at the 960x640 minimum window size).
    if let Some(takeover) = sysproxy_takeover_card(s, &p) {
        root = root.child(el().pin(None, None, Some(20.0), Some(20.0)).child(takeover));
    } else if let Some(toast) = toast_card(s, &p) {
        root = root.child(
            el().pin(Some(SIDEBAR_WIDTH), None, Some(0.0), Some(20.0))
                .child(row().w_full().justify_center().child(toast)),
        );
    }

    if s.app.page == Page::Settings {
        root = root.children(pages::settings::delete_confirmation(s, &p));
    }
    root.on_drop_files(crate::on_drop_files)
}

const NAV_ITEM_HEIGHT: f32 = 34.0;
const NAV_ITEM_GAP: f32 = 2.0;
const NAV_INDICATOR_WIDTH: f32 = 2.5;
const NAV_INDICATOR_HEIGHT: f32 = 16.0;
const NAV_INDICATOR_TOP_OFFSET: f32 = (NAV_ITEM_HEIGHT - NAV_INDICATOR_HEIGHT) * 0.5;

fn open_app_update_settings(st: &mut UiState, tx: &mut Tx) {
    st.go(Page::Settings);
    tx.scroll_center(pages::settings::APP_UPDATE_ROW_KEY);
}

fn sidebar(s: &UiState, p: &Palette, leaf_count: usize, scale: f32) -> El {
    let app = &s.app;
    let update = pending_update(&app.app_update).map(|u| (u.version, u.manual_url.is_some()));
    let version = (
        (p.appearance_key(), scale.to_bits()),
        app.page,
        leaf_count,
        app.connections.connections.len(),
        app.rules.rules.len(),
        std::mem::discriminant(&app.core_status),
        (app.core_status_label(), app.listening_port()),
        app.uptime_secs,
        app.current_down_bps,
        app.current_up_bps,
        update,
    );
    memo("sidebar-panel", version, || {
        sidebar_inner(s, p, leaf_count, update, scale)
    })
}

fn sidebar_inner(
    s: &UiState,
    p: &Palette,
    leaf_count: usize,
    update: Option<(&str, bool)>,
    scale: f32,
) -> El {
    #[cfg(test)]
    SIDEBAR_BUILDS.with(|c| c.set(c.get() + 1));
    let nav_btn = |page: Page| {
        let (ic, count) = match page {
            Page::Overview => (&icons::OVERVIEW, 0),
            Page::Proxies => (&icons::PROXIES, leaf_count),
            Page::Connections => (&icons::CONNECTIONS, s.app.connections.connections.len()),
            Page::Stats => (&icons::STATS, 0),
            Page::Rules => (&icons::RULES, s.app.rules.rules.len()),
            Page::Dns => (&icons::DNS, 0),
            Page::Logs => (&icons::LOGS, 0),
            Page::Settings => (&icons::SETTINGS, 0),
        };
        let active = s.app.page == page;
        let ink = if active { p.ink } else { p.ink2 };
        let mut r = full_row(10.0)
            .key(format!("nav-{page:?}"))
            .h(NAV_ITEM_HEIGHT)
            .px(10.0)
            .rounded(6.0)
            .motion(motion::CONTROL)
            .pressable(0.98)
            .on_press(move |st: &mut UiState| st.go(page))
            .child(icon(ic, 16.0).color(if active { p.accent } else { p.ink2 }))
            .child(p.title(page.title()).color(ink).grow(1.0));
        if count > 0 {
            r = r.child(p.mono_caption(format_count(count as u64)));
        }
        if !active {
            r = r.hover(p.nav_hover);
        }
        r
    };

    let nav_section = |label: &'static str| {
        el().w_full()
            .h(NAV_ITEM_HEIGHT)
            .pt(14.0)
            .pb(6.0)
            .pl(10.0)
            .child(p.caption(label))
    };

    let section = |page| match page {
        Page::Rules => Some("工具"),
        Page::Settings => Some("偏好"),
        _ => None,
    };
    let mut slot = 0usize;
    for page in Page::ALL {
        slot += usize::from(section(page).is_some());
        if page == s.app.page {
            break;
        }
        slot += 1;
    }
    // Single persistent selection pill + accent bar painted under nav items so switching pages
    // glides smoothly on `motion::INDICATOR` without unmounting/remounting (`pop-in`/`pop-out`
    // or `appear-then-jump`) or detaching the bar from the active highlight.
    let bar = el()
        .key("nav-active-indicator")
        .size(NAV_INDICATOR_WIDTH, NAV_INDICATOR_HEIGHT)
        .radius(NAV_INDICATOR_WIDTH * 0.5)
        .fill(p.accent_fill)
        .absolute(0.0, NAV_INDICATOR_TOP_OFFSET)
        .a11y_hidden();
    let active_pill = el()
        .full_width("nav-active-bg")
        .h(NAV_ITEM_HEIGHT)
        .rounded(6.0)
        .fill(p.nav_active)
        .absolute(0.0, slot as f32 * (NAV_ITEM_HEIGHT + NAV_ITEM_GAP))
        .motion(motion::INDICATOR)
        .a11y_hidden()
        .child(bar);

    let mut nav_group = stack(NAV_ITEM_GAP).key("sidebar-nav").child(active_pill);
    for page in Page::ALL {
        if let Some(title) = section(page) {
            nav_group = nav_group.child(nav_section(title));
        }
        nav_group = nav_group.child(nav_btn(page));
    }

    let (dot_color, busy) = match &s.app.core_status {
        _ if s.app.update_restore == UpdateRestore::WaitingForPort => (p.warn, true),
        CoreStatus::Running { .. } => (p.good, false),
        CoreStatus::Starting { .. }
        | CoreStatus::Backoff { .. }
        | CoreStatus::Upgrading { .. }
        | CoreStatus::RollingBack { .. } => (p.warn, true),
        CoreStatus::GaveUp { .. } => (p.bad, false),
        CoreStatus::Stopped => (p.ink3, false),
    };
    let mut core_dot = dot(6.0, dot_color);
    if busy || s.app.update_restore.is_active() {
        core_dot = core_dot.looping(BUSY_PULSE);
    }

    let (core_top, core_bot) = p.sidebar_card_surface_colors();
    let core_card = stack(10.0)
        .padding(12.0)
        .rounded(10.0)
        .gradient(core_top, core_bot)
        .border_gradient(1.0, p.card_top_border(), p.line)
        .box_shadow(crate::layout::card_highlight(p))
        .child(
            full_row(8.0)
                .child(core_dot)
                .child(p.detail(s.app.core_status_label()).grow(1.0))
                .child(p.mono_caption(format_uptime(s.app.uptime_secs))),
        )
        .child(
            row_strip(8.0)
                .section_break(10.0, p)
                .live_value()
                .children(rate_columns(s, p, true)),
        );

    let mut side = col()
        .key("sidebar-panel")
        .w(SIDEBAR_WIDTH)
        .h_full()
        .px(12.0)
        .pb(12.0)
        .border_sides([0.0, 1.0, 0.0, 0.0], p.line);
    if p.translucent {
        side = side.child(
            el().key("sidebar-material-veil")
                .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .fill(p.side_top.alpha(p.sidebar_veil_alpha()))
                .a11y_hidden(),
        );
    } else {
        side = side.gradient(p.side_top, p.side_bot);
    }
    side = side
        .child(el().w_full().h(46.0).window_drag())
        .child(
            full_row(10.0)
                .px(8.0)
                .min_h(57.0)
                .pt(6.0)
                .pb(16.0)
                .child(brand_mark(28.0, scale))
                .child(
                    col().gap(1.0).child(p.heading("Meowoo")).children(
                        s.app
                            .listening_port()
                            .map(|port| p.detail(format!("监听端口 {port}")).key("sb-port")),
                    ),
                ),
        )
        .child(nav_group)
        .child(el().grow(1.0));
    side.children(update.map(|(version, manual)| update_pill(version, manual, p)))
        .child(core_card)
}

fn update_pill(version: &str, manual: bool, p: &Palette) -> El {
    let mut pill = full_row(8.0)
        .key("sb-app-update-pill")
        .h(32.0)
        .px(10.0)
        .mb(8.0)
        .hover(p.nav_active)
        .on_press_tx(open_app_update_settings);
    let (title, ink, indicator) = if manual {
        pill = pill
            .framed(8.0, p.warn_soft, p.warn.alpha(0.45))
            .cursor(Cursor::Pointer);
        let title = format!("发现新版本 v{version}");
        (title, p.warn_ink, dot(6.0, p.warn))
    } else {
        pill = pill
            .rounded_frame(8.0, p.accent_soft, p.accent_line)
            .pressable(0.97)
            .transition(crate::layout::slide_in(8.0));
        let pulse = dot(6.0, p.accent_fill).looping(LoopSpec::opacity(1.6, 0.0, 0.35, 1.0));
        (format!("v{version} 更新就绪"), p.accent_text, pulse)
    };
    pill.child(indicator)
        .child(p.label(title).color(ink).truncate().flexible())
        .child(icon(&icons::CHEVRON_RIGHT, 12.0).color(ink))
}

const BUSY_PULSE: LoopSpec = LoopSpec::opacity(1.1, 0.0, 0.30, 1.0);

fn toolbar_item(key: impl Into<String>, item: El) -> El {
    item.key(key).motion(Spring::NONE)
}

fn proxy_toggles(s: &UiState, p: &Palette) -> El {
    if let Some(message) = s.app.update_restore_message() {
        if s.app.update_restore == UpdateRestore::WaitingForPort {
            return inline_row(6.0)
                .key("tb-update-restore")
                .child(p.warning_badge(message))
                .child(
                    p.nav_button("tb-port-settings", "修改代理端口", 28.0)
                        .px(6.0)
                        .child(p.label("修改端口").color(p.accent_text))
                        .on_press_tx(|st: &mut UiState, tx| {
                            st.go(Page::Settings);
                            tx.scroll_center("set-port-row");
                        }),
                );
        }
        return inline_row(8.0)
            .key("tb-update-restore")
            .child(dot(6.0, p.accent).looping(BUSY_PULSE))
            .child(p.label(message));
    }
    let cluster = |key: &str, label, on, status: Option<El>, action: fn(&mut UiState)| {
        let switch = switch_control(key, on, false, p, action);
        let item = |suffix: &str, el| toolbar_item([key, suffix].concat(), el);
        item("-cluster", inline_row(6.0))
            .children(status.map(|d| d.motion(Spring::NONE)))
            .child(item("-label", p.label(label)))
            .child(item("-slot", el()).child(switch))
    };
    let proxy = &s.app.system_proxy;
    let conflict = proxy
        .other_app_endpoint()
        .map(|_| dot(6.0, p.warn).key("tb-sysproxy-conflict-dot"));
    let status = if s.tun_busy() {
        Some(
            dot(6.0, p.accent)
                .key("tb-tun-busy-dot")
                .looping(BUSY_PULSE),
        )
    } else if s.tun_warning() {
        Some(dot(6.0, p.warn).key("tb-tun-warn-dot"))
    } else {
        None
    };
    let sys = cluster(
        "tb-sysproxy",
        "系统代理",
        proxy.is_ours(),
        conflict,
        UiState::toggle_system_proxy,
    );
    let tun = cluster(
        "tb-tun",
        "TUN",
        s.app.tun_status.is_active(),
        status,
        UiState::toggle_tun,
    );
    toolbar_item("tb-proxy-toggles", inline_row(12.0))
        .child(sys)
        .child(tun)
}

fn rate_columns(s: &UiState, p: &Palette, compact: bool) -> [El; 2] {
    let (gap, caption, value_size) = if compact {
        (2.0, sans(11.0, 400.0), 12.0)
    } else {
        (6.0, sans(12.0, 500.0), 21.0)
    };
    [
        ("下载", s.app.current_down_bps),
        ("上传", s.app.current_up_bps),
    ]
    .map(|(label, speed)| {
        let rate = format_rate_inline(speed);
        col()
            .grow(1.0)
            .gap(gap)
            .child(styled_text(label, caption, p.ink3))
            .child(styled_text(rate, mono(value_size, 500.0), p.ink))
    })
}

fn privacy_summary(s: &UiState, p: &Palette) -> El {
    let title = split_row(0.0)
        .child(styled_text("Meowoo", sans(21.0, 600.0), p.ink))
        .child(p.tonal("privacy-end", "退出隐私模式", |st| {
            st.dispatch(UiCommand::SetPrivacyMode(false));
        }));
    let route = s
        .app
        .update_restore_message()
        .unwrap_or_else(|| route_summary(s, || crate::state::has_leaf_nodes(&s.app)));
    let note = if s.privacy_unconfirmed {
        "当前窗口已遮蔽。尚未确认隐私偏好已保存，截图前请检查菜单栏。".to_owned()
    } else {
        let count = s.app.connections.connections.len();
        format!("{count} 条活跃连接 · 已隐藏地址、订阅、节点和消息详情")
    };
    let summary = col()
        .padding(24.0)
        .gap(18.0)
        .child(title)
        .child(styled_text(route, sans(14.0, 500.0), p.ink2).wrap())
        .child(row_strip(12.0).children(rate_columns(s, p, false)))
        .child(p.note(note).wrap())
        .in_page_card("privacy-summary", p)
        .max_w(600.0);
    col()
        .full_width("privacy-root")
        .h_full()
        .fill(p.win)
        .center()
        .padding(18.0)
        .child(summary)
}

fn route_summary(s: &UiState, has_nodes: impl FnOnce() -> bool) -> String {
    let status = if !s.app.core_is_serving() {
        s.app.core_status.status_label()
    } else if s.app.tun_status.is_active() {
        if s.app.system_proxy.is_ours() {
            "TUN 与系统代理已开启"
        } else {
            "TUN 已开启"
        }
    } else if s.app.system_proxy.is_ours() {
        "系统代理已开启"
    } else if s.app.system_proxy.other_app_endpoint().is_some() {
        "系统代理由其他应用管理"
    } else if s.app.settings.subscriptions.is_empty() && !has_nodes() {
        "未添加订阅 · 仅本地端口"
    } else {
        "仅本地端口 · 未接管系统流量"
    };
    format!("{status} · {}模式", s.app.mode.label())
}

fn toolbar(s: &UiState, p: &Palette, leaf_count: usize, group_count: usize) -> El {
    let dark = p.dark;
    let subtitle = match s.app.page {
        Page::Overview if s.app.update_restore == UpdateRestore::WaitingForPort => {
            "代理未启动".into()
        }
        Page::Overview if s.app.update_restore.is_active() => "正在确认代理状态".into(),
        Page::Overview if s.app.core_status.is_running() => route_summary(s, || leaf_count > 0),
        Page::Overview => s.app.core_status.status_label().into(),
        Page::Proxies if leaf_count == 0 => "尚未添加节点 · 流量全部直连".into(),
        Page::Proxies => format!("{group_count} 个策略组 · {leaf_count} 个节点"),
        Page::Connections if s.connections.paused => "已暂停更新".into(),
        Page::Connections => "实时更新".into(),
        Page::Stats => match s.app.stats.tab {
            StatsTab::Split => format!("分流统计 · 保留最近 {STATS_RETENTION_DAYS} 天"),
            StatsTab::Usage => "订阅用量 · 消耗与周期外推".into(),
        },
        Page::Rules => "自上而下匹配，命中第一条即停止".into(),
        Page::Dns => match s.app.settings.dns_strategy {
            meowoo_model::DnsConfigStrategy::Subscription => "跟随订阅 DNS".into(),
            meowoo_model::DnsConfigStrategy::Override => {
                format!("{} · 加密上游", s.app.settings.dns_mode.label())
            }
        },
        Page::Logs => "内核实时输出".into(),
        Page::Settings => String::new(),
    };

    let (label, key, glyph) = if dark {
        ("切换到浅色模式", "tb-icon-sun", &icons::SUN)
    } else {
        ("切换到深色模式", "tb-icon-moon", &icons::MOON)
    };
    let theme_icon = el()
        .key(key)
        .center()
        .transition(overlay_transition(Transition::scale(0.65)))
        .child(icon(glyph, 15.0).color(p.ink2));
    let theme = p
        .icon_button("tb-theme", label, 28.0)
        .hover(p.nav_active)
        .continuous_corners()
        .pressable(0.92)
        .on_press(move |st: &mut UiState| st.toggle_theme(dark))
        .child(theme_icon);
    let mut header = toolbar_item("tb-header", inline_row(10.0).flexible())
        .child(toolbar_item("tb-title", p.heading(s.app.page.title())));
    if !subtitle.is_empty() {
        header = header.child(toolbar_item(
            "tb-subtitle",
            p.note(subtitle).truncate_to_fit().shrink(),
        ));
    }
    let divider = || el().size(1.0, 20.0).fill(p.line2);
    let mut tb = full_row(10.0)
        .key("toolbar")
        .h(TOOLBAR_HEIGHT)
        .px(24.0)
        .fill(p.win.alpha(p.toolbar_alpha()))
        .bottom_divider(p)
        .window_drag()
        .child(header)
        .child(mode_switch(s.app.mode, false, p).motion(Spring::NONE))
        .child(divider())
        .child(proxy_toggles(s, p))
        .child(divider())
        .child(toolbar_item("tb-appearance", inline_row(4.0)).child(theme));
    if !p.translucent {
        tb = tb.backdrop_blur(10.0);
    }
    tb
}
