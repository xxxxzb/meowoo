//! Main window shell: 224pt sidebar + 52pt toolbar + scrollable content + drawer + toast.

#[cfg(test)]
use std::cell::Cell;

use meowoo_model::format::{format_count, format_rate_inline, format_uptime};
use meowoo_model::{
    AppUpdateStatus, CoreStatus, HelperServiceState, OutboundMode, Page, STATS_RETENTION_DAYS,
    StatsTab, TunStatus, UiCommand, WindowMaterial,
};
use rune::{
    Cursor, Cx, El, LoopSpec, MotionIntent, ScrollSpec, Spring, SystemMaterial, Transition, Tx,
    col, el, icon, memo, row, text,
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

use crate::icons;
use crate::menubar;
use crate::pages;
use crate::state::UiState;
use crate::theme::{Palette, SIDEBAR_WIDTH, TOOLBAR_HEIGHT, mono, motion, sans};
use crate::widgets::{
    brand_mark, seg_container, seg_item, switch_control, sysproxy_takeover_card, toast_card,
};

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
    if s.menubar_only {
        return el()
            .key("menubar-scene-root")
            .w_full()
            .h_full()
            .fill(p.win)
            .hover_motion_within(motion::HOVER_IN, motion::HOVER_OUT)
            .center()
            .child(menubar::flyout_card(s, &p));
    }

    let content_size = cx.layout_size("content-scroll").unwrap_or([1056.0, 768.0]);
    let content_w = content_size[0];
    let content_h = content_size[1];

    let page_body = match s.app.page {
        Page::Overview => pages::overview::view(s, &p),
        Page::Proxies => pages::proxies::view(s, &p, content_w, content_h),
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
    let content_area = if self_scrolling_list_page {
        col()
            .key("content-scroll")
            .grow(1.0)
            .w_full()
            .min_h(0.0)
            .child(
                el().key(format!("page-{:?}", s.app.page))
                    .w_full()
                    .h_full()
                    .min_h(0.0)
                    .padding(24.0)
                    .transition(Transition::blur_replace().springs(motion::PAGE_SPRINGS))
                    .child(page_body),
            )
    } else {
        col()
            .key("content-scroll")
            .grow(1.0)
            .w_full()
            .min_h(0.0)
            .scroll(ScrollSpec {
                stick_bottom: false,
            })
            .child(
                el().key(format!("page-{:?}", s.app.page))
                    .w_full()
                    .padding(24.0)
                    .transition(Transition::blur_replace().springs(motion::PAGE_SPRINGS))
                    .child(page_body),
            )
    };

    let modal_blur = s.app.page == Page::Stats && s.stats_config_modal_open;
    let content_area = if is_translucent {
        content_area.fill(p.win.alpha(p.canvas_alpha()))
    } else {
        content_area
    };
    let content_area = if modal_blur {
        content_area.dim(if dark { 0.84 } else { 0.90 })
    } else {
        content_area
    };

    let mut main_col = col()
        .grow(1.0)
        .h_full()
        .min_w(0.0)
        .min_h(0.0)
        .child(toolbar(s, &p, dark))
        .child(content_area);
    if !is_translucent {
        main_col = main_col.fill(p.win);
    }

    let stage = row()
        .key("window-stage")
        .w_full()
        .h_full()
        .blur(if modal_blur { 4.0 } else { 0.0 })
        .blur_motion(motion::SURFACE)
        .child(sidebar(s, &p))
        .child(main_col);

    // Full-window native material sits once behind the Metal layer (1 slot of MAX_NATIVE_MATERIALS),
    // letting sidebar, toolbar, canvas, and cards compose a seamless four-tier translucent hierarchy.
    let mut root = row()
        .key("window-root")
        .w_full()
        .h_full()
        .fill(p.win)
        .hover_motion_within(motion::HOVER_IN, motion::HOVER_OUT);
    root = match window_material {
        WindowMaterial::Solid => root,
        WindowMaterial::Glass => root.system_material(SystemMaterial::Glass),
    };
    root = root.child(stage);

    // Connection slide-over drawer with click-to-dismiss scrim
    if s.app.page == Page::Connections
        && let Some(drawer) = pages::connections::detail_drawer(s, &p)
    {
        root = root.child(
            el().absolute(SIDEBAR_WIDTH, TOOLBAR_HEIGHT)
                .w_full()
                .h_full()
                .pr(SIDEBAR_WIDTH)
                .pb(TOOLBAR_HEIGHT)
                .child(
                    row()
                        .w_full()
                        .h_full()
                        .child(
                            el().key("drawer-scrim")
                                .grow(1.0)
                                .h_full()
                                .fill(p.shadow_color(if p.dark { 0.45 } else { 0.18 }))
                                .on_press(|st: &mut UiState| {
                                    st.app.selected_conn_id = None;
                                }),
                        )
                        .child(drawer),
                ),
        );
    }

    // Stats usage estimation config modal (scrims avoid macOS traffic lights in top-left 84x46pt; Esc handled in on_key)
    if s.app.page == Page::Stats && s.stats_config_modal_open {
        root = root
            .child(
                el().key("stats-modal-scrim-top")
                    .pin(Some(84.0), Some(0.0), Some(0.0), None)
                    .h(46.0)
                    .fill(p.shadow_color(if p.dark { 0.48 } else { 0.20 }))
                    .on_press(|st: &mut UiState| st.close_stats_usage_modal()),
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

    if s.app.page == Page::Settings
        && let Some(dialog) = pages::settings::delete_confirmation(s, &p)
    {
        root = root.child(dialog);
    }
    root.on_drop_files(crate::on_drop_files)
}

const NAV_ITEM_HEIGHT: f32 = 34.0;
const NAV_ITEM_GAP: f32 = 2.0;
const NAV_SECTION_HEIGHT: f32 = 34.0;
const NAV_INDICATOR_WIDTH: f32 = 2.5;
const NAV_INDICATOR_HEIGHT: f32 = 16.0;
const NAV_INDICATOR_TOP_OFFSET: f32 = (NAV_ITEM_HEIGHT - NAV_INDICATOR_HEIGHT) * 0.5;

fn nav_item_y(page: Page) -> f32 {
    let slot = match page {
        Page::Overview => 0,
        Page::Proxies => 1,
        Page::Connections => 2,
        Page::Stats => 3,
        // Slot 4 is the "工具" section header (NAV_SECTION_HEIGHT == NAV_ITEM_HEIGHT).
        Page::Rules => 5,
        Page::Dns => 6,
        Page::Logs => 7,
        // Slot 8 is the "偏好" section header (NAV_SECTION_HEIGHT == NAV_ITEM_HEIGHT).
        Page::Settings => 9,
    };
    slot as f32 * (NAV_ITEM_HEIGHT + NAV_ITEM_GAP)
}

fn open_app_update_settings(st: &mut UiState, tx: &mut Tx) {
    st.go(Page::Settings);
    tx.scroll_center(pages::settings::APP_UPDATE_ROW_KEY);
}

fn sidebar_update_pill_key(status: &AppUpdateStatus) -> (u8, &str) {
    match status {
        AppUpdateStatus::ReadyToRestart { version, .. } => (1, version.as_str()),
        AppUpdateStatus::ManualDownloadRequired { version, .. } => (2, version.as_str()),
        _ => (0, ""),
    }
}

fn sidebar(s: &UiState, p: &Palette) -> El {
    let version = (
        (p.dark, p.translucent, p.appearance_matched),
        s.app.page,
        (
            s.app.proxies.leaf_node_count(),
            s.app.connections.connections.len(),
            s.app.rules.rules.len(),
        ),
        (
            std::mem::discriminant(&s.app.core_status),
            s.app.core_status_label(),
        ),
        (
            s.app.uptime_secs,
            s.app.current_down_bps,
            s.app.current_up_bps,
        ),
        sidebar_update_pill_key(&s.app.app_update),
    );
    memo("sidebar-panel", version, || sidebar_inner(s, p))
}

fn sidebar_inner(s: &UiState, p: &Palette) -> El {
    #[cfg(test)]
    SIDEBAR_BUILDS.with(|c| c.set(c.get() + 1));
    let nav_btn = |page: Page, ic: &'static rune::Icon, badge: Option<String>| {
        let active = s.app.page == page;
        let mut r = row()
            .key(format!("nav-{page:?}"))
            .w_full()
            .h(NAV_ITEM_HEIGHT)
            .px(10.0)
            .radius(6.0)
            .continuous_corners()
            .items_center()
            .gap(10.0)
            .motion(motion::CONTROL)
            .hover_motion(motion::HOVER_IN, motion::HOVER_OUT)
            .press_scale(0.98)
            .cursor(Cursor::Pointer)
            .on_press(move |st: &mut UiState| st.go(page))
            .child(icon(ic, 16.0).color(if active { p.accent } else { p.ink2 }))
            .child(
                text(page.title())
                    .font(sans(13.0, 500.0))
                    .color(if active { p.ink } else { p.ink2 })
                    .grow(1.0),
            );
        if let Some(b) = badge {
            r = r.child(text(b).font(mono(11.0, 400.0)).color(p.ink3));
        }
        if !active {
            r = r.hover(p.nav_hover);
        }
        r
    };

    let nav_section = |label: &'static str| {
        el().w_full()
            .h(NAV_SECTION_HEIGHT)
            .pt(14.0)
            .pb(6.0)
            .pl(10.0)
            .child(text(label).font(sans(11.0, 400.0)).color(p.ink3))
    };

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
        .key("nav-active-bg")
        .w_full()
        .h(NAV_ITEM_HEIGHT)
        .radius(6.0)
        .continuous_corners()
        .fill(p.nav_active)
        .absolute(0.0, nav_item_y(s.app.page))
        .motion(motion::INDICATOR)
        .a11y_hidden()
        .child(bar);

    let leaf_count = s.app.proxies.leaf_node_count();
    let conn_count = s.app.connections.connections.len();
    let rule_count = s.app.rules.rules.len();

    let nav_group = col()
        .key("sidebar-nav")
        .w_full()
        .gap(NAV_ITEM_GAP)
        .child(active_pill)
        .child(nav_btn(Page::Overview, &icons::OVERVIEW, None))
        .child(nav_btn(
            Page::Proxies,
            &icons::PROXIES,
            (leaf_count > 0).then(|| format_count(leaf_count as u64)),
        ))
        .child(nav_btn(
            Page::Connections,
            &icons::CONNECTIONS,
            (conn_count > 0).then(|| format_count(conn_count as u64)),
        ))
        .child(nav_btn(Page::Stats, &icons::STATS, None))
        .child(nav_section("工具"))
        .child(nav_btn(
            Page::Rules,
            &icons::RULES,
            (rule_count > 0).then(|| format_count(rule_count as u64)),
        ))
        .child(nav_btn(Page::Dns, &icons::DNS, None))
        .child(nav_btn(Page::Logs, &icons::LOGS, None))
        .child(nav_section("偏好"))
        .child(nav_btn(Page::Settings, &icons::SETTINGS, None));

    let dot_color = match &s.app.core_status {
        CoreStatus::Running { .. } => p.good,
        CoreStatus::Starting { .. }
        | CoreStatus::Backoff { .. }
        | CoreStatus::Upgrading { .. }
        | CoreStatus::RollingBack { .. } => p.warn,
        CoreStatus::GaveUp { .. } => p.bad,
        CoreStatus::Stopped => p.ink3,
    };

    let core_busy = s.app.update_restore.is_active()
        || matches!(
            s.app.core_status,
            CoreStatus::Starting { .. }
                | CoreStatus::Backoff { .. }
                | CoreStatus::Upgrading { .. }
                | CoreStatus::RollingBack { .. }
        );
    let mut core_dot = el().size(6.0, 6.0).radius(3.0).fill(dot_color);
    if core_busy {
        core_dot = core_dot.looping(LoopSpec::opacity(1.1, 0.0, 0.30, 1.0));
    }

    let (core_top, core_bot) = p.sidebar_card_surface_colors();
    let core_card = col()
        .w_full()
        .padding(12.0)
        .gap(10.0)
        .radius(10.0)
        .continuous_corners()
        .gradient(core_top, core_bot)
        .border_gradient(1.0, p.card_top_border(), p.line)
        .box_shadow(rune::Shadow {
            x: 0.0,
            y: 1.0,
            blur: 0.0,
            spread: 0.0,
            color: p.card_top_highlight(),
            inset: true,
        })
        .child(
            row()
                .w_full()
                .items_center()
                .gap(8.0)
                .child(core_dot)
                .child(
                    text(s.app.core_status_label())
                        .font(sans(12.0, 400.0))
                        .color(p.ink2)
                        .grow(1.0),
                )
                .child(
                    text(format_uptime(s.app.uptime_secs))
                        .font(mono(11.0, 400.0))
                        .color(p.ink3),
                ),
        )
        .child(
            row()
                .w_full()
                .pt(10.0)
                .border_sides([1.0, 0.0, 0.0, 0.0], p.line)
                .gap(8.0)
                .instant_changes()
                .motion_intent(MotionIntent::STEP)
                .child(
                    col()
                        .grow(1.0)
                        .gap(2.0)
                        .child(text("下载").font(sans(11.0, 400.0)).color(p.ink3))
                        .child(
                            text(format_rate_inline(s.app.current_down_bps))
                                .font(mono(12.0, 500.0))
                                .color(p.ink),
                        ),
                )
                .child(
                    col()
                        .grow(1.0)
                        .gap(2.0)
                        .child(text("上传").font(sans(11.0, 400.0)).color(p.ink3))
                        .child(
                            text(format_rate_inline(s.app.current_up_bps))
                                .font(mono(12.0, 500.0))
                                .color(p.ink),
                        ),
                ),
        );

    let update_pill = match &s.app.app_update {
        AppUpdateStatus::ReadyToRestart { version, .. } => Some(
            row()
                .key("sb-app-update-pill")
                .w_full()
                .h(32.0)
                .px(10.0)
                .mb(8.0)
                .gap(8.0)
                .radius(8.0)
                .continuous_corners()
                .items_center()
                .fill(p.accent_soft)
                .border(1.0, p.accent_line)
                .hover(p.nav_active)
                .hover_motion(motion::HOVER_IN, motion::HOVER_OUT)
                .press_scale(0.97)
                .transition(
                    Transition::offset(0.0, 8.0)
                        .combined(Transition::opacity())
                        .springs(motion::OVERLAY_SPRINGS),
                )
                .cursor(Cursor::Pointer)
                .on_press_tx(open_app_update_settings)
                .child(
                    el().size(6.0, 6.0)
                        .radius(3.0)
                        .fill(p.accent_fill)
                        .looping(LoopSpec::opacity(1.6, 0.0, 0.35, 1.0)),
                )
                .child(
                    text(format!("v{version} 更新就绪"))
                        .font(sans(12.0, 500.0))
                        .color(p.accent_text)
                        .truncate()
                        .grow(1.0)
                        .min_w(0.0),
                )
                .child(icon(&icons::CHEVRON_RIGHT, 12.0).color(p.accent_text)),
        ),
        AppUpdateStatus::ManualDownloadRequired { version, .. } => Some(
            row()
                .key("sb-app-update-pill")
                .w_full()
                .h(32.0)
                .px(10.0)
                .mb(8.0)
                .gap(8.0)
                .radius(8.0)
                .items_center()
                .fill(p.warn_soft)
                .border(1.0, p.warn.alpha(0.45))
                .hover(p.nav_active)
                .cursor(Cursor::Pointer)
                .on_press_tx(open_app_update_settings)
                .child(el().size(6.0, 6.0).radius(3.0).fill(p.warn))
                .child(
                    text(format!("发现新版本 v{version}"))
                        .font(sans(12.0, 500.0))
                        .color(p.warn_ink)
                        .truncate()
                        .grow(1.0)
                        .min_w(0.0),
                )
                .child(icon(&icons::CHEVRON_RIGHT, 12.0).color(p.warn_ink)),
        ),
        _ => None,
    };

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
            row()
                .w_full()
                .px(8.0)
                .pt(6.0)
                .pb(16.0)
                .items_center()
                .gap(10.0)
                .child(brand_mark(p, 28.0))
                .child(text("Meowoo").font(sans(15.0, 600.0)).color(p.ink)),
        )
        .child(nav_group)
        .child(el().grow(1.0));
    if let Some(pill_el) = update_pill {
        side = side.child(pill_el);
    }
    side.child(core_card)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ToolbarTunDot {
    None,
    Busy,
    Warn,
}

fn toolbar_tun_dot(tun_status: &TunStatus, helper_service: HelperServiceState) -> ToolbarTunDot {
    if tun_status.is_busy() || helper_service.is_busy() {
        ToolbarTunDot::Busy
    } else if matches!(
        tun_status,
        TunStatus::BlockedByOther { .. } | TunStatus::HelperVersionMismatch { .. }
    ) {
        ToolbarTunDot::Warn
    } else {
        ToolbarTunDot::None
    }
}

fn proxy_toggles(s: &UiState, p: &Palette) -> El {
    let sys_on = s.app.system_proxy.is_ours();
    let sys_other = s.app.system_proxy.other_app_endpoint().is_some();

    let mut sysproxy_cluster = row()
        .key("tb-sysproxy-cluster")
        .items_center()
        .gap(6.0)
        .motion(Spring::NONE);
    if sys_other {
        sysproxy_cluster = sysproxy_cluster.child(
            el().key("tb-sysproxy-conflict-dot")
                .size(6.0, 6.0)
                .radius(3.0)
                .fill(p.warn)
                .motion(Spring::NONE),
        );
    }
    sysproxy_cluster = sysproxy_cluster
        .child(
            text("系统代理")
                .key("tb-sysproxy-label")
                .font(sans(12.0, 500.0))
                .color(p.ink2)
                .motion(Spring::NONE),
        )
        .child(
            el().key("tb-sysproxy-slot")
                .motion(Spring::NONE)
                .child(switch_control("tb-sysproxy", sys_on, false, p, |st| {
                    st.dispatch(UiCommand::ToggleSystemProxy);
                })),
        );

    let tun_on = s.app.tun_status.is_active();
    let tun_dot = toolbar_tun_dot(&s.app.tun_status, s.app.helper_service);

    let mut tun_cluster = row()
        .key("tb-tun-cluster")
        .items_center()
        .gap(6.0)
        .motion(Spring::NONE);
    match tun_dot {
        ToolbarTunDot::Warn => {
            tun_cluster = tun_cluster.child(
                el().key("tb-tun-warn-dot")
                    .size(6.0, 6.0)
                    .radius(3.0)
                    .fill(p.warn)
                    .motion(Spring::NONE),
            );
        }
        ToolbarTunDot::Busy => {
            tun_cluster = tun_cluster.child(
                el().key("tb-tun-busy-dot")
                    .size(6.0, 6.0)
                    .radius(3.0)
                    .fill(p.accent)
                    .looping(LoopSpec::opacity(1.1, 0.0, 0.30, 1.0))
                    .motion(Spring::NONE),
            );
        }
        ToolbarTunDot::None => {}
    }
    tun_cluster = tun_cluster
        .child(
            text("TUN")
                .key("tb-tun-label")
                .font(sans(12.0, 500.0))
                .color(p.ink2)
                .motion(Spring::NONE),
        )
        .child(
            el().key("tb-tun-slot")
                .motion(Spring::NONE)
                .child(switch_control("tb-tun", tun_on, false, p, |st| {
                    if !st.app.tun_status.is_busy() && !st.app.helper_service.is_busy() {
                        st.dispatch(UiCommand::ToggleTun);
                    }
                })),
        );

    row()
        .key("tb-proxy-toggles")
        .items_center()
        .gap(12.0)
        .motion(Spring::NONE)
        .child(sysproxy_cluster)
        .child(tun_cluster)
}

fn privacy_summary(s: &UiState, p: &Palette) -> El {
    let rate = |label: &str, speed| {
        col()
            .grow(1.0)
            .gap(6.0)
            .child(text(label).font(sans(12.0, 500.0)).color(p.ink3))
            .child(
                text(format_rate_inline(speed))
                    .font(mono(21.0, 500.0))
                    .color(p.ink),
            )
    };
    col()
        .key("privacy-root")
        .w_full()
        .h_full()
        .fill(p.win)
        .center()
        .padding(18.0)
        .child(
            crate::widgets::card(p)
                .key("privacy-summary")
                .w_full()
                .padding(24.0)
                .gap(18.0)
                .child(
                    row()
                        .w_full()
                        .items_center()
                        .justify_between()
                        .child(text("Meowoo").font(sans(21.0, 600.0)).color(p.ink))
                        .child(crate::widgets::button_tonal(
                            "privacy-end",
                            None,
                            "退出隐私模式",
                            p,
                            |st| {
                                st.dispatch(UiCommand::SetPrivacyMode(false));
                            },
                        )),
                )
                .child(
                    text(format!("{} · {}模式", route_status(s), s.app.mode.label()))
                        .font(sans(14.0, 500.0))
                        .color(p.ink2)
                        .wrap(),
                )
                .child(
                    row()
                        .w_full()
                        .gap(12.0)
                        .child(rate("下载", s.app.current_down_bps))
                        .child(rate("上传", s.app.current_up_bps)),
                )
                .child(
                    text(if s.privacy_unconfirmed {
                        "当前窗口已遮蔽。尚未确认隐私偏好已保存，截图前请检查菜单栏。".to_owned()
                    } else {
                        format!(
                            "{} 条活跃连接 · 已隐藏地址、订阅、节点和消息详情",
                            s.app.connections.connections.len()
                        )
                    })
                    .font(sans(12.0, 400.0))
                    .color(p.ink3)
                    .wrap(),
                )
                .into_el()
                .max_w(600.0),
        )
}

pub(crate) fn route_status(s: &UiState) -> &'static str {
    if !s.app.core_is_serving() {
        return s.app.core_status.status_label();
    }
    if s.app.tun_status.is_active() {
        if s.app.system_proxy.is_ours() {
            "TUN 与系统代理已开启"
        } else {
            "TUN 已开启"
        }
    } else if s.app.system_proxy.is_ours() {
        "系统代理已开启"
    } else if s.app.system_proxy.other_app_endpoint().is_some() {
        "系统代理由其他应用管理"
    } else if s.app.settings.subscriptions.is_empty() && s.app.proxies.leaf_node_count() == 0 {
        "未添加订阅 · 仅本地端口"
    } else {
        "仅本地端口 · 未接管系统流量"
    }
}

