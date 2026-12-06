//! Main window shell: 224pt sidebar + 52pt toolbar + scrollable content + drawer + toast.

use meowoo_model::format::{format_count, format_rate_inline, format_uptime};
use meowoo_model::{
    AppUpdateStatus, ColorTheme, CompatibilityStatus, CoreStatus, HelperServiceState, OutboundMode,
    Page, STATS_RETENTION_DAYS, StatsTab, TunStatus, UiCommand,
};
use rune::{Cursor, Cx, El, MotionIntent, ScrollSpec, Spring, col, el, icon, row, text};

use crate::icons;
use crate::menubar;
use crate::pages;
use crate::state::UiState;
use crate::theme::{Palette, SIDEBAR_WIDTH, TOOLBAR_HEIGHT, mono, motion, sans};
use crate::widgets::{
    brand_mark, seg_container, seg_item, switch_control, sysproxy_takeover_card, toast_card,
};

pub fn view(s: &UiState, cx: &mut Cx<UiState>) -> El {
    let dark = s.resolve_dark(cx.system_dark());
    let p = Palette::resolve(s.app.settings.color_theme, dark);
    cx.foreground(p.ink);

    if s.menubar_only {
        return el()
            .key("menubar-scene-root")
            .w_full()
            .h_full()
            .fill(p.win)
            .center()
            .child(menubar::flyout_card(s, p));
    }

    let content_size = cx.layout_size("content-scroll").unwrap_or([1056.0, 768.0]);
    let content_w = content_size[0];
    let content_h = content_size[1];

    let page_body = match s.app.page {
        Page::Overview => pages::overview::view(s, p),
        Page::Proxies => pages::proxies::view(s, p, content_w, content_h),
        Page::Connections => pages::connections::view(s, p),
        Page::Stats => pages::stats::view(s, p, content_w),
        Page::Rules => pages::rules::view(s, p, content_w),
        Page::Dns => pages::dns::view(s, p),
        Page::Logs => pages::logs::view(s, p),
        Page::Settings => pages::settings::view(s, p),
    };

    // Pages that manage their own bounded `El::clip_fade` list viewport sit inside a non-scrolling
    // flex container so Rune never nests two vertical scroll viewports (avoiding wheel trapping).
    let self_scrolling_list_page =
        matches!(s.app.page, Page::Connections | Page::Logs | Page::Rules);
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
                    .child(page_body),
            )
    };

    let mut main_col = col().grow(1.0).h_full().min_w(0.0).min_h(0.0);
    if p.multi_pastel {
        // Restrained multi-pastel ambient glow behind the toolbar & upper canvas.
        let top_a = if p.dark { 0.11 } else { 0.16 };
        let side_a = if p.dark { 0.09 } else { 0.14 };
        main_col = main_col
            .child(
                el().pin(Some(0.0), Some(0.0), Some(0.0), None)
                    .h(240.0)
                    .radial_gradient(
                        [0.16, 0.0],
                        [460.0, 210.0],
                        [
                            (0.0, p.aura_stops[0].alpha(top_a)),
                            (0.55, p.aura_stops[0].alpha(top_a * 0.35)),
                            (1.0, p.aura_stops[0].alpha(0.0)),
                        ],
                    ),
            )
            .child(
                el().pin(Some(0.0), Some(0.0), Some(0.0), None)
                    .h(240.0)
                    .radial_gradient(
                        [0.52, 0.0],
                        [420.0, 190.0],
                        [
                            (0.0, p.aura_stops[1].alpha(side_a)),
                            (0.55, p.aura_stops[1].alpha(side_a * 0.30)),
                            (1.0, p.aura_stops[1].alpha(0.0)),
                        ],
                    ),
            )
            .child(
                el().pin(Some(0.0), Some(0.0), Some(0.0), None)
                    .h(260.0)
                    .radial_gradient(
                        [0.92, 0.05],
                        [440.0, 230.0],
                        [
                            (0.0, p.aura_stops[2].alpha(top_a)),
                            (0.55, p.aura_stops[2].alpha(top_a * 0.35)),
                            (1.0, p.aura_stops[2].alpha(0.0)),
                        ],
                    ),
            );
    }
    let main_col = main_col.child(toolbar(s, p, dark)).child(content_area);

    let mut root = row()
        .key("window-root")
        .w_full()
        .h_full()
        .fill(p.win)
        .child(sidebar(s, p))
        .child(main_col);

    // Connection slide-over drawer with click-to-dismiss scrim
    if s.app.page == Page::Connections
        && let Some(drawer) = pages::connections::detail_drawer(s, p)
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
            .child(pages::stats::usage_config_modal(s, p));
    }

    // Floating single-slot notice (takeover confirmation stays at bottom-right and takes precedence;
    // global toast sits bottom-center of the main content area so right-aligned controls stay clear
    // even at the 960x640 minimum window size).
    if let Some(takeover) = sysproxy_takeover_card(s, p) {
        root = root.child(el().pin(None, None, Some(20.0), Some(20.0)).child(takeover));
    } else if let Some(toast) = toast_card(s, p) {
        root = root.child(
            el().pin(Some(SIDEBAR_WIDTH), None, Some(0.0), Some(20.0))
                .child(row().w_full().justify_center().child(toast)),
        );
    }

    // Lightweight toolbar theme-preset popover (scrims avoid macOS traffic lights in top-left 84x46pt; Esc handled in on_key)
    if s.theme_popover_open {
        root = root
            .child(
                el().key("theme-popover-scrim")
                    .pin(Some(0.0), Some(46.0), Some(0.0), Some(0.0))
                    .on_press(|st: &mut UiState| {
                        st.theme_popover_open = false;
                    }),
            )
            .child(
                el().key("theme-popover-scrim-top")
                    .pin(Some(84.0), Some(0.0), Some(0.0), None)
                    .h(46.0)
                    .on_press(|st: &mut UiState| {
                        st.theme_popover_open = false;
                    }),
            )
            .child(theme_preset_popover(s, p, dark));
    }

    root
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

