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
use std::collections::VecDeque;

use meowoo_model::format::{format_bytes, format_bytes_parts, format_count, format_rate};
use meowoo_model::{
    Page, SplitPeriodData, SplitRankItem, StatsTab, TrafficRoute, TrafficWindow, UsageAlertLevel,
    UsageSourceState,
};
use rune::{Cursor, El, MotionIntent, Transition, col, el, icon, memo, row, text};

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

use crate::chart::{
    proxy_direct_stacked_chart, target_traffic_wave_amplitude, traffic_live_waveform,
    usage_ring_chart,
};
use crate::exit_stability::Observation;
use crate::icons;
use crate::state::UiState;
use crate::theme::{Palette, mono, motion, sans};
use crate::widgets::{
    button_ghost, button_primary, button_tonal, card, country_badge_box, pill,
    progress_bar_fluid_colored, seg_container, seg_item, tag, usage_source_badge_colors,
};

/// Stable horizontal slot width for the Overview proxy rate column so digit-count shifts across
/// `B/s`, `KB/s`, and `MB/s` never push the right-hand direct column sideways, while still fitting
/// comfortably inside the 960x640 minimum window width.
const RATE_PROXY_COL_MIN_W: f32 = 160.0;
const RATE_COLS_GAP: f32 = 24.0;

fn traffic_history_hash(proxy: &VecDeque<u64>, direct: &VecDeque<u64>, sample_n: usize) -> u64 {
    // 64-bit FNV-1a over the visible window tail with zero allocations.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut mix = |v: u64| {
        h ^= v;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    };
    mix(sample_n as u64);
    mix(proxy.len().min(sample_n) as u64);
    for &v in proxy.iter().rev().take(sample_n) {
        mix(v);
    }
    mix(direct.len().min(sample_n) as u64);
    for &v in direct.iter().rev().take(sample_n) {
        mix(v);
    }
    h
}

fn route_bar(s: &UiState, p: &Palette) -> El {
    let mut bar = row()
        .key("ov-route-bar")
        .w_full()
        .items_center()
        .flex_wrap()
        .gap(8.0);
    if s.app.core_is_serving() {
        if !s.app.is_taking_over_traffic() {
            bar = bar.child(button_tonal(
                "ov-enable-sysproxy",
                None,
                "开启系统代理",
                p,
                |st| {
                    st.dispatch(meowoo_model::UiCommand::ToggleSystemProxy);
                },
            ));
        }
        if let Some(port) = s.app.active_port {
            bar = bar.child(
                el().key("ov-copy-proxy")
                    .role("button")
                    .label("复制本地代理地址")
                    .cursor(Cursor::Pointer)
                    .h(28.0)
                    .px(10.0)
                    .center()
                    .radius(7.0)
                    .hover(p.nav_hover)
                    .child(
                        text(format!("复制代理地址 · {}", port.get()))
                            .font(sans(12.0, 500.0))
                            .color(p.ink2),
                    )
                    .on_press_tx(|st: &mut UiState, tx| {
                        let Some(port) = st.app.active_port.filter(|_| st.app.core_is_serving())
                        else {
                            return;
                        };
                        tx.copy(format!("http://127.0.0.1:{port}"));
                        st.show_toast(
                            meowoo_model::ToastLevel::Success,
                            "已复制本地代理地址",
                            None,
                        );
                    }),
            );
        } else {
            bar = bar.child(
                text("正在确认本地端口…")
                    .font(sans(12.0, 400.0))
                    .color(p.ink3),
            );
        }
    }
    bar.child(el().grow(1.0))
        .child(button_tonal("ov-diagnose", None, "网站诊断", p, |st| {
            st.go(Page::Dns)
        }))
        .child(button_ghost(
            "ov-privacy",
            None,
            "截图隐私",
            false,
            false,
            p,
            |st| {
                let mut cfg = st.app.settings.clone();
                cfg.privacy_mode = true;
                st.dispatch(meowoo_model::UiCommand::SaveSettings(cfg));
            },
        ))
}