fn toolbar(s: &UiState, p: &Palette, dark: bool) -> El {
    let subtitle = match s.app.page {
        Page::Overview => {
            if s.app.update_restore == meowoo_model::UpdateRestore::WaitingForPort {
                "端口释放后将自动恢复".into()
            } else if s.app.update_restore.is_active() {
                "正在确认代理状态".into()
            } else if s.app.core_status.is_running() {
                format!("{} · {}模式", route_status(s), s.app.mode.label())
            } else {
                s.app.core_status.status_label().into()
            }
        }
        Page::Proxies => {
            let leaf_count = s.app.proxies.leaf_node_count();
            if leaf_count == 0 {
                "尚未添加节点 · 流量全部直连".into()
            } else {
                format!(
                    "{} 个策略组 · {} 个节点",
                    s.app.proxies.visible_groups().len(),
                    leaf_count
                )
            }
        }
        Page::Connections => {
            if s.app.conn_paused {
                "已暂停更新".into()
            } else {
                "实时更新".into()
            }
        }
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

    let mode_seg = seg_container(
        "main:mode-seg",
        p,
        vec![
            seg_item(
                "tb-rule",
                "规则",
                s.app.mode == OutboundMode::Rule,
                p,
                |st| {
                    st.set_mode(OutboundMode::Rule);
                },
            ),
            seg_item(
                "tb-global",
                "全局",
                s.app.mode == OutboundMode::Global,
                p,
                |st| {
                    st.set_mode(OutboundMode::Global);
                },
            ),
            seg_item(
                "tb-direct",
                "直连",
                s.app.mode == OutboundMode::Direct,
                p,
                |st| {
                    st.set_mode(OutboundMode::Direct);
                },
            ),
        ],
    )
    .motion(Spring::NONE);

    let proxy_toggles = if let Some(message) = s.app.update_restore_message() {
        row()
            .key("tb-update-restore")
            .items_center()
            .gap(8.0)
            .child(
                el().size(6.0, 6.0)
                    .radius(3.0)
                    .fill(p.accent)
                    .looping(LoopSpec::opacity(1.1, 0.0, 0.30, 1.0)),
            )
            .child(text(message).font(sans(12.0, 500.0)).color(p.ink2))
    } else {
        proxy_toggles(s, p)
    };

    let appearance_cluster = row()
        .key("tb-appearance")
        .items_center()
        .gap(4.0)
        .motion(Spring::NONE)
        .child(
            el().key("tb-theme")
                .role("button")
                .label(if dark {
                    "切换到浅色模式"
                } else {
                    "切换到深色模式"
                })
                .size(28.0, 28.0)
                .radius(7.0)
                .continuous_corners()
                .hover(p.nav_active)
                .hover_motion(motion::HOVER_IN, motion::HOVER_OUT)
                .press_scale(0.92)
                .cursor(Cursor::Pointer)
                .center()
                .on_press(move |st: &mut UiState| st.toggle_theme(dark))
                .child(
                    el().key(if dark { "tb-icon-sun" } else { "tb-icon-moon" })
                        .center()
                        .transition(
                            Transition::scale(0.65)
                                .combined(Transition::opacity())
                                .springs(motion::OVERLAY_SPRINGS),
                        )
                        .child(
                            icon(if dark { &icons::SUN } else { &icons::MOON }, 15.0).color(p.ink2),
                        ),
                ),
        );

    let mut header = row()
        .key("tb-header")
        .grow(1.0)
        .min_w(0.0)
        .items_center()
        .gap(10.0)
        .motion(Spring::NONE)
        .child(
            text(s.app.page.title())
                .key("tb-title")
                .font(sans(15.0, 600.0))
                .color(p.ink)
                .motion(Spring::NONE),
        );
    if !subtitle.is_empty() {
        header = header.child(
            text(subtitle)
                .key("tb-subtitle")
                .font(sans(12.0, 400.0))
                .color(p.ink3)
                .truncate()
                .shrink()
                .min_w(0.0)
                .motion(Spring::NONE),
        );
    }

    let mut tb = row()
        .key("toolbar")
        .w_full()
        .h(TOOLBAR_HEIGHT)
        .px(24.0)
        .gap(10.0)
        .items_center()
        .fill(p.win.alpha(p.toolbar_alpha()))
        .border_sides([0.0, 0.0, 1.0, 0.0], p.line)
        .window_drag()
        .child(header)
        .child(mode_seg)
        .child(el().size(1.0, 20.0).fill(p.line2))
        .child(proxy_toggles)
        .child(el().size(1.0, 20.0).fill(p.line2))
        .child(appearance_cluster);
    if !p.translucent {
        tb = tb.backdrop_blur(10.0);
    }
    tb
}