fn sidebar(s: &UiState, p: Palette) -> El {
    let ver = s.app.core_version_display();
    let ver_label = match s.app.core_compatibility {
        CompatibilityStatus::UnverifiedHigher => format!("meow-rs {ver} · 未验证"),
        _ => format!("meow-rs {ver}"),
    };

    let nav_btn = |page: Page, ic: &'static rune::Icon, badge: Option<String>| {
        let active = s.app.page == page;
        let mut r = row()
            .key(format!("nav-{page:?}"))
            .w_full()
            .h(NAV_ITEM_HEIGHT)
            .px(10.0)
            .radius(6.0)
            .items_center()
            .gap(10.0)
            .motion(motion::CONTROL)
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
    let mut bar = el()
        .key("nav-active-indicator")
        .size(NAV_INDICATOR_WIDTH, NAV_INDICATOR_HEIGHT)
        .radius(NAV_INDICATOR_WIDTH * 0.5)
        .absolute(0.0, NAV_INDICATOR_TOP_OFFSET)
        .a11y_hidden();
    bar = if p.multi_pastel {
        bar.gradient(p.accent_grad_start, p.accent_grad_end)
    } else {
        bar.fill(p.accent_fill)
    };
    let active_pill = el()
        .key("nav-active-bg")
        .w_full()
        .h(NAV_ITEM_HEIGHT)
        .radius(6.0)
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

    let core_card = col()
        .w_full()
        .padding(12.0)
        .gap(10.0)
        .radius(10.0)
        .fill(p.card_top)
        .border(1.0, p.line)
        .child(
            row()
                .w_full()
                .items_center()
                .gap(8.0)
                .child(el().size(6.0, 6.0).radius(3.0).fill(dot_color))
                .child(
                    text(s.app.core_status.status_label())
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
                .items_center()
                .fill(p.accent_soft)
                .border(1.0, p.accent_line)
                .hover(p.nav_active)
                .cursor(Cursor::Pointer)
                .on_press(|st: &mut UiState| st.go(Page::Settings))
                .child(el().size(6.0, 6.0).radius(3.0).fill(p.accent_fill))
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
                .on_press(|st: &mut UiState| st.go(Page::Settings))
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
        .w(SIDEBAR_WIDTH)
        .h_full()
        .px(12.0)
        .pb(12.0)
        .gradient(p.side_top, p.side_bot)
        .border_sides([0.0, 1.0, 0.0, 0.0], p.line);
    if p.multi_pastel {
        let a_top = if p.dark { 0.12 } else { 0.18 };
        let a_bot = if p.dark { 0.09 } else { 0.15 };
        side = side
            .child(
                el().pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                    .radial_gradient(
                        [0.20, 0.06],
                        [240.0, 260.0],
                        [
                            (0.0, p.aura_stops[0].alpha(a_top)),
                            (0.65, p.aura_stops[0].alpha(a_top * 0.25)),
                            (1.0, p.aura_stops[0].alpha(0.0)),
                        ],
                    ),
            )
            .child(
                el().pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                    .radial_gradient(
                        [0.25, 0.92],
                        [220.0, 240.0],
                        [
                            (0.0, p.aura_stops[2].alpha(a_bot)),
                            (0.65, p.aura_stops[2].alpha(a_bot * 0.25)),
                            (1.0, p.aura_stops[2].alpha(0.0)),
                        ],
                    ),
            );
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
                .child(
                    col()
                        .gap(1.0)
                        .child(text("Meowoo").font(sans(15.0, 600.0)).color(p.ink))
                        .child(text(ver_label).font(sans(11.0, 400.0)).color(p.ink3)),
                ),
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

fn toolbar(s: &UiState, p: Palette, dark: bool) -> El {
    let subtitle = match s.app.page {
        Page::Overview => {
            if s.app.core_status.is_running() {
                format!("一切正常 · {}模式运行中", s.app.mode.label())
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

    let proxy_toggles = row()
        .key("tb-proxy-toggles")
        .items_center()
        .gap(12.0)
        .motion(Spring::NONE)
        .child(sysproxy_cluster)
        .child(tun_cluster);

    let mut preset_btn = el()
        .key("tb-theme-preset")
        .size(28.0, 28.0)
        .radius(7.0)
        .hover(p.nav_active)
        .cursor(Cursor::Pointer)
        .center()
        .on_press(|st: &mut UiState| {
            st.theme_popover_open = !st.theme_popover_open;
        })
        .child(icon(&icons::PALETTE, 15.0).color(if s.theme_popover_open {
            p.accent
        } else {
            p.ink2
        }));
    if s.theme_popover_open {
        preset_btn = preset_btn.fill(p.accent_soft).border(1.0, p.accent_line);
    }

    let appearance_cluster = row()
        .key("tb-appearance")
        .items_center()
        .gap(4.0)
        .motion(Spring::NONE)
        .child(preset_btn)
        .child(
            el().key("tb-theme")
                .size(28.0, 28.0)
                .radius(7.0)
                .hover(p.nav_active)
                .cursor(Cursor::Pointer)
                .center()
                .on_press(move |st: &mut UiState| st.toggle_theme(dark))
                .child(icon(if dark { &icons::SUN } else { &icons::MOON }, 15.0).color(p.ink2)),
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

    let mut bar = row()
        .key("toolbar")
        .w_full()
        .h(TOOLBAR_HEIGHT)
        .px(24.0)
        .gap(10.0)
        .items_center()
        .border_sides([0.0, 0.0, 1.0, 0.0], p.line)
        .window_drag();
    if p.multi_pastel {
        let a = if p.dark { 0.12 } else { 0.18 };
        bar = bar.linear_gradient(
            std::f32::consts::FRAC_PI_2,
            [
                (0.0, p.aura_stops[0].alpha(a)),
                (0.5, p.aura_stops[1].alpha(a * 0.85)),
                (1.0, p.aura_stops[2].alpha(a)),
            ],
        );
    }
    bar.child(header)
        .child(mode_seg)
        .child(el().size(1.0, 20.0).fill(p.line2))
        .child(proxy_toggles)
        .child(el().size(1.0, 20.0).fill(p.line2))
        .child(appearance_cluster)
}

fn theme_preset_popover(s: &UiState, p: Palette, dark: bool) -> El {
    let mode_label = if dark { "当前深色" } else { "当前浅色" };
    let items: Vec<El> = ColorTheme::ALL
        .into_iter()
        .map(|preset| {
            let active = s.app.settings.color_theme == preset;
            let preview_p = Palette::resolve(preset, dark);
            let dots = row().items_center().gap(4.0).children(
                preview_p.preview_dots[0..3]
                    .iter()
                    .map(|&c| el().size(8.0, 8.0).radius(4.0).fill(c).border(1.0, p.line2)),
            );
            let mut item = row()
                .key(format!("theme-preset-{}", preset.slug()))
                .w_full()
                .h(42.0)
                .px(10.0)
                .radius(8.0)
                .gap(10.0)
                .items_center()
                .cursor(Cursor::Pointer)
                .on_press(move |st: &mut UiState| st.set_color_theme(preset))
                .child(dots)
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(1.0)
                        .child(
                            text(preset.label())
                                .font(sans(12.5, if active { 600.0 } else { 500.0 }))
                                .color(if active { p.accent_text } else { p.ink })
                                .truncate(),
                        )
                        .child(
                            text(preset.subtitle())
                                .font(sans(10.5, 400.0))
                                .color(if active { p.ink2 } else { p.ink3 })
                                .truncate(),
                        ),
                )
                .child(el().w(14.0).center().child(if active {
                    icon(&icons::CHECK, 13.0).color(p.accent_text)
                } else {
                    el()
                }));
            if active {
                item = item.fill(p.accent_soft).border(1.0, p.accent_line);
            } else {
                item = item.hover(p.nav_hover);
            }
            item
        })
        .collect();

    col()
        .key("theme-popover")
        .w(242.0)
        .pin(None, Some(TOOLBAR_HEIGHT + 6.0), Some(20.0), None)
        .padding(8.0)
        .gap(4.0)
        .radius(12.0)
        .fill(if p.dark { p.pop } else { p.card_top })
        .border(1.0, p.line2)
        .shadow(12.0, 32.0, p.shadow_color(if p.dark { 0.55 } else { 0.18 }))
        .on_press(|_: &mut UiState| {})
        .child(
            row()
                .w_full()
                .px(8.0)
                .py(4.0)
                .items_center()
                .justify_between()
                .child(text("配色风格").font(sans(11.0, 500.0)).color(p.ink2))
                .child(text(mode_label).font(sans(10.5, 400.0)).color(p.ink3)),
        )
        .child(col().w_full().gap(2.0).children(items))
}