pub fn view(s: &UiState, p: &Palette) -> El {
    if s.app.settings.subscriptions.is_empty()
        && s.app.proxies.leaf_node_count() == 0
        && s.app.connections.connections.is_empty()
        && !s.app.is_taking_over_traffic()
        && s.app.session_down_bytes == 0
        && s.app.session_up_bytes == 0
    {
        return col().w_full().gap(16.0).child(card(p).key("ov-welcome").w_full().padding(28.0).gap(16.0)
            .child(text("添加第一份订阅").font(sans(22.0,600.0)).color(p.ink))
            .child(text("导入订阅链接或本地配置，选择节点后开启系统代理。也可以只在需要的应用中指定本地代理。").font(sans(13.0,400.0)).color(p.ink2).wrap())
            .child(row().items_center().gap(16.0)
                .child(button_primary("ov-add-sub",Some(&icons::PLUS),"添加订阅",p,|st|st.go(Page::Proxies)))
                .child(text("选择节点   ›   开启系统代理").font(sans(12.0,500.0)).color(p.ink3)))
            .into_el()).child(route_bar(s,p));
    }

    let (proxy_num, proxy_unit) = format_rate(s.app.current_proxy_bps);
    let (direct_num, direct_unit) = format_rate(s.app.current_direct_bps);
    let palette_key = (p.dark, p.translucent, p.appearance_matched);
    let ov_base = (s.overview_data_rev, palette_key);

    let chart_el = if s.app.traffic_window == TrafficWindow::Wave {
        let wave_active = s.app.core_is_serving();
        let proxy_amp = if s.bridge.is_some() && wave_active {
            s.traffic_wave_proxy_amp
        } else {
            target_traffic_wave_amplitude(s.app.current_proxy_bps, wave_active, 7.0)
        };
        let direct_amp = if s.bridge.is_some() && wave_active {
            s.traffic_wave_direct_amp
        } else {
            target_traffic_wave_amplitude(s.app.current_direct_bps, wave_active, 2.5)
        };
        el().key("ov-traffic-chart")
            .w_full()
            .px(16.0)
            .pt(8.0)
            .child(traffic_live_waveform(
                s.traffic_wave_phase,
                proxy_amp,
                direct_amp,
                wave_active,
                p,
            ))
    } else {
        let sample_n = s.app.traffic_window.sample_count();
        let history_hash =
            traffic_history_hash(&s.app.proxy_history, &s.app.direct_history, sample_n);
        let chart_version = (s.app.traffic_window, palette_key, history_hash);
        memo("ov-traffic-chart", chart_version, || {
            let proxy_slice: Vec<u64> = s
                .app
                .proxy_history
                .iter()
                .rev()
                .take(sample_n)
                .copied()
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            let direct_slice: Vec<u64> = s
                .app
                .direct_history
                .iter()
                .rev()
                .take(sample_n)
                .copied()
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            el().key("ov-traffic-chart")
                .w_full()
                .pl(12.0)
                .pr(8.0)
                .pt(8.0)
                .child(proxy_direct_stacked_chart(&proxy_slice, &direct_slice, p))
        })
    };

    let stage_key = if s.app.traffic_window == TrafficWindow::Wave {
        "ov-stage-wave"
    } else {
        "ov-stage-history"
    };
    let chart_stage = el()
        .key(stage_key)
        .w_full()
        .transition(Transition::blur_replace().springs(motion::PAGE_SPRINGS))
        .child(chart_el);

    let window_seg = seg_container(
        "overview:window-seg",
        p,
        vec![
            seg_item(
                "win-wave",
                "波形",
                s.app.traffic_window == TrafficWindow::Wave,
                p,
                |st| st.app.traffic_window = TrafficWindow::Wave,
            ),
            seg_item(
                "win-60s",
                "60 秒",
                s.app.traffic_window == TrafficWindow::Seconds60,
                p,
                |st| st.app.traffic_window = TrafficWindow::Seconds60,
            ),
            seg_item(
                "win-5m",
                "5 分钟",
                s.app.traffic_window == TrafficWindow::Minutes5,
                p,
                |st| st.app.traffic_window = TrafficWindow::Minutes5,
            ),
        ],
    );

    let proxy_legend_swatch = el().size(8.0, 8.0).radius(2.0).fill(p.accent_fill);
    let legend = row()
        .items_center()
        .gap(12.0)
        .child(
            row()
                .items_center()
                .gap(5.0)
                .child(proxy_legend_swatch)
                .child(text("代理").font(sans(11.0, 400.0)).color(p.ink3)),
        )
        .child(
            row()
                .items_center()
                .gap(5.0)
                .child(el().size(8.0, 8.0).radius(2.0).fill(p.up))
                .child(text("直连").font(sans(11.0, 400.0)).color(p.ink3)),
        );

    let left_traffic = col()
        .grow(1.0)
        .min_w(0.0)
        .pb(10.0)
        .child(
            row()
                .w_full()
                .px(20.0)
                .pt(16.0)
                .items_center()
                .justify_between()
                .gap(10.0)
                .child(text("实时流量").font(sans(12.0, 500.0)).color(p.ink2))
                .child(
                    row()
                        .items_center()
                        .gap(12.0)
                        .child(legend)
                        .child(window_seg),
                ),
        )
        .child(
            row()
                .key("ov-rate-row")
                .px(20.0)
                .pt(16.0)
                .pb(4.0)
                .gap(RATE_COLS_GAP)
                .instant_changes()
                .motion_intent(MotionIntent::STEP)
                .child(
                    col()
                        .key("ov-proxy-col")
                        .min_w(RATE_PROXY_COL_MIN_W)
                        .gap(5.0)
                        .child(
                            row()
                                .items_center()
                                .gap(6.0)
                                .child(el().size(7.0, 7.0).radius(3.5).fill(p.accent_fill))
                                .child(text("代理").font(sans(12.0, 500.0)).color(p.accent_text)),
                        )
                        .child(
                            row()
                                .key("ov-proxy-rate")
                                .items_end()
                                .gap(6.0)
                                .child(
                                    text(proxy_num)
                                        .key("ov-proxy-num")
                                        .font(mono(34.0, 500.0).lh(38.0))
                                        .color(p.ink),
                                )
                                .child(
                                    text(proxy_unit)
                                        .key("ov-proxy-unit")
                                        .font(sans(12.5, 400.0))
                                        .color(p.ink2)
                                        .pb(4.0),
                                ),
                        ),
                )
                .child(
                    col()
                        .key("ov-direct-col")
                        .gap(5.0)
                        .child(
                            row()
                                .items_center()
                                .gap(6.0)
                                .child(el().size(7.0, 7.0).radius(3.5).fill(p.up))
                                .child(text("直连").font(sans(12.0, 500.0)).color(p.up_ink)),
                        )
                        .child(
                            row()
                                .key("ov-direct-rate")
                                .items_end()
                                .gap(6.0)
                                .child(
                                    text(direct_num)
                                        .key("ov-direct-num")
                                        .font(mono(34.0, 500.0).lh(38.0))
                                        .color(p.up_ink),
                                )
                                .child(
                                    text(direct_unit)
                                        .key("ov-direct-unit")
                                        .font(sans(12.5, 400.0))
                                        .color(p.ink2)
                                        .pb(4.0),
                                ),
                        ),
                ),
        )
        .child(chart_stage);

    let today_cell: OnceCell<SplitPeriodData> = OnceCell::new();
    let get_today = || -> &SplitPeriodData {
        today_cell.get_or_init(|| {
            #[cfg(test)]
            OVERVIEW_TODAY_SPLIT_CALLS.with(|c| c.set(c.get() + 1));
            s.app.resolved_today_split()
        })
    };

    let right_stats_version = (
        ov_base,
        s.app.connections.connections.len(),
        s.app.client_memory_bytes,
        s.app.core_memory_bytes,
        s.app.memory_peak_bytes,
        s.app.traffic_accounting.as_of_unix,
    );
    let right_stats = memo("ov-right-stats", right_stats_version, || {
        #[cfg(test)]
        OVERVIEW_NON_WAVE_BUILDS.with(|c| c.set(c.get() + 1));
        col()
            .key("ov-right-stats")
            .w(292.0)
            .my(14.0)
            .border_sides([0.0, 0.0, 0.0, 1.0], p.line)
            .child(today_traffic_cell(get_today(), p))
            .child(compact_connections_cell(s, p))
            .child(compact_memory_cell(s, p))
    });

    let traffic_card = card(p)
        .key("ov-traffic-card")
        .w_full()
        .ambient_glow(
            [0.24, 0.16],
            [360.0, 200.0],
            p.accent_fill.alpha(if p.dark { 0.11 } else { 0.06 }),
        )
        .child(
            row()
                .w_full()
                .items_stretch()
                .child(left_traffic)
                .child(right_stats),
        )
        .into_el();

    let active_sub_key = s.app.active_subscription().map(|sub| {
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
        s.app.mode,
        (
            s.app.settings.subscriptions.len(),
            s.app.settings.active_subscription_id.as_deref(),
            active_sub_key,
        ),
        s.app.proxies.proxies.len(),
        s.app.traffic_accounting.as_of_unix,
        (s.chain_target.as_deref(), s.chain_expanded),
        (s.app.exit_ip.as_deref(), s.app.exit_location.as_deref()),
    );
    let mid_row = memo("ov-mid-row", mid_row_version, || {
        #[cfg(test)]
        OVERVIEW_NON_WAVE_BUILDS.with(|c| c.set(c.get() + 1));
        let mid = row()
            .key("ov-mid-row")
            .w_full()
            .gap(16.0)
            .items_stretch()
            .enter_delay(0.025)
            .child(exit_card(s, p))
            .child(subscription_usage_card(s, p));
        if let Some(paths) = super::chains::overview(s, p) {
            col().w_full().gap(16.0).child(paths).child(mid)
        } else {
            mid
        }
    });

    let bottom_row_version = (
        ov_base,
        s.app.connections.connections.len(),
        s.app.rules.rules.len(),
        s.app.traffic_accounting.as_of_unix,
    );
    let bottom_row = memo("ov-bottom-row", bottom_row_version, || {
        #[cfg(test)]
        OVERVIEW_NON_WAVE_BUILDS.with(|c| c.set(c.get() + 1));
        row()
            .key("ov-bottom-row")
            .w_full()
            .gap(16.0)
            .items_stretch()
            .enter_delay(0.050)
            .child(top_hosts_card(get_today(), p))
            .child(rule_hits_card(s, p))
    });

    col()
        .w_full()
        .gap(16.0)
        .child(route_bar(s, p))
        .child(traffic_card)
        .child(mid_row)
        .child(bottom_row)
}

fn today_traffic_cell(today: &SplitPeriodData, p: &Palette) -> El {
    let (total_val, total_unit) = format_bytes_parts(today.total_bytes);
    let proxy_pct = today.proxy_share_pct();
    let direct_pct = today.direct_share_pct();

    let denom = today.share_denominator();
    let (proxy_frac, direct_frac) = if denom == 0 {
        (0.0_f32, 0.0_f32)
    } else {
        let raw_p = (today.proxy_bytes as f64 / denom as f64) as f32;
        let raw_d = (today.direct_bytes as f64 / denom as f64) as f32;
        let p_f = if today.proxy_bytes > 0 {
            raw_p.max(0.025)
        } else {
            0.0
        };
        let d_f = if today.direct_bytes > 0 {
            raw_d.max(0.025)
        } else {
            0.0
        };
        let sum = p_f + d_f;
        if sum > 1.0 {
            (p_f / sum, d_f / sum)
        } else {
            (p_f, d_f)
        }
    };

    let mut ratio_track = row()
        .key("ov-today-ratio-bar")
        .w_full()
        .h(7.0)
        .radius(3.5)
        .clip_rounded(3.5)
        .fill(p.bar_track);
    if proxy_frac > 0.0 {
        ratio_track = ratio_track.child(el().grow(proxy_frac).h_full().fill(p.accent_fill));
    }
    if proxy_frac > 0.0 && direct_frac > 0.0 {
        ratio_track = ratio_track.child(el().w(1.5).h_full().fill(p.card_top));
    }
    if direct_frac > 0.0 {
        ratio_track = ratio_track.child(el().grow(direct_frac).h_full().fill(p.up));
    }
    let remainder = (1.0 - proxy_frac - direct_frac).max(0.0);
    if remainder > 0.005 && (proxy_frac > 0.0 || direct_frac > 0.0) {
        ratio_track = ratio_track.child(el().grow(remainder).h_full());
    }

    let split_row = |key: &str, dot: rune::Color, label: &str, bytes: u64, pct: f64| {
        row()
            .key(key)
            .w_full()
            .items_center()
            .justify_between()
            .gap(8.0)
            .child(
                row()
                    .items_center()
                    .gap(6.0)
                    .child(el().size(6.0, 6.0).radius(3.0).fill(dot))
                    .child(text(label).font(sans(11.5, 400.0)).color(p.ink2)),
            )
            .child(
                row()
                    .items_center()
                    .gap(8.0)
                    .child(
                        text(format_bytes(bytes))
                            .font(mono(11.5, 500.0))
                            .color(p.ink),
                    )
                    .child(
                        text(format!("{pct:.0}%"))
                            .font(mono(11.0, 400.0))
                            .color(p.ink3)
                            .w(32.0),
                    ),
            )
    };

    let header_meta = "本地时间";

    col()
        .key("ov-today-cell")
        .grow(1.0)
        .w_full()
        .px(20.0)
        .pt(2.0)
        .pb(12.0)
        .justify_center()
        .gap(10.0)
        .child(
            row()
                .w_full()
                .items_center()
                .justify_between()
                .child(text("今日流量").font(sans(11.5, 500.0)).color(p.ink3))
                .child(text(header_meta).font(sans(11.0, 400.0)).color(p.ink3)),
        )
        .child(
            row()
                .key("ov-today-total")
                .w_full()
                .items_end()
                .gap(5.0)
                .instant_changes()
                .motion_intent(MotionIntent::STEP)
                .child(
                    text(total_val)
                        .font(mono(26.0, 600.0).lh(28.0))
                        .color(p.ink),
                )
                .child(
                    text(total_unit)
                        .font(sans(12.0, 400.0))
                        .color(p.ink2)
                        .pb(2.0),
                ),
        )
        .child(ratio_track)
        .child(
            col()
                .w_full()
                .gap(5.0)
                .child(split_row(
                    "ov-today-proxy",
                    p.accent_fill,
                    "代理",
                    today.proxy_bytes,
                    proxy_pct,
                ))
                .child(split_row(
                    "ov-today-direct",
                    p.up,
                    "直连",
                    today.direct_bytes,
                    direct_pct,
                )),
        )
}

fn compact_connections_cell(s: &UiState, p: &Palette) -> El {
    let (tcp_count, udp_count) = s.app.tcp_udp_counts();
    row()
        .key("ov-conn-cell")
        .w_full()
        .px(20.0)
        .py(11.0)
        .items_center()
        .justify_between()
        .gap(8.0)
        .border_sides([1.0, 0.0, 0.0, 0.0], p.line)
        .instant_changes()
        .motion_intent(MotionIntent::STEP)
        .child(
            row()
                .items_end()
                .gap(6.0)
                .child(
                    text("活跃连接")
                        .font(sans(11.0, 400.0))
                        .color(p.ink3)
                        .pb(1.0),
                )
                .child(
                    text(s.app.connections.connections.len().to_string())
                        .key("ov-conn-count")
                        .font(mono(15.0, 600.0))
                        .color(p.ink),
                )
                .child(text("条").font(sans(11.0, 400.0)).color(p.ink2).pb(1.0)),
        )
        .child(
            text(format!("TCP {tcp_count} · UDP {udp_count}"))
                .font(mono(11.0, 400.0))
                .color(p.ink3),
        )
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
    let client_str = s
        .app
        .client_memory_bytes
        .map(format_bytes)
        .unwrap_or_else(|| "—".into());
    let core_str = s
        .app
        .core_memory_bytes
        .map(format_bytes)
        .unwrap_or_else(|| "—".into());

    let mut total_part = row()
        .key("ov-mem-total")
        .items_end()
        .gap(4.0)
        .child(text(mem_val).font(mono(15.0, 600.0)).color(p.ink));
    if !mem_unit.is_empty() {
        total_part = total_part.child(text(mem_unit).font(sans(11.0, 400.0)).color(p.ink2).pb(1.0));
    }

    let val_row = row()
        .w_full()
        .items_end()
        .gap(6.0)
        .child(text("内存").font(sans(11.0, 400.0)).color(p.ink3).pb(1.0))
        .child(total_part)
        .child(
            el().grow(1.0).min_w(0.0).child(
                row().w_full().min_w(0.0).justify_end().child(
                    text(peak_label)
                        .key("ov-mem-peak")
                        .font(sans(11.0, 400.0))
                        .color(p.ink3)
                        .pb(1.0)
                        .min_w(0.0)
                        .truncate(),
                ),
            ),
        );

    let breakdown_row = row()
        .key("ov-mem-breakdown")
        .w_full()
        .items_center()
        .gap(8.0)
        .child(
            row()
                .key("ov-mem-client")
                .items_center()
                .gap(4.0)
                .child(text("界面").font(sans(11.0, 400.0)).color(p.ink3))
                .child(text(client_str).font(mono(11.0, 400.0)).color(p.ink2)),
        )
        .child(text("·").font(sans(11.0, 400.0)).color(p.ink3))
        .child(
            row()
                .key("ov-mem-core")
                .items_center()
                .gap(4.0)
                .child(text("内核").font(sans(11.0, 400.0)).color(p.ink3))
                .child(text(core_str).font(mono(11.0, 400.0)).color(p.ink2)),
        );

    col()
        .key("ov-mem-cell")
        .w_full()
        .px(20.0)
        .pt(10.0)
        .pb(2.0)
        .border_sides([1.0, 0.0, 0.0, 0.0], p.line)
        .justify_center()
        .gap(4.0)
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
    let delay_pill = exit.delay_ms.map(|ms| {
        let (fg, bg) = if ms < 100 {
            (p.good_ink, p.good_soft)
        } else if ms < 180 {
            (p.warn_ink, p.warn_soft)
        } else {
            (p.bad_ink, p.bad_soft)
        };
        pill(format!("{ms} ms"), fg, bg, true)
    });

    let mut top = row()
        .w_full()
        .items_center()
        .gap(12.0)
        .child(country_badge_box(&exit.badge, true, true, p))
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(2.0)
                .child(
                    text(&exit.name)
                        .font(sans(18.0, 600.0))
                        .color(p.ink)
                        .truncate()
                        .min_w(0.0),
                )
                .child(
                    text(&exit.subtitle)
                        .font(sans(11.5, 400.0))
                        .color(p.ink3)
                        .truncate()
                        .min_w(0.0),
                ),
        );
    if let Some(dp) = delay_pill {
        top = top.child(dp);
    }

    let mut hops_row = row().w_full().items_center().gap(5.0);
    let last_idx = exit.route_hops.len().saturating_sub(1);
    for (idx, hop) in exit.route_hops.iter().enumerate() {
        let is_end = idx == last_idx;
        let hop_el = el()
            .min_w(0.0)
            .shrink()
            .h(21.0)
            .px(7.0)
            .radius(5.0)
            .fill(if is_end { p.accent_soft } else { p.tag_bg })
            .border(1.0, if is_end { p.accent_line } else { p.line })
            .center()
            .child(
                text(hop)
                    .truncate()
                    .min_w(0.0)
                    .font(sans(11.0, if is_end { 500.0 } else { 400.0 }))
                    .color(if is_end { p.accent_text } else { p.ink2 }),
            );
        hops_row = hops_row.child(hop_el);
        if !is_end {
            hops_row = hops_row.child(text("›").font(sans(11.0, 400.0)).color(p.ink3));
        }
    }

    let foot = row()
        .key("ov-exit-foot")
        .w_full()
        .pt(12.0)
        .border_sides([1.0, 0.0, 0.0, 0.0], p.line)
        .gap(12.0)
        .child(
            col()
                .key("ov-exit-ip")
                .grow(1.0)
                .min_w(0.0)
                .gap(3.0)
                .child(text("出口 IP").font(sans(10.5, 400.0)).color(p.ink3))
                .child(
                    text(exit.exit_ip.as_deref().unwrap_or("—"))
                        .font(mono(12.5, 400.0))
                        .color(p.ink)
                        .truncate()
                        .min_w(0.0),
                ),
        )
        .child(
            col()
                .key("ov-exit-location")
                .grow(1.0)
                .min_w(0.0)
                .gap(3.0)
                .child(text("所在地").font(sans(10.5, 400.0)).color(p.ink3))
                .child(
                    text(exit.location.as_deref().unwrap_or("—"))
                        .font(sans(12.5, 400.0))
                        .color(p.ink)
                        .truncate()
                        .min_w(0.0),
                ),
        )
        .child(
            col()
                .key("ov-exit-stability")
                .w(84.0)
                .gap(3.0)
                .child(text(label).font(sans(10.5, 400.0)).color(p.ink3))
                .child(
                    text(value)
                        .font(sans(12.5, 500.0))
                        .color(color)
                        .truncate()
                        .min_w(0.0),
                ),
        );

    let state = if s.app.exit_pending {
        "检测中"
    } else if s.app.exit_failed {
        "检测失败"
    } else if s.app.exit_ip.is_some() {
        "已检测"
    } else {
        "未检测"
    };
    let age = s
        .app
        .exit_checked_at
        .map(|time| {
            format!(
                " · {}",
                meowoo_model::format::format_relative_unix(time, crate::state::unix_now())
            )
        })
        .unwrap_or_default();
    let probe = row()
        .w_full()
        .items_center()
        .gap(6.0)
        .child(
            text(format!("Cloudflare · {state}{age}"))
                .key("ov-probe-state")
                .font(sans(11.0, 400.0))
                .color(if s.app.exit_failed {
                    p.warn_ink
                } else {
                    p.ink3
                })
                .grow(1.0)
                .min_w(0.0)
                .wrap(),
        )
        .child(button_tonal(
            "ov-refresh-exit",
            None,
            if s.app.exit_failed {
                "重试"
            } else {
                "检测出口"
            },
            p,
            |st| {
                st.dispatch(meowoo_model::UiCommand::RefreshExit);
            },
        ));
    card(p)
        .key("ov-exit-card")
        .grow(1.08)
        .min_w(0.0)
        .ambient_glow(
            [0.88, 0.14],
            [220.0, 140.0],
            p.accent_fill.alpha(if p.dark { 0.08 } else { 0.045 }),
        )
        .padding(18.0)
        .gap(12.0)
        .child(
            row()
                .w_full()
                .items_center()
                .justify_between()
                .child(
                    text(if s.app.mode == meowoo_model::OutboundMode::Rule {
                        "主策略出口"
                    } else {
                        "所选出口"
                    })
                    .font(sans(12.0, 500.0))
                    .color(p.ink2),
                )
                .child(
                    if s.app.settings.subscriptions.is_empty()
                        && s.app.proxies.leaf_node_count() == 0
                    {
                        button_ghost("ov-add-sub", None, "添加订阅", true, false, p, |st| {
                            st.app.add_sub_open = true;
                            st.go(Page::Settings);
                        })
                    } else if let Some(group) = s.app.primary_group_name() {
                        button_ghost(
                            "ov-switch-exit",
                            None,
                            "切换",
                            false,
                            false,
                            p,
                            move |st| st.go_to_proxy_group(Some(group.clone())),
                        )
                    } else {
                        el()
                    },
                ),
        )
        .child(top)
        .child(hops_row)
        .child(probe)
        .child(foot)
        .into_el()
}

