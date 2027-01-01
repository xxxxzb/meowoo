//! Headless-only menu bar flyout scene preview (340pt card matching `menubar.html`).
//!
//! In production, Meowoo uses the pure native macOS `NSMenu` hosted by `meowoo-tray` inside
//! the resident `meowoo` daemon (zero GPU / Rune linkage). This module is NEVER hosted as a
//! live Rune window in `meowoo-window`; it exists strictly for `--scene menubar*` offscreen
//! previews and headless layout/theme regression coverage.

use crate::layout::{
    ElementExt, bottom_row, dot, flex_col, full_row, inline_row, row_strip, split_row, stack,
    styled_text,
};
use meowoo_model::format::format_rate;
use meowoo_model::{
    AppState, HelperServiceState, Page, SystemProxyState, TunStatus, UiCommand, UsageSourceState,
};
use rune::{Cursor, El, col, el, icon, row};

use crate::chart::{history_tail, mini_sparkline};
use crate::icons;
use crate::state::UiState;
use crate::theme::{FLYOUT_WIDTH, Palette, mono, sans};
use crate::widgets::{
    brand_mark, mode_switch, pending_update, progress_bar, switch_control, takeover_content,
    usage_source_badge_colors,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TileVisualState {
    Off,
    Active,
    Busy,
    Conflict,
}

pub(crate) fn flyout_card(s: &UiState, p: &Palette, scale: f32) -> El {
    let app = &s.app;
    let taking_over = app.is_taking_over_traffic();
    let other_ep = app.system_proxy.other_app_display();
    let takeover_banner = app.sysproxy_takeover.as_ref().map(|prompt| {
        let banner = stack(8.0)
            .key("mb-sysproxy-takeover")
            .min_w(0.0)
            .padding(11.0)
            .framed(10.0, p.pop_tile, p.warn.alpha(0.55));
        takeover_content(banner, prompt, true, p)
    });

    col()
        .key("menubar-flyout")
        .w(FLYOUT_WIDTH)
        .padding(14.0)
        .gap(12.0)
        .rounded_frame(14.0, p.pop, p.line2)
        .child(header(s, p, taking_over, other_ep.is_some(), scale))
        .child(exit_panel(app, p, taking_over, other_ep.as_deref()))
        .child(traffic_controls(app, p))
        .children(takeover_banner)
        .child(mode_switch(app.mode, true, p).w_full())
        .child(quick_switch(s, p))
        .child(el().w_full().h(1.0).fill(p.line))
        .child(footer(app, p))
        .shadow(18.0, 48.0, p.shadow_color(if p.dark { 0.65 } else { 0.24 }))
}

fn header(s: &UiState, p: &Palette, taking_over: bool, conflict: bool, scale: f32) -> El {
    let app = &s.app;
    let status_color = if taking_over {
        p.good
    } else if conflict || s.tun_warning() {
        p.warn
    } else if s.tun_busy() {
        p.accent_fill
    } else {
        p.ink3
    };
    let status_text = app
        .update_restore_message()
        .unwrap_or_else(|| match &app.tun_status {
            _ if taking_over => format!("正在接管流量 · {}模式", app.mode.label()),
            _ if conflict => "系统代理由其他应用控制".into(),
            TunStatus::InstallingHelper => "正在安装 TUN 特权助手…".into(),
            _ if app.helper_service == HelperServiceState::Uninstalling => {
                "正在卸载 TUN 特权助手…".into()
            }
            TunStatus::HelperVersionMismatch { .. } => "特权助手版本不匹配 · 需升级修复".into(),
            TunStatus::BlockedByOther { .. } => "TUN 启动受阻 · 被其他服务占用".into(),
            _ if app.core_status.is_running() => "未接管流量 · 代理已关闭".into(),
            _ => app.core_status.status_label().into(),
        });

    let button = |key, label, page, glyph| {
        p.icon_button(key, label, 28.0)
            .on_press(move |st: &mut UiState| st.go(page))
            .child(icon(glyph, 15.0).color(p.ink2))
    };
    let open = button(
        "mb-open-win",
        "打开主窗口",
        Page::Overview,
        &icons::WINDOW_ICON,
    );
    let settings = button(
        "mb-open-settings",
        "打开设置",
        Page::Settings,
        &icons::SETTINGS,
    );
    let status = full_row(6.0)
        .min_w(0.0)
        .child(dot(6.0, status_color))
        .child(p.small(status_text).key("mb-status").truncate_to_fit());
    let brand = inline_row(8.0).child(p.strong("Meowoo")).children(
        app.listening_port()
            .map(|port| p.detail(format!("监听端口 {port}")).key("mb-port")),
    );
    full_row(10.0)
        .child(brand_mark(26.0, scale))
        .child(flex_col(2.0).child(brand).child(status))
        .child(row().gap(2.0).child(open).child(settings))
}

fn exit_panel(app: &AppState, p: &Palette, taking_over: bool, other_ep: Option<&str>) -> El {
    let exit = app.resolved_exit();
    let chain_sub = if let [_, mid @ .., _] = exit.route_hops.as_slice()
        && !mid.is_empty()
    {
        format!("{} · {}", mid.join(" › "), exit.subtitle)
    } else {
        exit.subtitle
    };

    let hero_top = p.exit_header(
        10.0,
        &exit.badge,
        taking_over,
        p.heading(exit.name).truncate(),
        p.caption(chain_sub).truncate(),
        exit.delay_ms,
    );
    let mut hero = stack(12.0)
        .padding(14.0)
        .framed(12.0, p.pop_tile, p.line2)
        .child(hero_top);

    if taking_over {
        let rates = [
            ("下载", &icons::ARROW_DOWN, p.accent, app.current_down_bps),
            ("上传", &icons::ARROW_UP, p.ink3, app.current_up_bps),
        ]
        .map(|(label, ic, color, bps)| {
            let (value, unit) = format_rate(bps);
            col()
                .grow(1.0)
                .gap(4.0)
                .child(
                    inline_row(4.0)
                        .child(icon(ic, 12.0).color(color))
                        .child(p.small(label).color(color)),
                )
                .child(
                    bottom_row(4.0)
                        .child(styled_text(value, mono(22.0, 500.0).lh(24.0), p.ink))
                        .child(p.small(unit).pb(2.0)),
                )
        });
        let mut down = [0; 40];
        let mut up = [0; 40];
        hero = hero
            .child(row_strip(12.0).children(rates))
            .child(mini_sparkline(
                history_tail(&app.down_history, &mut down),
                history_tail(&app.up_history, &mut up),
                p,
            ));
    } else {
        let mut notice = col().w_full().min_w(0.0).section_break(12.0, p);
        let (message, color) = if let Some(ep) = other_ep {
            notice = notice.key("mb-sysproxy-other-notice");
            (
                format!("当前由其他应用控制（{ep}）。点击下方「系统代理」可切换接管。"),
                p.warn_ink,
            )
        } else if let Some(tun) = tun_hero_notice(app, p) {
            notice = notice.key("mb-tun-notice");
            tun
        } else {
            (
                "流量现在不经过 Meowoo。打开下面的系统代理或 TUN，应用就会从这个出口上网。".into(),
                p.ink2,
            )
        };
        hero = hero.child(
            notice.child(styled_text(message, sans(12.0, 400.0).lh(18.0), color).paragraph()),
        );
    }

    hero
}

fn traffic_controls(app: &AppState, p: &Palette) -> El {
    use TileVisualState::*;
    let system = match &app.system_proxy {
        SystemProxyState::Ours { port } => (Active, format!("端口 {port}")),
        SystemProxyState::OtherApp { .. } => (Conflict, "由其他应用控制".into()),
        SystemProxyState::Off => (Off, format!("端口 {}", app.active_mixed_port())),
    };
    let tun = match &app.tun_status {
        TunStatus::Running => (Active, "已接管全部应用".into()),
        TunStatus::InstallingHelper => (Busy, "安装助手中…".into()),
        TunStatus::BlockedByOther { .. } => (Conflict, "被其他服务占用".into()),
        TunStatus::HelperVersionMismatch { .. } => (Conflict, "助手需升级修复".into()),
        TunStatus::Off if app.helper_service == HelperServiceState::Uninstalling => {
            (Busy, "卸载助手中…".into())
        }
        TunStatus::Off if app.helper_service.is_installed() => (Off, "助手已就绪".into()),
        TunStatus::Off => (Off, "接管全部应用".into()),
    };

    let tile = |key: &str, ic, title, (visual, sub), on_press: fn(&mut UiState)| {
        let on = visual == Active;
        let (badge_bg, badge_fg, sub_color, border) = match visual {
            Active => (p.accent_fill, p.accent_ink, p.ink3, p.line2),
            Busy => (p.accent_soft, p.accent_text, p.accent_text, p.accent_line),
            Conflict => (p.warn_soft, p.warn_ink, p.warn_ink, p.warn.alpha(0.45)),
            Off => (p.tag_bg, p.ink2, p.ink3, p.line2),
        };
        let badge = dot(28.0, badge_bg)
            .center()
            .child(icon(ic, 14.0).color(badge_fg));
        let switch = switch_control(format!("{key}-sw"), on, true, p, on_press);
        let captions = stack(2.0)
            .min_w(0.0)
            .child(p.title(title))
            .child(p.small(sub).color(sub_color).truncate_to_fit());
        flex_col(10.0)
            .key(key)
            .padding(12.0)
            .rounded_frame(12.0, p.pop_tile, border)
            .hover(p.pop_tile_hover)
            .pressable(0.97)
            .on_press(on_press)
            .child(split_row(0.0).child(badge).child(switch))
            .child(captions)
    };
    let system_tile = tile(
        "mb-sysproxy",
        &icons::PROXIES,
        "系统代理",
        system,
        UiState::toggle_system_proxy,
    );
    let tun_tile = tile(
        "mb-tun",
        &icons::SHIELD,
        "TUN 模式",
        tun,
        UiState::toggle_tun,
    );
    row_strip(8.0).child(system_tile).child(tun_tile)
}

fn quick_switch(s: &UiState, p: &Palette) -> El {
    let app = &s.app;
    let primary_group = app
        .primary_group_name()
        .unwrap_or_else(|| "暂无可切换策略".into());
    let quick_rows = app.quick_switch_nodes().into_iter().map(|node| {
        let name = node.name;
        let latency = inline_row(5.0);
        let latency = if let Some(ms) = node.delay_ms {
            let (ink, mark, _, _) = p.latency(ms);
            latency
                .child(dot(5.0, mark))
                .child(p.mono_caption(format!("{ms} ms")).color(ink))
        } else {
            latency.child(p.mono_caption("—"))
        };

        let weight = if node.selected { 500.0 } else { 400.0 };
        let title = styled_text(&name, sans(13.0, weight), p.ink).truncate();
        let subtitle = p
            .caption(node.subtitle.unwrap_or_default())
            .truncate()
            .flexible();
        let badge_el = el()
            .size(24.0, 17.0)
            .framed(4.0, p.tag_bg, p.line2)
            .center()
            .child(if node.is_group {
                icon(&icons::BOLT, 11.0).color(p.accent)
            } else {
                styled_text(node.badge, mono(9.0, 600.0), p.ink2)
            });

        full_row(8.0)
            .key(format!("mb-node-{name}"))
            .h(34.0)
            .px(8.0)
            .rounded(8.0)
            .hover(p.nav_hover)
            .pressable(0.98)
            .on_press(s.select_proxy_action(&primary_group, name))
            .child(el().w(14.0).center().child(if node.selected {
                icon(&icons::CHECK, 12.0).color(p.accent)
            } else {
                el()
            }))
            .child(badge_el)
            .child(title)
            .child(subtitle)
            .child(latency)
    });

    let name = styled_text(&primary_group, sans(11.0, 500.0), p.ink2);
    let title = inline_row(4.0)
        .flexible()
        .child(p.caption("快速切换"))
        .child(name.truncate_to_fit());
    let all = inline_row(2.0)
        .key("mb-all-nodes")
        .cursor(Cursor::Pointer)
        .on_press(|st: &mut UiState| st.go_to_proxy_group(st.app.primary_group_name()))
        .child(p.small("全部节点"))
        .child(icon(&icons::CHEVRON_RIGHT, 12.0).color(p.ink3));
    stack(4.0)
        .key(s.proxy_selection_key("mb-quick"))
        .child(split_row(8.0).px(4.0).pb(2.0).child(title).child(all))
        .child(stack(1.0).children(quick_rows))
}

fn footer(app: &AppState, p: &Palette) -> El {
    let footer_row = |key: &str| {
        split_row(0.0)
            .key(key)
            .h(30.0)
            .px(8.0)
            .radius(7.0)
            .hover_group()
            .hover(p.accent_fill)
            .cursor(Cursor::Pointer)
    };
    let item_title = |label, weight, color| {
        styled_text(label, sans(12.5, weight), color)
            .group_color(p.accent_ink)
            .truncate()
            .flexible()
    };
    let mut footer = stack(2.0);
    if let Some(update) = pending_update(&app.app_update) {
        let version = update.version;
        let url = update.manual_url.map(str::to_owned);
        let (action, mark, fg, hint) = if url.is_some() {
            ("下载新版本", p.warn, p.warn_ink, p.caption("前往下载"))
        } else {
            let ready = styled_text("已就绪", sans(11.0, 500.0), p.good_ink);
            ("重启更新", p.good, p.accent_text, ready)
        };
        let title = format!("{action} v{version}");
        let heading = inline_row(7.0)
            .flexible()
            .child(dot(6.0, mark))
            .child(item_title(title, 500.0, fg));
        footer = footer.child(
            footer_row("mb-app-update")
                .gap(8.0)
                .continuous_corners()
                .pressable(0.98)
                .on_press(move |st: &mut UiState| {
                    let cmd = url.clone().map_or(
                        UiCommand::RestartToApplyAppUpdate,
                        UiCommand::OpenAppReleasePage,
                    );
                    st.dispatch(cmd);
                })
                .child(heading)
                .child(hint.group_color(p.accent_ink)),
        );
    }
    if let Some(sub) = app.active_subscription() {
        let usage = app.resolve_subscription_usage_view(Some(sub));
        let usage_el = if usage.source_state != UsageSourceState::Unconfigured
            && let Some(total) = usage.quota_bytes
        {
            let ratio = crate::pages::usage_ratio(usage.used_bytes, total);
            let mut r = inline_row(6.0)
                .key("mb-sub-usage")
                .child(progress_bar(ratio, 44.0, false, p));
            let badge = match usage.source_state {
                _ if usage.is_manual_calibrated() => Some("校准"),
                _ if usage.is_sync_degraded() => Some("失败·估"),
                UsageSourceState::LocalEstimate => Some("估"),
                _ => None,
            };
            if let Some(label) = badge {
                let (ink, _) = usage_source_badge_colors(&usage, p);
                r = r.child(
                    styled_text(label, sans(10.0, 500.0), ink)
                        .key("mb-sub-est-badge")
                        .group_color(p.accent_ink),
                );
            }
            r.child(
                p.mono_caption(compact_quota(usage.used_bytes, total))
                    .key("mb-sub-quota")
                    .group_color(p.accent_ink),
            )
        } else {
            el()
        };
        footer = footer.child(
            footer_row("mb-sub-item")
                .gap(10.0)
                .on_press(|st: &mut UiState| st.go(Page::Settings))
                .child(item_title(format!("订阅 {}", sub.name), 400.0, p.ink))
                .child(usage_el),
        );
    }

    let shortcut = |key: &str, label: &str, keys: &str| {
        footer_row(key)
            .child(styled_text(label, sans(13.0, 400.0), p.ink).group_color(p.accent_ink))
            .child(p.note(keys).group_color(p.accent_ink))
    };
    footer
        .child(
            shortcut("mb-open-main", "打开 Meowoo", "⌘O")
                .on_press(|st: &mut UiState| st.go(Page::Overview)),
        )
        .child(shortcut("mb-quit", "退出", "⌘Q").on_press_tx(crate::quit_app))
}

fn tun_hero_notice(app: &AppState, p: &Palette) -> Option<(String, rune::Color)> {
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
    if total >= 1024 * 1024 * 1024 {
        let used_gb = used as f64 / crate::state::BYTES_PER_GB;
        let limit = crate::state::quota_gb_label(total, 0.05);
        format!("{used_gb:.1} / {limit} GB")
    } else {
        crate::state::quota_label(used, total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn compact_quota_and_usage_editor_keep_distinct_rounding() {
        let gb = 1_u64 << 30;
        let mut ui = UiState::new(meowoo_model::AppState::default(), None);
        ui.app.settings.active_subscription_id = Some("plan".into());
        for (total, compact, editor) in [
            (gb, "0.5 / 1 GB", "1"),
            (gb + gb / 32, "0.5 / 1 GB", "1.0"),
            (gb + gb / 16, "0.5 / 1.1 GB", "1.1"),
            (gb * 3 / 2, "0.5 / 1.5 GB", "1.5"),
        ] {
            ui.app.settings.subscriptions = [meowoo_model::SubscriptionMeta {
                id: "plan".into(),
                total_bytes: Some(total),
                ..Default::default()
            }]
            .into();
            ui.open_stats_usage_modal();
            assert_eq!(ui.stats_modal_quota_edit.text, editor);
            assert_eq!(compact_quota(gb / 2, total), compact);
        }
        assert_eq!(
            compact_quota(gb / 4, gb / 2),
            crate::state::quota_label(gb / 4, gb / 2)
        );
    }

    #[test]
    fn history_tail_keeps_only_recent_samples_when_the_deque_wraps() {
        let mut history = std::collections::VecDeque::with_capacity(50);
        let mut buf = [0; 40];
        assert!(history_tail(&history, &mut buf).is_empty());
        history.extend(0..50);
        history.drain(..25);
        history.extend(50..75);
        assert!(!history.as_slices().1.is_empty());
        assert!(history_tail(&history, &mut buf).iter().copied().eq(35..75));
        history.drain(..47);
        assert_eq!(history_tail(&history, &mut buf), [72, 73, 74]);
    }
}
