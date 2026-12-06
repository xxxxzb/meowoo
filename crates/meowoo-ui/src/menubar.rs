//! Headless-only menu bar flyout scene preview (340pt card matching `menubar.html`).
//!
//! In production, Meowoo uses the pure native macOS `NSMenu` hosted by `meowoo-tray` inside
//! the resident `meowoo` daemon (zero GPU / Rune linkage). This module is NEVER hosted as a
//! live Rune window in `meowoo-window`; it exists strictly for `--scene menubar*` offscreen
//! previews and headless layout/theme regression coverage.

use meowoo_model::format::{format_bytes, format_rate};
use meowoo_model::{
    AppState, AppUpdateStatus, HelperServiceState, OutboundMode, Page, SystemProxyState, TunStatus,
    UiCommand, UsageSourceState,
};
use rune::{Cursor, El, col, el, icon, row, text};

use crate::chart::mini_sparkline;
use crate::icons;
use crate::state::UiState;
use crate::theme::{FLYOUT_WIDTH, Palette, mono, sans};
use crate::widgets::{
    brand_mark, button_primary, button_tonal, country_badge_box, pill, progress_bar, seg_container,
    seg_item, switch_control,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TileVisualState {
    Off,
    Active,
    Busy,
    Conflict,
}

pub(crate) fn flyout_card(s: &UiState, p: Palette) -> El {
    let app = &s.app;
    let taking_over = app.is_taking_over_traffic();
    let exit = app.resolved_exit();
    let (down_num, down_unit) = format_rate(app.current_down_bps);
    let (up_num, up_unit) = format_rate(app.current_up_bps);

    let other_ep = app.system_proxy.other_app_display();
    let tun_warn = matches!(
        app.tun_status,
        TunStatus::BlockedByOther { .. } | TunStatus::HelperVersionMismatch { .. }
    );
    let status_dot = el().size(6.0, 6.0).radius(3.0).fill(if taking_over {
        p.good
    } else if other_ep.is_some() || tun_warn {
        p.warn
    } else if app.tun_status.is_busy() || app.helper_service.is_busy() {
        p.accent_fill
    } else {
        p.ink3
    });
    let status_text = if taking_over {
        format!("正在接管流量 · {}模式", app.mode.label())
    } else if other_ep.is_some() {
        "系统代理由其他应用控制".into()
    } else if matches!(app.tun_status, TunStatus::InstallingHelper) {
        "正在安装 TUN 特权助手…".into()
    } else if app.helper_service == HelperServiceState::Uninstalling {
        "正在卸载 TUN 特权助手…".into()
    } else if matches!(app.tun_status, TunStatus::HelperVersionMismatch { .. }) {
        "特权助手版本不匹配 · 需升级修复".into()
    } else if matches!(app.tun_status, TunStatus::BlockedByOther { .. }) {
        "TUN 启动受阻 · 被其他服务占用".into()
    } else if app.core_status.is_running() {
        "未接管流量 · 代理已关闭".into()
    } else {
        app.core_status.status_label().into()
    };

    let header = row()
        .w_full()
        .items_center()
        .gap(10.0)
        .child(brand_mark(p, 26.0))
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(2.0)
                .child(text("Meowoo").font(sans(13.0, 600.0)).color(p.ink))
                .child(
                    row()
                        .w_full()
                        .min_w(0.0)
                        .items_center()
                        .gap(6.0)
                        .child(status_dot)
                        .child(
                            text(status_text)
                                .font(sans(11.0, 400.0))
                                .color(p.ink2)
                                .truncate()
                                .min_w(0.0),
                        ),
                ),
        )
        .child(
            row()
                .gap(2.0)
                .child(
                    el().key("mb-open-win")
                        .size(28.0, 28.0)
                        .radius(7.0)
                        .hover(p.nav_hover)
                        .cursor(Cursor::Pointer)
                        .center()
                        .on_press(|st: &mut UiState| {
                            st.go(Page::Overview);
                        })
                        .child(icon(&icons::WINDOW_ICON, 15.0).color(p.ink2)),
                )
                .child(
                    el().key("mb-open-settings")
                        .size(28.0, 28.0)
                        .radius(7.0)
                        .hover(p.nav_hover)
                        .cursor(Cursor::Pointer)
                        .center()
                        .on_press(|st: &mut UiState| {
                            st.go(Page::Settings);
                        })
                        .child(icon(&icons::SETTINGS, 15.0).color(p.ink2)),
                ),
        );

    let chain_sub = if exit.route_hops.len() > 2 {
        let mid = &exit.route_hops[1..exit.route_hops.len() - 1];
        format!("{} · {}", mid.join(" › "), exit.subtitle)
    } else {
        exit.subtitle.clone()
    };

    let mut hero_top = row()
        .w_full()
        .items_center()
        .gap(10.0)
        .child(country_badge_box(&exit.badge, taking_over, true, p))
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(2.0)
                .child(
                    text(&exit.name)
                        .font(sans(15.0, 600.0))
                        .color(p.ink)
                        .truncate(),
                )
                .child(
                    text(chain_sub)
                        .font(sans(11.0, 400.0))
                        .color(p.ink3)
                        .truncate(),
                ),
        );
    if let Some(ms) = exit.delay_ms {
        let (fg, bg) = if ms < 100 {
            (p.good_ink, p.good_soft)
        } else if ms < 180 {
            (p.warn_ink, p.warn_soft)
        } else {
            (p.bad_ink, p.bad_soft)
        };
        hero_top = hero_top.child(pill(format!("{ms} ms"), fg, bg, true));
    }

    let mut hero = col()
        .w_full()
        .padding(14.0)
        .gap(12.0)
        .radius(12.0)
        .fill(p.pop_tile)
        .border(1.0, p.line2)
        .child(hero_top);

    if taking_over {
        let down_vec: Vec<u64> = app.down_history.iter().copied().collect();
        let up_vec: Vec<u64> = app.up_history.iter().copied().collect();
        hero = hero
            .child(
                row()
                    .w_full()
                    .gap(12.0)
                    .child(
                        col()
                            .grow(1.0)
                            .gap(4.0)
                            .child(
                                row()
                                    .items_center()
                                    .gap(4.0)
                                    .child(icon(&icons::ARROW_DOWN, 12.0).color(p.accent))
                                    .child(text("下载").font(sans(11.0, 400.0)).color(p.accent)),
                            )
                            .child(
                                row()
                                    .items_end()
                                    .gap(4.0)
                                    .child(
                                        text(down_num)
                                            .font(mono(22.0, 500.0).lh(24.0))
                                            .color(p.ink),
                                    )
                                    .child(
                                        text(down_unit)
                                            .font(sans(11.0, 400.0))
                                            .color(p.ink2)
                                            .pb(2.0),
                                    ),
                            ),
                    )
                    .child(
                        col()
                            .grow(1.0)
                            .gap(4.0)
                            .child(
                                row()
                                    .items_center()
                                    .gap(4.0)
                                    .child(icon(&icons::ARROW_UP, 12.0).color(p.ink3))
                                    .child(text("上传").font(sans(11.0, 400.0)).color(p.ink3)),
                            )
                            .child(
                                row()
                                    .items_end()
                                    .gap(4.0)
                                    .child(
                                        text(up_num).font(mono(22.0, 500.0).lh(24.0)).color(p.ink),
                                    )
                                    .child(
                                        text(up_unit).font(sans(11.0, 400.0)).color(p.ink2).pb(2.0),
                                    ),
                            ),
                    ),
            )
            .child(mini_sparkline(&down_vec, &up_vec, p));
    } else if let Some(ep) = &other_ep {
        hero = hero.child(
            col()
                .key("mb-sysproxy-other-notice")
                .w_full()
                .min_w(0.0)
                .pt(12.0)
                .border_sides([1.0, 0.0, 0.0, 0.0], p.line)
                .child(
                    text(format!(
                        "当前由其他应用控制（{ep}），Meowoo 当前监听端口 {}。点击下方「系统代理」可切换接管。",
                        app.active_mixed_port()
                    ))
                    .font(sans(12.0, 400.0).lh(18.0))
                    .color(p.warn_ink)
                    .w_full()
                    .min_w(0.0)
                    .wrap(),
                ),
        );
    } else if let Some((notice_text, notice_color)) = tun_hero_notice(app, p) {
        hero = hero.child(
            col()
                .key("mb-tun-notice")
                .w_full()
                .min_w(0.0)
                .pt(12.0)
                .border_sides([1.0, 0.0, 0.0, 0.0], p.line)
                .child(
                    text(notice_text)
                        .font(sans(12.0, 400.0).lh(18.0))
                        .color(notice_color)
                        .w_full()
                        .min_w(0.0)
                        .wrap(),
                ),
        );
    } else {
        hero = hero.child(
            col()
                .w_full()
                .min_w(0.0)
                .pt(12.0)
                .border_sides([1.0, 0.0, 0.0, 0.0], p.line)
                .child(
                    text(
                        "流量现在不经过 Meowoo。打开下面的系统代理或 TUN，应用就会从这个出口上网。",
                    )
                    .font(sans(12.0, 400.0).lh(18.0))
                    .color(p.ink2)
                    .w_full()
                    .min_w(0.0)
                    .wrap(),
                ),
        );
    }

    let (sys_visual, sys_sub) = match &app.system_proxy {
        SystemProxyState::Ours { port } => (TileVisualState::Active, format!("端口 {port}")),
        SystemProxyState::OtherApp { .. } => (TileVisualState::Conflict, "由其他应用控制".into()),
        SystemProxyState::Off => (
            TileVisualState::Off,
            format!("端口 {}", app.active_mixed_port()),
        ),
    };
    let (tun_visual, tun_sub) = match &app.tun_status {
        TunStatus::Running => (TileVisualState::Active, "已接管全部应用".into()),
        TunStatus::InstallingHelper => (TileVisualState::Busy, "安装助手中…".into()),
        TunStatus::BlockedByOther { .. } => (TileVisualState::Conflict, "被其他服务占用".into()),
        TunStatus::HelperVersionMismatch { .. } => {
            (TileVisualState::Conflict, "助手需升级修复".into())
        }
        TunStatus::Off if app.helper_service == HelperServiceState::Uninstalling => {
            (TileVisualState::Busy, "卸载助手中…".into())
        }
        TunStatus::Off if app.helper_service.is_installed() => {
            (TileVisualState::Off, "助手已就绪".into())
        }
        TunStatus::Off => (TileVisualState::Off, "接管全部应用".into()),
    };

    let tile = |key: &str,
                ic: &'static rune::Icon,
                title: &str,
                sub: String,
                visual: TileVisualState,
                on_press: fn(&mut UiState)| {
        let on = visual == TileVisualState::Active;
        let (badge_bg, badge_fg, sub_color) = match visual {
            TileVisualState::Active => (p.accent_fill, p.accent_ink, p.ink3),
            TileVisualState::Busy => (p.accent_soft, p.accent_text, p.accent_text),
            TileVisualState::Conflict => (p.warn_soft, p.warn_ink, p.warn_ink),
            TileVisualState::Off => (p.tag_bg, p.ink2, p.ink3),
        };
        col()
            .key(key)
            .grow(1.0)
            .min_w(0.0)
            .padding(12.0)
            .gap(10.0)
            .radius(12.0)
            .fill(p.pop_tile)
            .hover(p.pop_tile_hover)
            .border(
                1.0,
                match visual {
                    TileVisualState::Conflict => p.warn.alpha(0.45),
                    TileVisualState::Busy => p.accent_line,
                    TileVisualState::Active | TileVisualState::Off => p.line2,
                },
            )
            .cursor(Cursor::Pointer)
            .on_press(on_press)
            .child(
                row()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .child({
                        let mut badge = el()
                            .size(28.0, 28.0)
                            .radius(14.0)
                            .center()
                            .child(icon(ic, 14.0).color(badge_fg));
                        badge = if on && p.multi_pastel {
                            badge.linear_gradient(
                                std::f32::consts::FRAC_PI_2,
                                [(0.0, p.accent_grad_start), (1.0, p.accent_grad_end)],
                            )
                        } else {
                            badge.fill(badge_bg)
                        };
                        badge
                    })
                    .child(switch_control(format!("{key}-sw"), on, true, p, on_press)),
            )
            .child(
                col()
                    .w_full()
                    .min_w(0.0)
                    .gap(2.0)
                    .child(text(title).font(sans(13.0, 500.0)).color(p.ink))
                    .child(
                        text(sub)
                            .font(sans(11.0, 400.0))
                            .color(sub_color)
                            .truncate()
                            .min_w(0.0),
                    ),
            )
    };

    let tiles = row()
        .w_full()
        .gap(8.0)
        .child(tile(
            "mb-sysproxy",
            &icons::PROXIES,
            "系统代理",
            sys_sub,
            sys_visual,
            |st: &mut UiState| st.dispatch(UiCommand::ToggleSystemProxy),
        ))
        .child(tile(
            "mb-tun",
            &icons::SHIELD,
            "TUN 模式",
            tun_sub,
            tun_visual,
            |st: &mut UiState| {
                if !st.app.tun_status.is_busy() && !st.app.helper_service.is_busy() {
                    st.dispatch(UiCommand::ToggleTun);
                }
            },
        ));

    let takeover_banner = app.sysproxy_takeover.as_ref().map(|prompt| {
        col()
            .key("mb-sysproxy-takeover")
            .w_full()
            .min_w(0.0)
            .padding(11.0)
            .gap(8.0)
            .radius(10.0)
            .fill(p.pop_tile)
            .border(1.0, p.warn.alpha(0.55))
            .child(
                row()
                    .w_full()
                    .items_center()
                    .gap(7.0)
                    .child(el().size(6.0, 6.0).radius(3.0).fill(p.warn))
                    .child(
                        text(prompt.title())
                            .font(sans(12.0, 600.0))
                            .color(p.ink)
                            .grow(1.0)
                            .min_w(0.0),
                    ),
            )
            .child(
                text(prompt.summary())
                    .font(sans(11.5, 400.0).lh(17.0))
                    .color(p.ink2)
                    .w_full()
                    .min_w(0.0)
                    .wrap(),
            )
            .child(
                row()
                    .w_full()
                    .justify_end()
                    .items_center()
                    .gap(8.0)
                    .child(button_tonal(
                        "mb-sysproxy-takeover-cancel",
                        None,
                        "取消",
                        p,
                        |st: &mut UiState| st.dismiss_sysproxy_takeover(),
                    ))
                    .child(button_primary(
                        "mb-sysproxy-takeover-confirm",
                        None,
                        "仍然接管",
                        p,
                        |st: &mut UiState| st.dispatch(UiCommand::ForceTakeoverSystemProxy),
                    )),
            )
    });

    let mode_seg = seg_container(
        "menubar:mode-seg",
        p,
        vec![
            seg_item(
                "mb-mode-rule",
                "规则",
                app.mode == OutboundMode::Rule,
                p,
                |st: &mut UiState| {
                    st.dispatch(UiCommand::SetMode(OutboundMode::Rule));
                },
            ),
            seg_item(
                "mb-mode-global",
                "全局",
                app.mode == OutboundMode::Global,
                p,
                |st: &mut UiState| {
                    st.dispatch(UiCommand::SetMode(OutboundMode::Global));
                },
            ),
            seg_item(
                "mb-mode-direct",
                "直连",
                app.mode == OutboundMode::Direct,
                p,
                |st: &mut UiState| {
                    st.dispatch(UiCommand::SetMode(OutboundMode::Direct));
                },
            ),
        ],
    )
    .w_full();

    let primary_group = app
        .primary_group_name()
        .unwrap_or_else(|| "节点选择".into());
    let quick_nodes = app.quick_switch_nodes();
    let quick_rows: Vec<El> = quick_nodes
        .into_iter()
        .map(|node| {
            let g = primary_group.clone();
            let n = node.name.clone();
            let (lat_color, lat_dot) = match node.delay_ms {
                Some(ms) if ms < 100 => (p.good_ink, Some(p.good)),
                Some(ms) if ms < 180 => (p.warn_ink, Some(p.warn)),
                Some(_) => (p.bad_ink, Some(p.bad)),
                None => (p.ink3, None),
            };
            let lat_str = node
                .delay_ms
                .map_or_else(|| "—".into(), |ms| format!("{ms} ms"));
            let mut lat_el = row().items_center().gap(5.0);
            if let Some(dot) = lat_dot {
                lat_el = lat_el.child(el().size(5.0, 5.0).radius(2.5).fill(dot));
            }
            lat_el = lat_el.child(text(lat_str).font(mono(11.0, 400.0)).color(lat_color));

            let badge_el = if node.is_group {
                el().size(24.0, 17.0)
                    .radius(4.0)
                    .fill(p.tag_bg)
                    .border(1.0, p.line2)
                    .center()
                    .child(icon(&icons::BOLT, 11.0).color(p.accent))
            } else {
                el().size(24.0, 17.0)
                    .radius(4.0)
                    .fill(p.tag_bg)
                    .border(1.0, p.line2)
                    .center()
                    .child(text(&node.badge).font(mono(9.0, 600.0)).color(p.ink2))
            };

            row()
                .key(format!("mb-node-{}", node.name))
                .w_full()
                .h(34.0)
                .px(8.0)
                .radius(8.0)
                .gap(8.0)
                .items_center()
                .hover(p.nav_hover)
                .cursor(Cursor::Pointer)
                .on_press(move |st: &mut UiState| {
                    st.dispatch(UiCommand::SelectProxy {
                        group: g.clone(),
                        node: n.clone(),
                    });
                })
                .child(el().w(14.0).center().child(if node.selected {
                    icon(&icons::CHECK, 12.0).color(p.accent)
                } else {
                    el()
                }))
                .child(badge_el)
                .child(
                    text(&node.name)
                        .font(sans(13.0, if node.selected { 500.0 } else { 400.0 }))
                        .color(p.ink)
                        .truncate(),
                )
                .child(
                    text(node.subtitle.as_deref().unwrap_or(""))
                        .font(sans(11.0, 400.0))
                        .color(p.ink3)
                        .truncate()
                        .grow(1.0)
                        .min_w(0.0),
                )
                .child(lat_el)
        })
        .collect();

    let quick_section = col()
        .w_full()
        .gap(4.0)
        .child(
            row()
                .w_full()
                .px(4.0)
                .pb(2.0)
                .gap(8.0)
                .items_center()
                .justify_between()
                .child(
                    row()
                        .grow(1.0)
                        .min_w(0.0)
                        .items_center()
                        .gap(4.0)
                        .child(text("快速切换").font(sans(11.0, 400.0)).color(p.ink3))
                        .child(
                            text(&primary_group)
                                .font(sans(11.0, 500.0))
                                .color(p.ink2)
                                .truncate()
                                .min_w(0.0),
                        ),
                )
                .child(
                    row()
                        .key("mb-all-nodes")
                        .items_center()
                        .gap(2.0)
                        .cursor(Cursor::Pointer)
                        .on_press(|st: &mut UiState| {
                            st.go(Page::Proxies);
                        })
                        .child(text("全部节点").font(sans(11.0, 400.0)).color(p.ink2))
                        .child(icon(&icons::CHEVRON_RIGHT, 12.0).color(p.ink3)),
                ),
        )
        .child(col().w_full().gap(1.0).children(quick_rows));

    let active_sub = app.active_subscription();

    let mut footer = col().w_full().gap(2.0);
    match &app.app_update {
        AppUpdateStatus::ReadyToRestart { version, .. } => {
            footer = footer.child(
                row()
                    .key("mb-app-update")
                    .w_full()
                    .h(30.0)
                    .px(8.0)
                    .gap(8.0)
                    .radius(7.0)
                    .items_center()
                    .justify_between()
                    .hover_group()
                    .hover(p.accent_fill)
                    .cursor(Cursor::Pointer)
                    .on_press(|st: &mut UiState| {
                        st.dispatch(UiCommand::RestartToApplyAppUpdate);
                    })
                    .child(
                        row()
                            .grow(1.0)
                            .min_w(0.0)
                            .items_center()
                            .gap(7.0)
                            .child(el().size(6.0, 6.0).radius(3.0).fill(p.good))
                            .child(
                                text(format!("重启更新 v{version}"))
                                    .font(sans(12.5, 500.0))
                                    .color(p.accent_text)
                                    .group_color(p.accent_ink)
                                    .truncate()
                                    .grow(1.0)
                                    .min_w(0.0),
                            ),
                    )
                    .child(
                        text("已就绪")
                            .font(sans(11.0, 500.0))
                            .color(p.good_ink)
                            .group_color(p.accent_ink),
                    ),
            );
        }
        AppUpdateStatus::ManualDownloadRequired {
            version,
            release_url,
            ..
        } => {
            let url = release_url.clone();
            footer = footer.child(
                row()
                    .key("mb-app-update")
                    .w_full()
                    .h(30.0)
                    .px(8.0)
                    .gap(8.0)
                    .radius(7.0)
                    .items_center()
                    .justify_between()
                    .hover_group()
                    .hover(p.accent_fill)
                    .cursor(Cursor::Pointer)
                    .on_press(move |st: &mut UiState| {
                        st.dispatch(UiCommand::OpenAppReleasePage(url.clone()));
                    })
                    .child(
                        row()
                            .grow(1.0)
                            .min_w(0.0)
                            .items_center()
                            .gap(7.0)
                            .child(el().size(6.0, 6.0).radius(3.0).fill(p.warn))
                            .child(
                                text(format!("下载新版本 v{version}"))
                                    .font(sans(12.5, 500.0))
                                    .color(p.warn_ink)
                                    .group_color(p.accent_ink)
                                    .truncate()
                                    .grow(1.0)
                                    .min_w(0.0),
                            ),
                    )
                    .child(
                        text("前往下载")
                            .font(sans(11.0, 400.0))
                            .color(p.ink3)
                            .group_color(p.accent_ink),
                    ),
            );
        }
        _ => {}
    }
    if let Some(sub) = active_sub {
        let usage = app.resolve_subscription_usage_view(Some(sub));
        let usage_el = if usage.source_state != UsageSourceState::Unconfigured
            && let Some(total) = usage.quota_bytes
        {
            let ratio = if total > 0 {
                (usage.used_bytes as f32 / total as f32).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let mut r = row()
                .key("mb-sub-usage")
                .items_center()
                .gap(6.0)
                .child(progress_bar(ratio, 44.0, false, p));
            if usage.source_state == UsageSourceState::LocalEstimate {
                r = r.child(
                    text(if usage.is_sync_degraded() {
                        "失败·估"
                    } else {
                        "估"
                    })
                    .key("mb-sub-est-badge")
                    .font(sans(10.0, 500.0))
                    .color(if usage.is_sync_degraded() {
                        p.warn_ink
                    } else {
                        p.accent_text
                    })
                    .group_color(p.accent_ink),
                );
            }
            r.child(
                text(compact_quota(usage.used_bytes, total))
                    .key("mb-sub-quota")
                    .font(mono(11.0, 400.0))
                    .color(p.ink3)
                    .group_color(p.accent_ink),
            )
        } else {
            el()
        };
        footer = footer.child(
            row()
                .key("mb-sub-item")
                .w_full()
                .h(30.0)
                .px(8.0)
                .gap(10.0)
                .radius(7.0)
                .items_center()
                .justify_between()
                .hover_group()
                .hover(p.accent_fill)
                .cursor(Cursor::Pointer)
                .on_press(|st: &mut UiState| {
                    st.go(Page::Settings);
                })
                .child(
                    text(format!("订阅 {}", sub.name))
                        .font(sans(12.5, 400.0))
                        .color(p.ink)
                        .group_color(p.accent_ink)
                        .truncate()
                        .grow(1.0)
                        .min_w(0.0),
                )
                .child(usage_el),
        );
    }

    footer = footer
        .child(
            row()
                .key("mb-open-main")
                .w_full()
                .h(30.0)
                .px(8.0)
                .radius(7.0)
                .items_center()
                .justify_between()
                .hover_group()
                .hover(p.accent_fill)
                .cursor(Cursor::Pointer)
                .on_press(|st: &mut UiState| {
                    st.go(Page::Overview);
                })
                .child(
                    text("打开 Meowoo")
                        .font(sans(13.0, 400.0))
                        .color(p.ink)
                        .group_color(p.accent_ink),
                )
                .child(
                    text("⌘O")
                        .font(sans(12.0, 400.0))
                        .color(p.ink3)
                        .group_color(p.accent_ink),
                ),
        )
        .child(
            row()
                .key("mb-quit")
                .w_full()
                .h(30.0)
                .px(8.0)
                .radius(7.0)
                .items_center()
                .justify_between()
                .hover_group()
                .hover(p.accent_fill)
                .cursor(Cursor::Pointer)
                .on_press_tx(|st: &mut UiState, tx| {
                    st.dispatch_app_quit_once();
                    tx.quit();
                })
                .child(
                    text("退出")
                        .font(sans(13.0, 400.0))
                        .color(p.ink)
                        .group_color(p.accent_ink),
                )
                .child(
                    text("⌘Q")
                        .font(sans(12.0, 400.0))
                        .color(p.ink3)
                        .group_color(p.accent_ink),
                ),
        );

    let mut card_el = col()
        .key("menubar-flyout")
        .w(FLYOUT_WIDTH)
        .padding(14.0)
        .gap(12.0)
        .radius(14.0)
        .continuous_corners()
        .fill(p.pop)
        .border(1.0, p.line2);
    if p.multi_pastel {
        let a_side = if p.dark { 0.22 } else { 0.30 };
        let a_mid = if p.dark { 0.16 } else { 0.24 };
        card_el = card_el
            .child(
                el().pin(Some(0.0), Some(0.0), Some(0.0), None)
                    .h(136.0)
                    .corners([14.0, 14.0, 0.0, 0.0])
                    .radial_gradient(
                        [0.14, 0.0],
                        [180.0, 118.0],
                        [
                            (0.0, p.aura_stops[0].alpha(a_side)),
                            (0.60, p.aura_stops[0].alpha(a_side * 0.30)),
                            (1.0, p.aura_stops[0].alpha(0.0)),
                        ],
                    ),
            )
            .child(
                el().pin(Some(0.0), Some(0.0), Some(0.0), None)
                    .h(136.0)
                    .corners([14.0, 14.0, 0.0, 0.0])
                    .radial_gradient(
                        [0.52, 0.0],
                        [165.0, 108.0],
                        [
                            (0.0, p.aura_stops[1].alpha(a_mid)),
                            (0.60, p.aura_stops[1].alpha(a_mid * 0.28)),
                            (1.0, p.aura_stops[1].alpha(0.0)),
                        ],
                    ),
            )
            .child(
                el().pin(Some(0.0), Some(0.0), Some(0.0), None)
                    .h(136.0)
                    .corners([14.0, 14.0, 0.0, 0.0])
                    .radial_gradient(
                        [0.90, 0.0],
                        [180.0, 118.0],
                        [
                            (0.0, p.aura_stops[2].alpha(a_side)),
                            (0.60, p.aura_stops[2].alpha(a_side * 0.30)),
                            (1.0, p.aura_stops[2].alpha(0.0)),
                        ],
                    ),
            );
    }
    card_el = card_el.child(header).child(hero).child(tiles);
    if let Some(banner) = takeover_banner {
        card_el = card_el.child(banner);
    }
    card_el
        .child(mode_seg)
        .child(quick_section)
        .child(el().w_full().h(1.0).fill(p.line))
        .child(footer)
        .shadow(18.0, 48.0, p.shadow_color(if p.dark { 0.65 } else { 0.24 }))
}