fn subscription_usage_card(s: &UiState, p: &Palette) -> El {
    let usage = s.app.resolved_active_subscription_usage();
    let active_sub_id = s.app.active_subscription().map(|sub| sub.id.clone());

    let (source_fg, source_bg) = usage_source_badge_colors(&usage, p);

    let ring_color = match usage.alert_level {
        UsageAlertLevel::Critical { .. } => p.bad,
        UsageAlertLevel::Warning { .. } => p.warn,
        UsageAlertLevel::None => p.accent_fill,
    };

    let center_label = usage
        .usage_pct
        .map(|pct| format!("{pct:.0}%"))
        .unwrap_or_else(|| "—".into());
    let ring_sub = if usage.source_state == UsageSourceState::Unconfigured {
        "未设置"
    } else if usage.is_manual_calibrated() {
        "校准"
    } else {
        match usage.source_state {
            UsageSourceState::ProviderData => "已用",
            UsageSourceState::LocalEstimate => "估算",
            UsageSourceState::Unconfigured => "未设置",
        }
    };

    let nav_id_header = active_sub_id.clone();
    let header = row()
        .w_full()
        .items_center()
        .justify_between()
        .gap(8.0)
        .child(
            row()
                .items_center()
                .gap(8.0)
                .child(text("订阅用量").font(sans(12.0, 500.0)).color(p.ink2))
                .child(el().key("ov-usage-source-badge").child(pill(
                    usage.source_badge_label(),
                    source_fg,
                    source_bg,
                    false,
                ))),
        )
        .child(
            row()
                .key("ov-usage-go-stats")
                .h(26.0)
                .px(8.0)
                .radius(6.0)
                .items_center()
                .gap(3.0)
                .hover(p.nav_hover)
                .cursor(Cursor::Pointer)
                .on_press(move |st: &mut UiState| {
                    st.app.stats.tab = StatsTab::Usage;
                    st.app.stats.selected_subscription_id = nav_id_header.clone();
                    st.go(Page::Stats);
                })
                .child(text("查看统计").font(sans(12.0, 500.0)).color(p.ink2))
                .child(icon(&icons::CHEVRON_RIGHT, 12.0).color(p.ink3)),
        );

    let details: El = if let Some(quota) = usage.quota_bytes {
        let mut title_row = row().w_full().items_center().gap(8.0).child(
            text(s.app.active_subscription().map_or_else(
                || usage.subscription_name.clone(),
                |sub| s.app.settings.subscription_label(sub),
            ))
            .key("ov-usage-sub-name")
            .font(sans(14.0, 600.0))
            .color(p.ink)
            .truncate()
            .min_w(0.0),
        );
        match usage.alert_level {
            UsageAlertLevel::Warning { threshold_pct } => {
                title_row = title_row.child(el().key("ov-usage-alert-badge").child(pill(
                    format!("达 {threshold_pct}%"),
                    p.warn_ink,
                    p.warn_soft,
                    false,
                )));
            }
            UsageAlertLevel::Critical { .. } => {
                title_row = title_row.child(el().key("ov-usage-alert-badge").child(pill(
                    if usage.used_bytes > quota {
                        "超额"
                    } else {
                        "已用满"
                    },
                    p.bad_ink,
                    p.bad_soft,
                    false,
                )));
            }
            UsageAlertLevel::None => {}
        }

        let amount_text = format!(
            "{} / {}",
            format_bytes(usage.used_bytes),
            format_bytes(quota)
        );
        let remain_text = if usage.used_bytes > quota {
            format!(
                "已超出 {} · 余 {} 天重置",
                format_bytes(usage.used_bytes.saturating_sub(quota)),
                usage.days_remaining
            )
        } else {
            format!(
                "剩余 {} · 余 {} 天重置",
                format_bytes(usage.remaining_bytes.unwrap_or(0)),
                usage.days_remaining
            )
        };
        let footnote = if usage.is_manual_calibrated() {
            match (usage.anchor_baseline_bytes, usage.post_anchor_delta_bytes) {
                (Some(base), delta) if delta > 0 => format!(
                    "手动校准已生效 · 基准 {} + 新增 {}",
                    format_bytes(base),
                    format_bytes(delta)
                ),
                (Some(base), _) => format!("手动校准已生效 · 基准 {}", format_bytes(base)),
                (None, _) => "手动校准已生效".into(),
            }
        } else {
            match usage.source_state {
                UsageSourceState::LocalEstimate => {
                    if usage.is_sync_degraded() {
                        match (usage.anchor_baseline_bytes, usage.post_anchor_delta_bytes) {
                            (Some(base), delta) if delta > 0 => format!(
                                "同步失败 · 沿用基准 {} + 新增 {}",
                                format_bytes(base),
                                format_bytes(delta)
                            ),
                            (Some(base), _) => {
                                format!("同步失败 · 沿用基准 {}", format_bytes(base))
                            }
                            (None, _) => "同步失败 · 按本周期本地代理流量估算".into(),
                        }
                    } else {
                        usage
                            .calibration_label
                            .clone()
                            .unwrap_or_else(|| "按本周期本地代理流量与节点倍率估算".into())
                    }
                }
                UsageSourceState::ProviderData => {
                    if usage.post_anchor_delta_bytes > 0
                        && let Some(base) = usage.anchor_baseline_bytes
                    {
                        format!(
                            "机场基准 {} + 同步后新增 {}",
                            format_bytes(base),
                            format_bytes(usage.post_anchor_delta_bytes)
                        )
                    } else {
                        match &usage.expire_date {
                            Some(exp) => format!("到期 {exp} · 每月 {} 日重置", usage.reset_day),
                            None => format!("每月 {} 日重置", usage.reset_day),
                        }
                    }
                }
                UsageSourceState::Unconfigured => String::new(),
            }
        };

        col()
            .grow(1.0)
            .min_w(0.0)
            .gap(6.0)
            .child(title_row)
            .child(
                text(amount_text)
                    .key("ov-usage-amount")
                    .font(mono(13.5, 600.0))
                    .color(p.ink)
                    .truncate()
                    .min_w(0.0),
            )
            .child(
                text(remain_text)
                    .key("ov-usage-meta")
                    .font(sans(11.5, 400.0))
                    .color(p.ink2)
                    .truncate()
                    .min_w(0.0),
            )
            .child(
                text(footnote)
                    .key("ov-usage-footnote")
                    .w_full()
                    .min_w(0.0)
                    .font(sans(11.0, 400.0).lh(16.0))
                    .color(if usage.is_sync_degraded() {
                        p.warn_ink
                    } else {
                        p.ink3
                    })
                    .wrap(),
            )
    } else {
        let nav_id_setup = active_sub_id;
        let sub_hint = if usage.raw_proxy_bytes > 0 {
            format!(
                "本周期已记录代理流量 {}，配置套餐总额后即可启用估算与提醒。",
                format_bytes(usage.raw_proxy_bytes)
            )
        } else {
            "当前订阅未返回流量头，可在统计页设置套餐总额以启用本地估算。".into()
        };

        col()
            .grow(1.0)
            .min_w(0.0)
            .gap(7.0)
            .child(
                text(s.app.active_subscription().map_or_else(
                    || usage.subscription_name.clone(),
                    |sub| s.app.settings.subscription_label(sub),
                ))
                .key("ov-usage-sub-name")
                .font(sans(14.0, 600.0))
                .color(p.ink)
                .truncate()
                .min_w(0.0),
            )
            .child(
                text(sub_hint)
                    .key("ov-usage-meta")
                    .font(sans(11.5, 400.0).lh(17.0))
                    .color(p.ink3)
                    .wrap(),
            )
            .child(row().pt(2.0).child(button_tonal(
                "ov-usage-setup-btn",
                Some(&icons::SETTINGS),
                "配置估算",
                p,
                move |st| {
                    st.app.stats.tab = StatsTab::Usage;
                    st.app.stats.selected_subscription_id = nav_id_setup.clone();
                    st.go(Page::Stats);
                },
            )))
    };

    let body = row()
        .w_full()
        .grow(1.0)
        .items_center()
        .gap(14.0)
        .child(usage_ring_chart(
            usage.usage_pct,
            ring_color,
            center_label,
            ring_sub,
            p,
        ))
        .child(details);

    let mut c = card(p)
        .key("ov-usage-card")
        .grow(1.0)
        .min_w(0.0)
        .padding(18.0)
        .gap(12.0);
    c = match usage.alert_level {
        UsageAlertLevel::Warning { .. } => c.border(1.5, p.warn.alpha(0.75)),
        UsageAlertLevel::Critical { .. } => c.border(1.5, p.bad.alpha(0.85)),
        UsageAlertLevel::None => c,
    };
    c = c.child(header).child(body);
    if let Some(label) = usage.budget_label() {
        c = c.child(
            text(label)
                .key("ov-daily-budget")
                .font(sans(12.0, 500.0))
                .color(p.ink2)
                .wrap(),
        );
    }
    c.into_el()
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
            .child(text(label).font(sans(10.5, 500.0)).color(fg)),
    )
}

