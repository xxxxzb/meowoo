//! Overview page:
//! - Row 1: Real-time Proxy/Direct stacked area chart + live rates (left) & Today's traffic split,
//!   compact active connections, and compact dual-process memory (right).
//! - Row 2: Streamlined current exit card (left) & Subscription usage ring card with estimation
//!   badge and direct navigation to `Page::Stats` (right).
//! - Row 3: Today's top destination hosts with Proxy/Direct/Reject route tags (left) & Today's
//!   rule hits ranked by connection count (right).

#[cfg(test)]
use std::cell::Cell;

use std::cell::OnceCell;

use crate::layout::{
    ElementExt, bottom_row, card_row, dot, flex_col, full_row, inline_row, page_stage, row_strip,
    split_row, stack, styled_text,
};
use meowoo_model::format::{
    format_bytes, format_bytes_parts, format_count, format_rate, format_relative_unix,
};
use meowoo_model::{
    Page, SplitPeriodData, StatsTab, SubscriptionMeta, TrafficRoute, TrafficWindow, UiCommand,
    UsageSourceState,
};
use rune::{Cursor, El, col, el, icon, memo, row};

#[cfg(test)]
thread_local! {
    static OVERVIEW_NON_WAVE_BUILDS: Cell<usize> = const { Cell::new(0) };
    static OVERVIEW_TODAY_SPLIT_CALLS: Cell<usize> = const { Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_overview_build_counts() {
    OVERVIEW_NON_WAVE_BUILDS.with(|c| c.set(0));
    OVERVIEW_TODAY_SPLIT_CALLS.with(|c| c.set(0));
}

#[cfg(test)]
pub(crate) fn overview_non_wave_build_count() -> usize {
    OVERVIEW_NON_WAVE_BUILDS.with(Cell::get)
}

#[cfg(test)]
pub(crate) fn overview_today_split_call_count() -> usize {
    OVERVIEW_TODAY_SPLIT_CALLS.with(Cell::get)
}

use crate::chart::{proxy_direct_stacked_chart, traffic_live_waveform, usage_ring_chart};
use crate::exit_stability::Observation;
use crate::icons;
use crate::state::UiState;
use crate::theme::{Palette, mono, sans};
use crate::widgets::ButtonStyle::{Primary, Tonal};
use crate::widgets::{progress_bar_fluid_colored, tag};

/// Stable horizontal slot width for the Overview proxy rate column so digit-count shifts across
/// `B/s`, `KB/s`, and `MB/s` never push the right-hand direct column sideways, while still fitting
/// comfortably inside the 960x640 minimum window width.
const RATE_PROXY_COL_MIN_W: f32 = 160.0;
const RATE_COLS_GAP: f32 = 24.0;

fn route_bar(s: &UiState, p: &Palette) -> El {
    let mut bar = full_row(8.0).key("ov-route-bar").flex_wrap();
    if s.app.core_is_serving() {
        if !s.app.is_taking_over_traffic() {
            bar.push_child(p.tonal(
                "ov-enable-sysproxy",
                "开启系统代理",
                UiState::toggle_system_proxy,
            ));
        }
        if let Some(port) = s.app.active_port {
            bar.push_child(
                p.nav_button("ov-copy-proxy", "复制本地代理地址", 28.0)
                    .px(10.0)
                    .child(p.label(format!("复制代理地址 · {}", port.get())))
                    .on_press_tx(|st: &mut UiState, tx| {
                        let Some(port) = st.app.active_port.filter(|_| st.app.core_is_serving())
                        else {
                            return;
                        };
                        st.copy_text(tx, format!("http://127.0.0.1:{port}"), "已复制本地代理地址");
                    }),
            );
        } else {
            bar.push_child(p.note("正在确认本地端口…"));
        }
    }
    bar.children([
        el().grow(1.0),
        p.tonal("ov-diagnose", "网站诊断", |st| st.go(Page::Dns)),
        p.ghost("ov-privacy", "截图隐私", false, |st| {
            st.send_action(UiCommand::SetPrivacyMode(true))
        }),
    ])
}

pub fn view(s: &UiState, p: &Palette) -> El {
    if s.shows_overview_welcome() {
        let intro =
            "导入订阅链接或本地配置，选择节点后开启系统代理。也可以只在需要的应用中指定本地代理。";
        let welcome = col()
            .padding(28.0)
            .gap(16.0)
            .children([
                styled_text("添加第一份订阅", sans(22.0, 600.0), p.ink),
                styled_text(intro, sans(13.0, 400.0), p.ink2).wrap(),
                inline_row(16.0).children([
                    p.button("ov-add-sub", Primary, &icons::PLUS, "添加订阅", |st| {
                        st.go(Page::Proxies)
                    }),
                    styled_text("选择节点   ›   开启系统代理", sans(12.0, 500.0), p.ink3),
                ]),
            ])
            .in_page_card("ov-welcome", p);
        return stack(16.0).child(welcome).child(route_bar(s, p));
    }

    let app = &s.app;
    let palette_key = p.appearance_key();
    let ov_base = (
        s.overview_data_rev,
        palette_key,
        app.traffic_accounting.as_of_unix,
    );
    let chart = || el().full_width("ov-traffic-chart").pt(8.0);

    let (stage_key, chart_el) = if s.traffic_window == TrafficWindow::Wave {
        let wave_active = app.core_is_serving();
        let [proxy_amp, direct_amp] = if s.bridge.is_some() && wave_active {
            [s.traffic_wave_proxy_amp, s.traffic_wave_direct_amp]
        } else {
            crate::state::wave_targets(app)
        };
        let wave =
            traffic_live_waveform(s.traffic_wave_phase, proxy_amp, direct_amp, wave_active, p);
        ("ov-stage-wave", chart().px(16.0).child(wave))
    } else {
        let sample_n = s.traffic_window.sample_count();
        let mut proxy = [0; TrafficWindow::Minutes5.sample_count()];
        let mut direct = [0; TrafficWindow::Minutes5.sample_count()];
        let proxy_slice = crate::chart::history_tail(&app.proxy_history, &mut proxy[..sample_n]);
        let direct_slice = crate::chart::history_tail(&app.direct_history, &mut direct[..sample_n]);
        let chart_version = (s.traffic_window, palette_key, proxy_slice, direct_slice);
        let history = memo("ov-traffic-chart", chart_version, || {
            chart()
                .pl(12.0)
                .pr(8.0)
                .child(proxy_direct_stacked_chart(proxy_slice, direct_slice, p))
        });
        ("ov-stage-history", history)
    };
    let chart_stage = page_stage(stage_key).child(chart_el);

    let window_seg = p.segments(
        "overview:window-seg",
        s.traffic_window,
        [
            ("win-wave", "波形", TrafficWindow::Wave),
            ("win-60s", "60 秒", TrafficWindow::Seconds60),
            ("win-5m", "5 分钟", TrafficWindow::Minutes5),
        ],
        |st, window| st.traffic_window = window,
    );
    let rate_column = |prefix: &str, label: &str, bps, (mark, ink, value_color)| {
        let key = |suffix: &str| [prefix, suffix].concat();
        let (num, unit) = format_rate(bps);
        let title = inline_row(6.0)
            .child(dot(7.0, mark))
            .child(p.label(label).color(ink));
        let value = styled_text(num, mono(34.0, 500.0).lh(38.0), value_color).key(key("-num"));
        let unit = styled_text(unit, sans(12.5, 400.0), p.ink2)
            .key(key("-unit"))
            .pb(4.0);
        col()
            .key(key("-col"))
            .gap(5.0)
            .child(title)
            .child(bottom_row(6.0).key(key("-rate")).child(value).child(unit))
    };
    let proxy_colors = (p.accent_fill, p.accent_text, p.ink);
    let direct_colors = (p.up, p.up_ink, p.up_ink);
    let proxy = rate_column("ov-proxy", "代理", app.current_proxy_bps, proxy_colors);
    let direct = rate_column("ov-direct", "直连", app.current_direct_bps, direct_colors);

    let left_traffic = col().flexible().pb(10.0).children([
        split_row(10.0)
            .px(20.0)
            .pt(16.0)
            .child(p.label("实时流量"))
            .child(inline_row(12.0).child(p.traffic_legend()).child(window_seg)),
        row()
            .key("ov-rate-row")
            .px(20.0)
            .pt(16.0)
            .pb(4.0)
            .gap(RATE_COLS_GAP)
            .live_value()
            .child(proxy.min_w(RATE_PROXY_COL_MIN_W))
            .child(direct),
        chart_stage,
    ]);

    let today_cell = OnceCell::new();
    let get_today = || -> &SplitPeriodData {
        today_cell.get_or_init(|| {
            #[cfg(test)]
            OVERVIEW_TODAY_SPLIT_CALLS.with(|c| c.set(c.get() + 1));
            app.overview_split()
        })
    };

    let connections = app.connections.connections.len();
    let right_stats_version = (
        ov_base,
        connections,
        app.client_memory_bytes,
        app.core_memory_bytes,
        app.memory_peak_bytes,
    );
    let right_stats = memo("ov-right-stats", right_stats_version, || {
        #[cfg(test)]
        OVERVIEW_NON_WAVE_BUILDS.with(|c| c.set(c.get() + 1));
        col()
            .key("ov-right-stats")
            .w(292.0)
            .my(14.0)
            .border_sides([0.0, 0.0, 0.0, 1.0], p.line)
            .children([
                today_traffic_cell(get_today(), p),
                compact_connections_cell(s, p),
                compact_memory_cell(s, p),
            ])
    });

    let traffic_card = col()
        .ambient_glow(
            [0.24, 0.16],
            [360.0, 200.0],
            p.accent_fill.alpha(if p.dark { 0.11 } else { 0.06 }),
        )
        .child(card_row(0.0).child(left_traffic).child(right_stats))
        .in_page_card("ov-traffic-card", p);

    let active = app.active_subscription();
    let active_sub_key = active.map(|sub| {
        (
            sub.id.as_str(),
            sub.name.as_str(),
            sub.used_bytes,
            sub.total_bytes,
            sub.updated_at_unix,
        )
    });
    let mid_row_version = (
        ov_base,
        app.mode,
        app.settings.subscriptions.len(),
        app.settings.active_subscription_id.as_deref(),
        active_sub_key,
        app.proxies.proxies.len(),
        (s.chain_target.as_deref(), s.chain_expanded),
        (app.exit_ip.as_deref(), app.exit_location.as_deref()),
    );
    let panel_row = |key: &str, delay| card_row(16.0).key(key).enter_delay(delay);
    let mid_row = memo("ov-mid-row", mid_row_version, || {
        #[cfg(test)]
        OVERVIEW_NON_WAVE_BUILDS.with(|c| c.set(c.get() + 1));
        let mid = panel_row("ov-mid-row", 0.025)
            .child(exit_card(s, p))
            .child(subscription_usage_card(s, active, p));
        if let Some(paths) = super::chains::overview(s, p) {
            stack(16.0).child(paths).child(mid)
        } else {
            mid
        }
    });

    let bottom_row_version = (ov_base, connections, app.rules.rules.len());
    let bottom_row = memo("ov-bottom-row", bottom_row_version, || {
        #[cfg(test)]
        OVERVIEW_NON_WAVE_BUILDS.with(|c| c.set(c.get() + 1));
        panel_row("ov-bottom-row", 0.050)
            .child(top_hosts_card(get_today(), p))
            .child(rule_hits_card(s, p))
    });

    stack(16.0).children([route_bar(s, p), traffic_card, mid_row, bottom_row])
}

fn today_traffic_cell(today: &SplitPeriodData, p: &Palette) -> El {
    let (total_val, total_unit) = format_bytes_parts(today.total_bytes);

    let denom = today.share_denominator();
    let fraction = |bytes: u64| {
        if bytes == 0 || denom == 0 {
            0.0
        } else {
            ((bytes as f64 / denom as f64) as f32).max(0.025)
        }
    };
    let proxy = fraction(today.proxy_bytes);
    let direct = fraction(today.direct_bytes);
    let scale = (proxy + direct).max(1.0);
    let (proxy_frac, direct_frac) = (proxy / scale, direct / scale);

    let mut ratio_track = row()
        .full_width("ov-today-ratio-bar")
        .h(7.0)
        .radius(3.5)
        .clip_rounded(3.5)
        .fill(p.bar_track);
    if proxy_frac > 0.0 {
        ratio_track.push_child(el().grow(proxy_frac).h_full().fill(p.accent_fill));
    }
    if proxy_frac > 0.0 && direct_frac > 0.0 {
        ratio_track.push_child(el().w(1.5).h_full().fill(p.card_top));
    }
    if direct_frac > 0.0 {
        ratio_track.push_child(el().grow(direct_frac).h_full().fill(p.up));
    }
    let remainder = (1.0 - proxy_frac - direct_frac).max(0.0);
    if remainder > 0.005 && (proxy_frac > 0.0 || direct_frac > 0.0) {
        ratio_track.push_child(el().grow(remainder).h_full());
    }

    let rows = ["ov-today-proxy", "ov-today-direct"]
        .into_iter()
        .zip(p.traffic_shares(today))
        .map(|(key, (label, dot, bytes, pct))| {
            split_row(8.0).key(key).children([
                inline_row(6.0)
                    .child(crate::layout::dot(6.0, dot))
                    .child(p.small_detail(label)),
                inline_row(8.0)
                    .child(styled_text(format_bytes(bytes), mono(11.5, 500.0), p.ink))
                    .child(p.mono_caption(format!("{pct:.0}%")).w(32.0)),
            ])
        });

    stack(10.0)
        .key("ov-today-cell")
        .grow(1.0)
        .px(20.0)
        .pt(2.0)
        .pb(12.0)
        .justify_center()
        .children([
            split_row(0.0)
                .child(styled_text("今日流量", sans(11.5, 500.0), p.ink3))
                .child(p.caption("本地时间")),
            bottom_row(5.0)
                .full_width("ov-today-total")
                .live_value()
                .child(styled_text(total_val, mono(26.0, 600.0).lh(28.0), p.ink))
                .child(p.detail(total_unit).pb(2.0)),
            ratio_track,
            stack(5.0).children(rows),
        ])
}

fn compact_connections_cell(s: &UiState, p: &Palette) -> El {
    let (tcp_count, udp_count) = s.app.tcp_udp_counts();
    split_row(8.0)
        .key("ov-conn-cell")
        .insets(20.0, 11.0)
        .border_sides([1.0, 0.0, 0.0, 0.0], p.line)
        .live_value()
        .children([
            bottom_row(6.0).children([
                p.caption("活跃连接").pb(1.0),
                p.metric(s.app.connections.connections.len().to_string())
                    .key("ov-conn-count"),
                p.small("条").pb(1.0),
            ]),
            p.mono_caption(format!("TCP {tcp_count} · UDP {udp_count}")),
        ])
}

fn compact_memory_cell(s: &UiState, p: &Palette) -> El {
    let (mem_val, mem_unit) = if s.app.has_memory_sample() {
        format_bytes_parts(s.app.total_memory_bytes())
    } else {
        ("—".into(), "")
    };
    let peak_label = if s.app.memory_peak_bytes > 0 {
        format!("峰值 {}", format_bytes(s.app.memory_peak_bytes))
    } else {
        "峰值 —".into()
    };
    let mut total_part = bottom_row(4.0).key("ov-mem-total").child(p.metric(mem_val));
    if !mem_unit.is_empty() {
        total_part.push_child(p.small(mem_unit).pb(1.0));
    }

    let val_row = row_strip(6.0).items_end().children([
        p.caption("内存").pb(1.0),
        total_part,
        el().flexible().child(
            row().w_full().min_w(0.0).justify_end().child(
                p.caption(peak_label)
                    .key("ov-mem-peak")
                    .pb(1.0)
                    .truncate_to_fit(),
            ),
        ),
    ]);

    let memory = |key: &str, label: &str, bytes: Option<u64>| {
        let value = bytes.map(format_bytes).unwrap_or_else(|| "—".into());
        inline_row(4.0)
            .key(key)
            .child(p.caption(label))
            .child(p.mono_detail(value))
    };
    let breakdown_row = full_row(8.0).key("ov-mem-breakdown").children([
        memory("ov-mem-client", "界面", s.app.client_memory_bytes),
        p.caption("·"),
        memory("ov-mem-core", "内核", s.app.core_memory_bytes),
    ]);
    stack(4.0)
        .key("ov-mem-cell")
        .px(20.0)
        .section_break(10.0, p)
        .pb(2.0)
        .justify_center()
        .child(val_row)
        .child(breakdown_row)
}

fn exit_card(s: &UiState, p: &Palette) -> El {
    let exit = s.app.resolved_exit();
    let observed = s.exit_stability.status(&s.app, &exit.name);
    let (label, value, color) = match (observed, exit.stability) {
        (Some(Observation::Failures(count)), _) => {
            ("稳定性 · 5 分钟", format!("失败 {count} 次"), p.warn_ink)
        }
        (Some(Observation::Flowing), _) => ("稳定性 · 5 分钟", "通畅".into(), p.good_ink),
        (_, Some(rate)) => ("稳定性 · 测速", rate, p.ink),
        (Some(Observation::Waiting), None) => ("稳定性", "观察中".into(), p.ink3),
        (None, None) => ("稳定性", "—".into(), p.ink3),
    };
    let top = p.exit_header(
        12.0,
        &exit.badge,
        true,
        styled_text(exit.name, sans(18.0, 600.0), p.ink).truncate_to_fit(),
        p.hint(exit.subtitle).truncate_to_fit(),
        exit.delay_ms,
    );

    let mut hops_row = full_row(5.0);
    let hop_count = exit.route_hops.len();
    for (idx, hop) in exit.route_hops.into_iter().enumerate() {
        if idx > 0 {
            hops_row.push_child(p.caption("›"));
        }
        let (fill, border, text) = if idx + 1 == hop_count {
            (
                p.accent_soft,
                p.accent_line,
                styled_text(hop, sans(11.0, 500.0), p.accent_text),
            )
        } else {
            (p.tag_bg, p.line, p.small(hop))
        };
        let chip = el()
            .min_w(0.0)
            .shrink()
            .h(21.0)
            .px(7.0)
            .framed(5.0, fill, border)
            .center();
        hops_row.push_child(chip.child(text.truncate_to_fit()));
    }

    let field = |key: &str, title, value: Option<String>, font: fn(f32, f32) -> rune::TextStyle| {
        let value = value.unwrap_or_else(|| "—".into());
        let text = styled_text(value, font(12.5, 400.0), p.ink);
        flex_col(3.0)
            .key(key)
            .child(p.fine_print(title))
            .child(text.truncate_to_fit())
    };
    let ip = field("ov-exit-ip", "出口 IP", exit.exit_ip, mono);
    let location = field("ov-exit-location", "所在地", exit.location, sans);
    let stability = col()
        .key("ov-exit-stability")
        .w(84.0)
        .gap(3.0)
        .child(p.fine_print(label))
        .child(p.emphasis(value).color(color).truncate_to_fit());
    let foot = row_strip(12.0)
        .key("ov-exit-foot")
        .section_break(12.0, p)
        .children([ip, location, stability]);

    let state = match &s.app.exit_ip {
        _ if s.app.exit_pending => "检测中",
        _ if s.app.exit_failed => "检测失败",
        Some(_) => "已检测",
        None => "未检测",
    };
    let mut probe_label = format!("Cloudflare · {state}");
    if let Some(time) = s.app.exit_checked_at {
        probe_label.push_str(" · ");
        probe_label.push_str(&format_relative_unix(time, crate::state::unix_now()));
    }
    let (action, ink) = if s.app.exit_failed {
        ("重试", p.warn_ink)
    } else {
        ("检测出口", p.ink3)
    };
    let probe = full_row(6.0).children([
        p.caption(probe_label)
            .color(ink)
            .key("ov-probe-state")
            .flexible()
            .wrap(),
        p.tonal("ov-refresh-exit", action, |st| {
            st.send_action(UiCommand::RefreshExit)
        }),
    ]);
    col()
        .ambient_glow(
            [0.88, 0.14],
            [220.0, 140.0],
            p.accent_fill.alpha(if p.dark { 0.08 } else { 0.045 }),
        )
        .padding(18.0)
        .gap(12.0)
        .children([
            split_row(0.0).children([
                p.label(if s.app.mode == meowoo_model::OutboundMode::Rule {
                    "主策略出口"
                } else {
                    "所选出口"
                }),
                if s.app.settings.subscriptions.is_empty() && !crate::state::has_leaf_nodes(&s.app)
                {
                    p.ghost("ov-add-sub", "添加订阅", true, |st| {
                        st.subscriptions.add_open = true;
                        st.go(Page::Settings);
                    })
                } else if let Some(group) = s.app.primary_group_name() {
                    p.ghost("ov-switch-exit", "切换", false, move |st| {
                        st.go_to_proxy_group(Some(group.clone()))
                    })
                } else {
                    el()
                },
            ]),
            top,
            hops_row,
            probe,
            foot,
        ])
        .in_card(p)
        .key("ov-exit-card")
        .weighted(1.08)
}

fn usage_footnote(usage: &meowoo_model::ResolvedUsageView) -> String {
    let delta = usage.post_anchor_delta_bytes;
    let baseline = |prefix: &str, base, change: &str| {
        let baseline = format_bytes(base);
        if delta > 0 {
            format!("{prefix} {baseline} + {change} {}", format_bytes(delta))
        } else {
            format!("{prefix} {baseline}")
        }
    };
    match (usage.source_state, usage.anchor_baseline_bytes) {
        (_, base) if usage.is_manual_calibrated() => base.map_or_else(
            || "手动校准已生效".into(),
            |b| baseline("手动校准已生效 · 基准", b, "新增"),
        ),
        (UsageSourceState::LocalEstimate, base) if usage.is_sync_degraded() => base.map_or_else(
            || "同步失败 · 按本周期本地代理流量估算".into(),
            |b| baseline("同步失败 · 沿用基准", b, "新增"),
        ),
        (UsageSourceState::LocalEstimate, _) => usage
            .calibration_label
            .clone()
            .unwrap_or_else(|| "按本周期本地代理流量与节点倍率估算".into()),
        (UsageSourceState::ProviderData, Some(b)) if delta > 0 => {
            baseline("机场基准", b, "同步后新增")
        }
        (UsageSourceState::ProviderData, _) => match &usage.expire_date {
            Some(exp) => format!("到期 {exp} · 每月 {} 日重置", usage.reset_day),
            None => format!("每月 {} 日重置", usage.reset_day),
        },
        (UsageSourceState::Unconfigured, _) => String::new(),
    }
}

fn subscription_usage_card(s: &UiState, active: Option<&SubscriptionMeta>, p: &Palette) -> El {
    let usage = s.app.resolve_subscription_usage_view(active);
    let active_sub_id = active.map(|sub| sub.id.clone());
    let open_stats = move |st: &mut UiState| {
        st.app.stats.tab = StatsTab::Usage;
        st.app.stats.selected_subscription_id = active_sub_id.clone();
        st.go(Page::Stats);
    };

    let (ring_color, _, _) = p.usage_colors(usage.alert_level);

    let center_label = usage
        .usage_pct
        .map(|pct| format!("{pct:.0}%"))
        .unwrap_or_else(|| "—".into());
    let ring_sub = match usage.source_state {
        UsageSourceState::Unconfigured => "未设置",
        _ if usage.is_manual_calibrated() => "校准",
        UsageSourceState::ProviderData => "已用",
        UsageSourceState::LocalEstimate => "估算",
    };
    let header = split_row(8.0).children([
        inline_row(8.0)
            .child(p.label("订阅用量"))
            .child(p.usage_source("ov-usage-source-badge", &usage)),
        inline_row(3.0)
            .key("ov-usage-go-stats")
            .h(26.0)
            .px(8.0)
            .radius(6.0)
            .hover(p.nav_hover)
            .cursor(Cursor::Pointer)
            .on_press(open_stats.clone())
            .child(p.label("查看统计"))
            .child(icon(&icons::CHEVRON_RIGHT, 12.0).color(p.ink3)),
    ]);

    let name = p
        .subheading(active.map_or_else(
            || usage.subscription_name.clone(),
            |sub| s.app.settings.subscription_label(sub),
        ))
        .key("ov-usage-sub-name")
        .truncate_to_fit();
    let details = if let Some(quota) = usage.quota_bytes {
        let over = usage.used_bytes > quota;
        let alert = p.usage_alert("ov-usage-alert-badge", usage.alert_level, true, over);
        let title_row = full_row(8.0).child(name).children(alert);

        let amount_text = crate::state::quota_label(usage.used_bytes, quota);
        let balance = super::balance_label(&usage, quota, over);
        let remain_text = format!("{balance} · 余 {} 天重置", usage.days_remaining);
        let note_ink = if usage.is_sync_degraded() {
            p.warn_ink
        } else {
            p.ink3
        };
        let footnote = styled_text(usage_footnote(&usage), sans(11.0, 400.0).lh(16.0), note_ink);
        flex_col(6.0).children([
            title_row,
            styled_text(amount_text, mono(13.5, 600.0), p.ink)
                .key("ov-usage-amount")
                .truncate_to_fit(),
            p.small_detail(remain_text)
                .key("ov-usage-meta")
                .truncate_to_fit(),
            footnote.key("ov-usage-footnote").paragraph(),
        ])
    } else {
        let sub_hint = if usage.raw_proxy_bytes > 0 {
            format!(
                "本周期已记录代理流量 {}，配置套餐总额后即可启用估算与提醒。",
                format_bytes(usage.raw_proxy_bytes)
            )
        } else {
            "当前订阅未返回流量头，可在统计页设置套餐总额以启用本地估算。".into()
        };

        flex_col(7.0).children([
            name,
            styled_text(sub_hint, sans(11.5, 400.0).lh(17.0), p.ink3)
                .key("ov-usage-meta")
                .wrap(),
            row().pt(2.0).child(p.button(
                "ov-usage-setup-btn",
                Tonal,
                &icons::SETTINGS,
                "配置估算",
                open_stats,
            )),
        ])
    };

    let body = full_row(14.0).grow(1.0).children([
        usage_ring_chart(usage.usage_pct, ring_color, center_label, ring_sub, p),
        details,
    ]);

    let mut c = col().padding(18.0).gap(12.0).child(header).child(body);
    if let Some(label) = usage.budget_label() {
        c.push_child(p.label(label).key("ov-daily-budget").wrap());
    }
    p.usage_card(&usage, c).key("ov-usage-card").flexible()
}

fn route_pill(key: String, route: TrafficRoute, p: &Palette) -> El {
    let (label, fg, bg) = match route {
        TrafficRoute::Proxy => ("代理", p.accent_text, p.accent_soft),
        TrafficRoute::Direct => (
            "直连",
            p.up_ink,
            p.up.alpha(if p.dark { 0.16 } else { 0.14 }),
        ),
        TrafficRoute::Reject => ("拦截", p.bad_ink, p.bad_soft),
    };
    el().key(key).child(
        el().h(19.0)
            .px(6.0)
            .radius(5.0)
            .fill(bg)
            .center()
            .child(styled_text(label, sans(10.5, 500.0), fg)),
    )
}

fn ranking_card(
    key: &str,
    title: &str,
    scope: &str,
    empty_key: &str,
    empty_label: &str,
    rows: impl ExactSizeIterator<Item = El>,
    p: &Palette,
) -> El {
    let mut list = stack(11.0);
    if rows.len() == 0 {
        list.push_child(
            el().key(empty_key)
                .py(24.0)
                .center()
                .child(p.note(empty_label)),
        );
    } else {
        list.extend_children(rows);
    }
    col()
        .padding(18.0)
        .gap(14.0)
        .child(split_row(0.0).child(p.label(title)).child(p.caption(scope)))
        .child(list)
        .in_flex_card(key, p)
}

fn top_hosts_card(today: &SplitPeriodData, p: &Palette) -> El {
    let rows = today
        .top_domains
        .iter()
        .take(5)
        .enumerate()
        .map(|(idx, item)| {
            let route = item.route();
            full_row(10.0).key(format!("ov-host-row-{idx}")).children([
                tag(&item.badge, p),
                p.rank_description(item, &item.subtitle, true, 1.0),
                route_pill(format!("ov-host-route-{idx}"), route, p),
                p.mono_value(format_bytes(item.bytes)).color(p.ink2),
            ])
        });
    ranking_card(
        "ov-top-hosts-card",
        "流量最多的目标",
        "当前活跃连接",
        "ov-hosts-empty",
        "暂无活跃目标",
        rows,
        p,
    )
}

fn rule_hits_card(s: &UiState, p: &Palette) -> El {
    let hits = s.app.today_top_rule_hits();
    let rows = hits.into_iter().enumerate().map(|(idx, h)| {
        let bar_color = match h.route {
            TrafficRoute::Reject => p.bad,
            TrafficRoute::Direct => p.up,
            TrafficRoute::Proxy => p.rule_hit_bar_color(&h.policy, false, idx),
        };
        let count = format!("{} 次", format_count(h.connections));
        stack(5.0).key(format!("ov-rule-row-{idx}")).children([
            full_row(8.0).children([
                inline_row(6.0).flexible().children([
                    p.label(h.rule_text).color(p.ink).truncate_to_fit(),
                    p.caption(format!("→ {}", h.policy)).truncate_to_fit(),
                ]),
                inline_row(6.0).children([
                    styled_text(count, mono(11.0, 500.0), p.ink2),
                    styled_text(format!("{}%", h.pct), mono(10.5, 400.0), p.ink3),
                ]),
            ]),
            progress_bar_fluid_colored(h.pct as f32 / 100.0, bar_color, p),
        ])
    });
    ranking_card(
        "ov-rule-hits-card",
        "规则命中",
        "当前活跃连接 · 按连接数",
        "ov-rules-empty",
        "当前连接暂无规则命中",
        rows,
        p,
    )
}