fn tun_hero_notice(app: &AppState, p: Palette) -> Option<(String, rune::Color)> {
    if app.helper_service == HelperServiceState::Uninstalling {
        return Some((
            "正在卸载 TUN 特权助手并平滑迁回普通用户态内核…".into(),
            p.warn_ink,
        ));
    }
    match &app.tun_status {
        TunStatus::InstallingHelper => Some((
            "正在通过 macOS 管理员授权安装特权助手（meowoo-helper），请在系统弹窗中确认。".into(),
            p.accent_text,
        )),
        TunStatus::BlockedByOther { reason } => {
            Some((format!("TUN 启动受阻：{reason}"), p.warn_ink))
        }
        TunStatus::HelperVersionMismatch {
            installed,
            expected,
        } => Some((
            format!(
                "已安装的特权助手版本不匹配（v{installed} → v{expected}）。点击下方「TUN 模式」或在设置中升级修复。"
            ),
            p.warn_ink,
        )),
        TunStatus::Off | TunStatus::Running => None,
    }
}

fn compact_quota(used: u64, total: u64) -> String {
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    if total >= 1024 * 1024 * 1024 {
        let u_gb = used as f64 / GB;
        let t_gb = total as f64 / GB;
        let t_str = if (t_gb - t_gb.round()).abs() < 0.05 {
            format!("{:.0}", t_gb.round())
        } else {
            format!("{t_gb:.1}")
        };
        format!("{u_gb:.1} / {t_str} GB")
    } else {
        format!("{} / {}", format_bytes(used), format_bytes(total))
    }
}