fn classify_rank_item_route(item: &SplitRankItem) -> TrafficRoute {
    if (item.blocked_count > 0 && item.proxy_bytes == 0 && item.direct_bytes == 0)
        || item.badge.eq_ignore_ascii_case("RJ")
        || item.subtitle.eq_ignore_ascii_case("REJECT")
        || item.name.eq_ignore_ascii_case("REJECT")
    {
        return TrafficRoute::Reject;
    }
    if item.direct_bytes > item.proxy_bytes
        || (item.direct_bytes == 0
            && item.proxy_bytes == 0
            && (item.badge.eq_ignore_ascii_case("CN")
                || item.subtitle.eq_ignore_ascii_case("DIRECT")
                || item.name.eq_ignore_ascii_case("DIRECT")))
    {
        return TrafficRoute::Direct;
    }
    TrafficRoute::Proxy
}

fn top_hosts_card(today: &SplitPeriodData, p: &Palette) -> El {
    let rows: Vec<El> = if today.top_domains.is_empty() {
        vec![
            el().key("ov-hosts-empty")
                .py(24.0)
                .center()
                .child(text("暂无活跃目标").font(sans(12.0, 400.0)).color(p.ink3)),
        ]
    } else {
        today
            .top_domains
            .iter()
            .take(5)
            .enumerate()
            .map(|(idx, item)| {
                let route = classify_rank_item_route(item);
                row()
                    .key(format!("ov-host-row-{idx}"))
                    .w_full()
                    .items_center()
                    .gap(10.0)
                    .child(tag(&item.badge, p))
                    .child(
                        col()
                            .grow(1.0)
                            .min_w(0.0)
                            .gap(1.0)
                            .child(
                                text(&item.name)
                                    .font(mono(12.0, 500.0))
                                    .color(p.ink)
                                    .truncate()
                                    .min_w(0.0),
                            )
                            .child(
                                text(&item.subtitle)
                                    .font(sans(11.0, 400.0))
                                    .color(p.ink3)
                                    .truncate()
                                    .min_w(0.0),
                            ),
                    )
                    .child(route_pill(format!("ov-host-route-{idx}"), route, p))
                    .child(
                        text(format_bytes(item.bytes))
                            .font(mono(12.0, 500.0))
                            .color(p.ink2),
                    )
            })
            .collect()
    };

    card(p)
        .key("ov-top-hosts-card")
        .grow(1.0)
        .min_w(0.0)
        .padding(18.0)
        .gap(14.0)
        .child(
            row()
                .w_full()
                .items_center()
                .justify_between()
                .child(text("流量最多的目标").font(sans(12.0, 500.0)).color(p.ink2))
                .child(text("当前活跃连接").font(sans(11.0, 400.0)).color(p.ink3)),
        )
        .child(col().w_full().gap(11.0).children(rows))
        .into_el()
}

fn rule_hits_card(s: &UiState, p: &Palette) -> El {
    let hits = s.app.today_top_rule_hits();
    let rows: Vec<El> = if hits.is_empty() {
        vec![
            el().key("ov-rules-empty").py(24.0).center().child(
                text("当前连接暂无规则命中")
                    .font(sans(12.0, 400.0))
                    .color(p.ink3),
            ),
        ]
    } else {
        hits.into_iter()
            .enumerate()
            .map(|(idx, h)| {
                let bar_color = match h.route {
                    TrafficRoute::Reject => p.bad,
                    TrafficRoute::Direct => p.up,
                    TrafficRoute::Proxy => p.rule_hit_bar_color(&h.policy, false, idx),
                };
                col()
                    .key(format!("ov-rule-row-{idx}"))
                    .w_full()
                    .gap(5.0)
                    .child(
                        row()
                            .w_full()
                            .items_center()
                            .gap(8.0)
                            .child(
                                row()
                                    .grow(1.0)
                                    .min_w(0.0)
                                    .items_center()
                                    .gap(6.0)
                                    .child(
                                        text(&h.rule_text)
                                            .font(sans(12.0, 500.0))
                                            .color(p.ink)
                                            .truncate()
                                            .min_w(0.0),
                                    )
                                    .child(
                                        text(format!("→ {}", h.policy))
                                            .font(sans(11.0, 400.0))
                                            .color(p.ink3)
                                            .truncate()
                                            .min_w(0.0),
                                    ),
                            )
                            .child(
                                row()
                                    .items_center()
                                    .gap(6.0)
                                    .child(
                                        text(format!("{} 次", format_count(h.connections)))
                                            .font(mono(11.0, 500.0))
                                            .color(p.ink2),
                                    )
                                    .child(
                                        text(format!("{}%", h.pct))
                                            .font(mono(10.5, 400.0))
                                            .color(p.ink3),
                                    ),
                            ),
                    )
                    .child(progress_bar_fluid_colored(
                        h.pct as f32 / 100.0,
                        bar_color,
                        p,
                    ))
            })
            .collect()
    };

    card(p)
        .key("ov-rule-hits-card")
        .grow(1.0)
        .min_w(0.0)
        .padding(18.0)
        .gap(14.0)
        .child(
            row()
                .w_full()
                .items_center()
                .justify_between()
                .child(text("规则命中").font(sans(12.0, 500.0)).color(p.ink2))
                .child(
                    text("当前活跃连接 · 按连接数")
                        .font(sans(11.0, 400.0))
                        .color(p.ink3),
                ),
        )
        .child(col().w_full().gap(11.0).children(rows))
        .into_el()
}
