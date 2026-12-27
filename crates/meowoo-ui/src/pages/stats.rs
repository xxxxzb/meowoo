//! Stats page (`Page::Stats`):
//! - 「分流」: locally retained traffic, sampled rankings and a separate active connection snapshot.
//! - 「订阅用量」: ProviderData / LocalEstimate / Unconfigured three-state view, cumulative curve +
//!   dashed cycle extrapolation + quota cap line, node-multiplier estimation breakdown, one-click
//!   calibration, alert card highlight + per-cycle deduplicated Toast, and usage config modal.

use meowoo_model::format::{format_bytes, format_bytes_parts, format_count, format_relative_unix};
use meowoo_model::stats::UsageOutlook;
use meowoo_model::traffic_ledger::DAILY_RANK_LIMIT;
use meowoo_model::{
    BillingOffset, MultiplierSource, ResolvedUsageView, STATS_RETENTION_DAYS, SplitPeriodData,
    SplitRankItem, StatsRange, StatsRankDimension, StatsTab, USAGE_ALERT_THRESHOLDS,
    UsageAlertLevel, UsageAnchorSource, UsageNodeBreakdownScope, UsageSourceState,
};
use rune::{Cursor, El, Shadow, Transition, col, el, icon, row, text};

use crate::chart::{split_donut_chart, split_stacked_bar_chart, usage_projection_chart};
use crate::icons;
use crate::state::UiState;
use crate::theme::{Palette, R_MD, mono, motion, sans};
use crate::widgets::{
    app_avatar, button_ghost, button_primary, button_tonal, button_tonal_busy, card, chip,
    country_badge_box, pill, progress_bar_fluid_colored, seg_container, seg_item, shimmer_bar,
    switch_control, tag, themed_text_input, usage_source_badge_colors,
};

pub fn view(s: &UiState, p: &Palette, content_w: f32) -> El {
    let tab_seg = seg_container(
        "stats:tab-seg",
        p,
        vec![
            seg_item(
                "stats-tab-split",
                StatsTab::Split.label(),
                s.app.stats.tab == StatsTab::Split,
                p,
                |st| {
                    st.app.stats.tab = StatsTab::Split;
                    st.stats_calibrate_error = None;
                },
            ),
            seg_item(
                "stats-tab-usage",
                StatsTab::Usage.label(),
                s.app.stats.tab == StatsTab::Usage,
                p,
                |st| {
                    st.app.stats.tab = StatsTab::Usage;
                },
            ),
        ],
    );

    let right_controls = match s.app.stats.tab {
        StatsTab::Split => {
            let accounting = &s.app.traffic_accounting;
            let local = if accounting.as_of_unix > 0 {
                let zone = BillingOffset::from((accounting.local_offset_seconds / 60) as i16);
                format!("本地 {zone}")
            } else {
                "系统本地时间".into()
            };
            let range_items = StatsRange::ALL
                .into_iter()
                .map(|r| {
                    seg_item(
                        format!("stats-range-{}", r.slug()),
                        r.label(),
                        s.app.stats.range == r,
                        p,
                        move |st| st.app.stats.range = r,
                    )
                })
                .collect();
            let range_seg = seg_container("stats:range-seg", p, range_items);
            row()
                .items_center()
                .gap(10.0)
                .child(
                    el().key("stats-retention-note")
                        .h(26.0)
                        .px(9.0)
                        .radius(7.0)
                        .fill(p.tag_bg)
                        .border(1.0, p.line)
                        .center()
                        .child(
                            text(format!(
                                "{local} · 保留 {STATS_RETENTION_DAYS} 天（含今天）"
                            ))
                            .font(sans(11.0, 400.0))
                            .color(p.ink3),
                        ),
                )
                .child(range_seg)
        }
        StatsTab::Usage => {
            let mut right = row()
                .key("stats-usage-actions")
                .shrink()
                .flex_wrap()
                .justify_end()
                .items_center()
                .gap(8.0);
            if s.app.settings.subscriptions.len() > 1 {
                right = right.child(
                    text("查看套餐不会切换线路")
                        .key("stats-usage-view-hint")
                        .font(sans(11.5, 400.0))
                        .color(p.ink3),
                );
            }
            right.child(button_tonal(
                "stats-usage-settings-btn",
                Some(&icons::SETTINGS),
                "预估设置",
                p,
                UiState::open_stats_usage_modal,
            ))
        }
    };

    let header_row = row()
        .key("stats-header-row")
        .w_full()
        .items_center()
        .justify_between()
        .gap(12.0)
        .child(tab_seg)
        .child(right_controls);

    let body = el()
        .key(match s.app.stats.tab {
            StatsTab::Split => "stats-body-split",
            StatsTab::Usage => "stats-body-usage",
        })
        .w_full()
        .transition(Transition::blur_replace().springs(motion::PAGE_SPRINGS))
        .child(match s.app.stats.tab {
            StatsTab::Split => split_tab_view(s, p, content_w),
            StatsTab::Usage => usage_tab_view(s, p, content_w),
        });

    col().w_full().gap(16.0).child(header_row).child(body)
}

fn split_tab_view(s: &UiState, p: &Palette, content_w: f32) -> El {
    let split = s.app.resolved_split_period();
    let body = col().key("stats-split-view").w_full().gap(16.0);
    let body = if split.is_empty() {
        body.child(split_empty_view(s.app.stats.range, p))
    } else {
        let days = s.app.stats.range.days_per_bar(&s.app.traffic_accounting);
        body.child(split_kpi_row(&split, s.app.stats.range, p))
            .child(split_charts_row(&split, days, p, content_w).enter_delay(0.025))
    };
    body.child(split_rank_card(s, &split, p, content_w).enter_delay(0.050))
}

fn split_empty_view(range: StatsRange, p: &Palette) -> El {
    card(p)
        .key("stats-split-empty")
        .w_full()
        .padding(36.0)
        .child(
            col()
                .w_full()
                .items_center()
                .gap(10.0)
                .child(
                    el().size(42.0, 42.0)
                        .radius(12.0)
                        .fill(p.tag_bg)
                        .border(1.0, p.line2)
                        .center()
                        .child(icon(&icons::STATS, 20.0).color(p.ink3)),
                )
                .child(
                    text(format!("{}暂无分流统计记录", range.label()))
                        .font(sans(14.0, 600.0))
                        .color(p.ink),
                )
                .child(
                    text(format!(
                        "Meowoo 按系统本地日期汇总流量，保留最近 {STATS_RETENTION_DAYS} 天。可在下方查看当前活跃连接。"
                    ))
                    .font(sans(12.0, 400.0).lh(18.0))
                    .color(p.ink3)
                    .max_w(460.0)
                    .wrap(),
                ),
        )
        .into_el()
}

fn split_kpi_row(split: &SplitPeriodData, range: StatsRange, p: &Palette) -> El {
    let (total_val, total_unit) = format_bytes_parts(split.total_bytes);
    let (proxy_val, proxy_unit) = format_bytes_parts(split.proxy_bytes);
    let (direct_val, direct_unit) = format_bytes_parts(split.direct_bytes);
    let (other_val, other_unit) = format_bytes_parts(split.unclassified_bytes);

    let kpi_card = |key: &str,
                    label: &str,
                    val: String,
                    unit: &str,
                    sub: String,
                    val_color: rune::Color,
                    dot_color: Option<rune::Color>| {
        let mut head = row().w_full().items_center().gap(6.0);
        if let Some(dc) = dot_color {
            head = head.child(el().size(6.0, 6.0).radius(3.0).fill(dc));
        }
        head = head.child(
            text(label)
                .font(sans(11.5, 500.0))
                .color(p.ink3)
                .truncate()
                .min_w(0.0),
        );

        let mut val_row = row().w_full().items_end().gap(4.0).child(
            text(val)
                .font(mono(20.0, 600.0))
                .color(val_color)
                .truncate()
                .min_w(0.0),
        );
        if !unit.is_empty() {
            val_row = val_row.child(text(unit).font(sans(11.5, 400.0)).color(p.ink2).pb(2.0));
        }

        card(p)
            .key(key)
            .grow(1.0)
            .min_w(0.0)
            .px(14.0)
            .py(13.0)
            .gap(6.0)
            .child(head)
            .child(val_row)
            .child(
                text(sub)
                    .font(sans(11.0, 400.0))
                    .color(p.ink3)
                    .truncate()
                    .min_w(0.0),
            )
            .into_el()
    };

    row()
        .key("stats-kpi-row")
        .w_full()
        .gap(12.0)
        .items_stretch()
        .child(kpi_card(
            "stats-kpi-total",
            "总流量",
            total_val,
            total_unit,
            format!("{}累计 · 上传和下载", range.label()),
            p.ink,
            None,
        ))
        .child(kpi_card(
            "stats-kpi-proxy",
            "代理流量",
            proxy_val,
            proxy_unit,
            format!("占比 {:.1}%", split.proxy_share_pct()),
            p.ink,
            Some(p.accent_fill),
        ))
        .child(kpi_card(
            "stats-kpi-direct",
            "直连流量",
            direct_val,
            direct_unit,
            format!("占比 {:.1}%", split.direct_share_pct()),
            p.ink,
            Some(p.up),
        ))
        .child(kpi_card(
            "stats-kpi-unclassified",
            "未归类流量",
            other_val,
            other_unit,
            format!("占比 {:.1}%", split.unclassified_share_pct()),
            p.ink,
            Some(p.warn),
        ))
}

fn split_charts_row(split: &SplitPeriodData, days: u64, p: &Palette, content_w: f32) -> El {
    let title = if days > 1 {
        format!("流量趋势 · 每柱 {days} 天，标首日")
    } else {
        "代理 / 直连流量趋势".into()
    };
    let legend = row()
        .items_center()
        .gap(12.0)
        .child(
            row()
                .items_center()
                .gap(5.0)
                .child(el().size(8.0, 8.0).radius(2.0).fill(p.accent_fill))
                .child(text("代理").font(sans(11.0, 400.0)).color(p.ink3)),
        )
        .child(
            row()
                .items_center()
                .gap(5.0)
                .child(el().size(8.0, 8.0).radius(2.0).fill(p.up))
                .child(text("直连").font(sans(11.0, 400.0)).color(p.ink3)),
        );

    let bar_card = card(p)
        .key("stats-split-bar-card")
        .grow(1.0)
        .min_w(0.0)
        .padding(16.0)
        .gap(12.0)
        .child(
            row()
                .w_full()
                .items_center()
                .justify_between()
                .gap(8.0)
                .child(text(title).font(sans(12.5, 500.0)).color(p.ink2))
                .child(legend),
        )
        .child(split_stacked_bar_chart(&split.buckets, p))
        .into_el();

    let donut_w = if content_w >= 860.0 { 276.0 } else { 248.0 };
    let donut_row = |key: &str, dot: rune::Color, label: &str, pct: f64, bytes: u64| {
        row()
            .key(key)
            .w_full()
            .items_center()
            .gap(8.0)
            .child(el().size(8.0, 8.0).radius(4.0).fill(dot))
            .child(
                text(label)
                    .font(sans(12.0, 500.0))
                    .color(p.ink2)
                    .grow(1.0)
                    .min_w(0.0)
                    .truncate(),
            )
            .child(
                text(format!("{pct:.1}%"))
                    .font(mono(11.5, 500.0))
                    .color(p.ink),
            )
            .child(
                text(format_bytes(bytes))
                    .font(mono(11.0, 400.0))
                    .color(p.ink3),
            )
    };

    let donut_card = card(p)
        .key("stats-split-donut-card")
        .w(donut_w)
        .padding(16.0)
        .gap(12.0)
        .child(
            row()
                .w_full()
                .items_center()
                .justify_between()
                .child(text("分流占比").font(sans(12.5, 500.0)).color(p.ink2))
                .child(text("含未归类").font(sans(11.0, 400.0)).color(p.ink3)),
        )
        .child(el().w_full().center().child(split_donut_chart(
            split.proxy_bytes,
            split.direct_bytes,
            split.unclassified_bytes,
            format_bytes(split.total_bytes),
            p,
        )))
        .child(
            col()
                .w_full()
                .gap(6.0)
                .child(donut_row(
                    "stats-donut-proxy",
                    p.accent_fill,
                    "代理",
                    split.proxy_share_pct(),
                    split.proxy_bytes,
                ))
                .child(donut_row(
                    "stats-donut-direct",
                    p.up,
                    "直连",
                    split.direct_share_pct(),
                    split.direct_bytes,
                ))
                .child(donut_row(
                    "stats-donut-unclassified",
                    p.warn,
                    "未归类",
                    split.unclassified_share_pct(),
                    split.unclassified_bytes,
                )),
        )
        .into_el();

    row()
        .key("stats-charts-row")
        .w_full()
        .gap(16.0)
        .items_stretch()
        .child(bar_card)
        .child(donut_card)
}

fn split_rank_card(s: &UiState, split: &SplitPeriodData, p: &Palette, content_w: f32) -> El {
    let stats = &s.app.stats;
    let dim = stats.rank_dim;
    let enabled = s.app.traffic_accounting.domain_history_enabled;
    let live_only = dim == StatsRankDimension::Domain && !enabled;
    let live = stats.rank_live || live_only;
    let dim_items = StatsRankDimension::ALL
        .into_iter()
        .map(|d| {
            seg_item(
                format!("stats-rank-{}", d.slug()),
                if d == StatsRankDimension::Domain && !enabled {
                    "域名 · 实时"
                } else {
                    d.label()
                },
                dim == d,
                p,
                move |st| st.app.stats.rank_dim = d,
            )
        })
        .collect();
    let scope_seg = seg_container(
        "stats:rank-scope-seg",
        p,
        vec![
            seg_item("stats-rank-history", "区间排行", !live, p, |st| {
                st.app.stats.rank_live = false;
                if st.app.stats.rank_dim == StatsRankDimension::Domain
                    && !st.app.traffic_accounting.domain_history_enabled
                {
                    st.app.stats.rank_dim = StatsRankDimension::App;
                }
            }),
            seg_item("stats-rank-live", "实时排行", live, p, |st| {
                st.app.stats.rank_live = true
            }),
        ],
    );

    let demo_live = stats.active_split().map(|_| {
        meowoo_model::build_split_period_from_accounting(
            StatsRange::Today,
            &Default::default(),
            &s.app.connections,
        )
    });
    let active = demo_live.as_ref().unwrap_or(split);
    let period = s.app.traffic_accounting.sampled_rankings.get(&stats.range);
    let sampled = period.map(|period| match dim {
        StatsRankDimension::App => &period.apps,
        StatsRankDimension::Rule => &period.rules,
        StatsRankDimension::Node => &period.nodes,
        StatsRankDimension::Domain => &period.domains,
    });
    let (items, scope) = if live {
        let note = if live_only {
            "域名仅实时显示，不保存历史"
        } else {
            "不受日期筛选影响"
        };
        (
            active.ranking(dim),
            format!("当前活跃连接 · 从建立至今的流量 · {note}"),
        )
    } else if stats.active_split().is_some() && dim != StatsRankDimension::Domain {
        (
            split.ranking(dim),
            format!(
                "{} · 本地采样流量 · 按采样时的本地日期汇总",
                stats.range.label()
            ),
        )
    } else if let Some(rank) = sampled.filter(|r| !r.items.is_empty()) {
        let label = if dim == StatsRankDimension::Rule {
            "规则类型"
        } else {
            dim.label()
        };
        let note = if period.is_some_and(|r| r.truncated.contains(&dim)) {
            format!("每日最多 {DAILY_RANK_LIMIT} 项，排行已截断，流量可能偏低")
        } else {
            "短连接可能遗漏".into()
        };
        (
            rank.items.as_slice(),
            format!(
                "{} · 按{label}汇总 · 采样覆盖 {} 个本地日，已记录 {} · {note}",
                stats.range.label(),
                rank.days,
                format_bytes(rank.sampled_bytes)
            ),
        )
    } else {
        (
            &[][..],
            format!(
                "{} · 仅统计采样时能识别的代理和直连流量",
                stats.range.label()
            ),
        )
    };
    let max_bytes = items.iter().map(|i| i.bytes).max().unwrap_or(1).max(1);
    let bar_w = if content_w >= 860.0 { 164.0 } else { 108.0 };
    let rows_el: El = if items.is_empty() {
        let message = if live {
            "当前没有活跃连接".into()
        } else {
            format!("这段时间没有采到可用于{}排行的流量", dim.label())
        };
        el().key("stats-rank-empty")
            .w_full()
            .py(24.0)
            .center()
            .child(text(message).font(sans(12.5, 400.0)).color(p.ink3))
    } else {
        let rows: Vec<El> = items
            .iter()
            .enumerate()
            .map(|(idx, item)| split_rank_row(idx, item, dim, max_bytes, bar_w, live, p))
            .collect();
        col().w_full().children(rows)
    };

    let mut ranking = card(p)
        .key("stats-split-rank-card")
        .w_full()
        .child(
            row()
                .key("stats-active-connections")
                .w_full()
                .px(16.0)
                .py(11.0)
                .items_center()
                .justify_between()
                .gap(10.0)
                .border_sides([0.0, 0.0, 1.0, 0.0], p.line)
                .child(
                    text(format!(
                        "当前活跃连接 {} 条 · 其中拦截标记 {} 条",
                        format_count(active.new_connections),
                        format_count(active.blocked_connections)
                    ))
                    .font(sans(12.0, 500.0))
                    .color(p.ink2),
                )
                .child(
                    text("不随日期变化 · 历史新建与拦截次数未记录")
                        .font(sans(11.0, 400.0))
                        .color(p.ink3),
                ),
        )
        .child(
            row()
                .w_full()
                .px(16.0)
                .pt(12.0)
                .items_center()
                .justify_between()
                .gap(12.0)
                .child(scope_seg)
                .child(seg_container("stats:rank-seg", p, dim_items)),
        )
        .child(
            text(scope)
                .key("stats-rank-scope")
                .w_full()
                .wrap()
                .px(16.0)
                .py(9.0)
                .font(sans(11.0, 400.0))
                .color(p.ink3),
        );
    if dim == StatsRankDimension::Domain {
        ranking = ranking.child(
            row()
                .px(16.0)
                .pb(8.0)
                .w_full()
                .items_center()
                .justify_between()
                .gap(8.0)
                .child(
                    text(if enabled {
                        "本机只保留最近 90 天（含今天）的域名和流量。关闭后清空。"
                    } else {
                        "开启后才记录域名和流量，仅在本机保留最近 90 天（含今天）。"
                    })
                    .font(sans(11.5, 400.0))
                    .color(p.ink2)
                    .grow(1.0)
                    .min_w(0.0)
                    .wrap(),
                )
                .child(button_tonal(
                    "stats-domain-history",
                    None,
                    if enabled {
                        "关闭并清空域名历史"
                    } else {
                        "开启域名历史"
                    },
                    p,
                    move |st| {
                        if st.dispatch(meowoo_model::UiCommand::SetDomainHistory(!enabled)) {
                            st.app.stats.rank_live = false;
                        }
                    },
                )),
        );
    }
    ranking.child(rows_el).into_el()
}

fn split_rank_row(
    idx: usize,
    item: &SplitRankItem,
    dim: StatsRankDimension,
    max_bytes: u64,
    bar_w: f32,
    live: bool,
    p: &Palette,
) -> El {
    let ratio = item.bytes as f32 / max_bytes as f32;
    let is_reject = item.name == "REJECT"
        || (item.blocked_count > 0 && item.proxy_bytes == 0 && item.direct_bytes == 0);
    let is_direct = item.name == "DIRECT" || (item.direct_bytes > item.proxy_bytes && !is_reject);
    let bar_color = if is_reject {
        p.bad
    } else if is_direct {
        p.up
    } else {
        p.accent_fill
    };

    let badge_el = match dim {
        StatsRankDimension::App => app_avatar(&item.badge, &item.name, 26.0, p),
        StatsRankDimension::Node => {
            country_badge_box(&item.badge, !is_direct && !is_reject, false, p)
        }
        StatsRankDimension::Domain | StatsRankDimension::Rule => tag(&item.badge, p),
    };

    let mut r = row()
        .key(format!("stats-rank-row-{idx}"))
        .w_full()
        .px(16.0)
        .py(10.0)
        .items_center()
        .gap(12.0)
        .hover(p.row_hover);
    if idx > 0 {
        r = r.border_sides([1.0, 0.0, 0.0, 0.0], p.line);
    }

    r.child(
        text(format!("#{}", idx + 1))
            .font(mono(11.0, 500.0))
            .color(p.ink3)
            .w(24.0),
    )
    .child(badge_el)
    .child(
        col()
            .grow(1.0)
            .min_w(0.0)
            .gap(2.0)
            .child(
                text(&item.name)
                    .font(
                        if dim == StatsRankDimension::Domain || dim == StatsRankDimension::Rule {
                            mono(12.0, 500.0)
                        } else {
                            sans(12.5, 500.0)
                        },
                    )
                    .color(p.ink)
                    .truncate()
                    .min_w(0.0),
            )
            .child(
                text(if live {
                    item.subtitle.as_str()
                } else {
                    "区间采样流量"
                })
                .font(sans(11.0, 400.0))
                .color(p.ink3)
                .truncate()
                .min_w(0.0),
            ),
    )
    .child(
        el().w(bar_w)
            .child(progress_bar_fluid_colored(ratio, bar_color, p)),
    )
    .child(
        col()
            .w(96.0)
            .items_end()
            .gap(2.0)
            .child(
                text(format_bytes(item.bytes))
                    .font(mono(12.0, 500.0))
                    .color(p.ink),
            )
            .child(if live {
                text(format!("{} 条活跃连接", format_count(item.connections)))
                    .font(sans(10.5, 400.0))
                    .color(p.ink3)
            } else {
                el()
            }),
    )
}

fn usage_tab_view(s: &UiState, p: &Palette, _content_w: f32) -> El {
    let mut resolved = s.app.resolved_stats_usage();
    if let Some(sub) = s.app.stats_target_subscription() {
        resolved.subscription_name = s.app.settings.subscription_label(sub);
    }

    let mut view = col().key("stats-usage-view").w_full().gap(12.0);
    if s.app.settings.subscriptions.len() > 1 {
        view = view.child(usage_plan_comparison(s, &resolved, p));
    }
    if resolved.source_state == UsageSourceState::Unconfigured {
        return view.child(usage_unconfigured_view(&resolved, p));
    }

    let view = view.child(usage_hero_card(s, &resolved, p));
    let breakdown = usage_breakdown_card(s, &resolved, p);
    let curve = usage_curve_card(&resolved, p);
    if resolved.anchor_baseline_bytes.is_some() {
        view.child(breakdown).child(curve)
    } else {
        view.child(curve).child(breakdown)
    }
}

fn usage_plan_comparison(s: &UiState, selected: &ResolvedUsageView, p: &Palette) -> El {
    let active = s.app.active_subscription().map(|sub| sub.id.as_str());
    let mut plans = row().key("stats-usage-plans").w_full().flex_wrap().gap(8.0);
    for sub in &s.app.settings.subscriptions {
        let viewing = sub.id == selected.subscription_id;
        let in_use = Some(sub.id.as_str()) == active;
        let other;
        let usage = if viewing {
            selected
        } else {
            other = s.app.resolve_subscription_usage_view(Some(sub));
            &other
        };
        let name = s.app.settings.subscription_label(sub);
        let (balance, color) = match usage.quota_bytes {
            Some(quota) if usage.used_bytes > quota => (
                format!("超出 {}", format_bytes(usage.used_bytes - quota)),
                p.bad_ink,
            ),
            Some(_) if usage.remaining_bytes == Some(0) => ("已用完".into(), p.bad_ink),
            Some(quota) => (
                format!("剩余 {}", format_bytes(quota - usage.used_bytes)),
                p.ink2,
            ),
            None => ("未设置套餐".into(), p.ink3),
        };
        let mut title = row().w_full().items_center().gap(6.0).child(
            text(&name)
                .key(format!("stats-sub-name-{}", sub.id))
                .w(0.0)
                .grow(1.0)
                .min_w(0.0)
                .truncate_middle()
                .font(sans(12.0, 500.0))
                .color(p.ink),
        );
        if in_use {
            title = title.child(
                text("使用中")
                    .key("stats-plan-active")
                    .font(sans(11.0, 500.0))
                    .color(p.good_ink),
            );
        }
        if viewing {
            title = title.child(
                text("正在查看")
                    .key("stats-plan-viewing")
                    .font(sans(11.0, 500.0))
                    .color(p.accent_text),
            );
        }
        let id = sub.id.clone();
        plans = plans.child(
            col()
                .key(format!("stats-sub-{id}"))
                .role("button")
                .label(format!("查看 {name}，{balance}"))
                .w(208.0)
                .grow(1.0)
                .gap(4.0)
                .px(10.0)
                .py(7.0)
                .radius(9.0)
                .fill(if viewing { p.accent_soft } else { p.tag_bg })
                .border(1.0, if viewing { p.accent_line } else { p.line })
                .hover(p.nav_hover)
                .cursor(Cursor::Pointer)
                .on_press(move |st: &mut UiState| {
                    st.app.stats.selected_subscription_id = Some(id.clone());
                    st.stats_calibrate_error = None;
                    st.stats_calibrate_edit.clear();
                    st.stats_usage_details_expanded = false;
                })
                .child(title)
                .child(
                    row()
                        .w_full()
                        .items_center()
                        .gap(6.0)
                        .child(
                            text(balance)
                                .key(format!("stats-plan-balance-{}", sub.id))
                                .font(sans(11.5, 500.0))
                                .color(color),
                        )
                        .child(
                            text(usage.source_badge_label())
                                .shrink()
                                .truncate()
                                .font(sans(11.0, 400.0))
                                .color(p.ink3),
                        ),
                ),
        );
    }
    plans
}

fn usage_unconfigured_view(resolved: &ResolvedUsageView, p: &Palette) -> El {
    let subtitle = if resolved.raw_proxy_bytes > 0 {
        format!(
            "正在查看的订阅「{}」未返回机场流量头信息（本周期本地已记录代理流量 {}）。设置套餐总额与每月重置日后，即可启用本地估算、外推曲线与阈值提醒。",
            resolved.subscription_name,
            format_bytes(resolved.raw_proxy_bytes)
        )
    } else {
        format!(
            "正在查看的订阅「{}」未返回机场流量头信息。设置套餐总额与每月重置日后，Meowoo 将按节点倍率自动估算本周期用量与期末趋势。",
            resolved.subscription_name
        )
    };

    card(p)
        .key("stats-usage-unset-card")
        .w_full()
        .padding(36.0)
        .child(
            col()
                .w_full()
                .items_center()
                .gap(12.0)
                .child(pill(
                    UsageSourceState::Unconfigured.label(),
                    p.ink2,
                    p.tag_bg,
                    false,
                ))
                .child(
                    text("尚未配置订阅用量预估")
                        .font(sans(15.0, 600.0))
                        .color(p.ink),
                )
                .child(
                    text(subtitle)
                        .font(sans(12.0, 400.0).lh(18.0))
                        .color(p.ink3)
                        .max_w(480.0)
                        .wrap(),
                )
                .child(row().pt(4.0).items_center().gap(10.0).child(button_primary(
                    "stats-unset-config-btn",
                    Some(&icons::SETTINGS),
                    "配置用量预估",
                    p,
                    UiState::open_stats_usage_modal,
                ))),
        )
        .into_el()
}

fn usage_hero_card(s: &UiState, resolved: &ResolvedUsageView, p: &Palette) -> El {
    let (source_fg, source_bg) = usage_source_badge_colors(resolved, p);

    let pct = resolved.usage_pct.unwrap_or(0.0);
    let quota_total = resolved.quota_bytes.unwrap_or(0);
    let remaining = resolved.remaining_bytes.unwrap_or(0);
    let over_quota = resolved.used_bytes > quota_total && quota_total > 0;

    let (bar_color, pct_fg, pct_bg) = match resolved.alert_level {
        UsageAlertLevel::Critical { .. } => (p.bad, p.bad_ink, p.bad_soft),
        UsageAlertLevel::Warning { .. } => (p.warn, p.warn_ink, p.warn_soft),
        UsageAlertLevel::None => (p.accent_fill, p.accent_text, p.accent_soft),
    };

    let mut top_left = row()
        .w(0.0)
        .grow(1.0)
        .min_w(0.0)
        .items_center()
        .gap(8.0)
        .child(
            text(&resolved.subscription_name)
                .key("stats-usage-subscription-name")
                .font(sans(14.0, 600.0))
                .color(p.ink)
                .shrink()
                .truncate_middle(),
        )
        .child(el().key("stats-source-badge").child(pill(
            resolved.source_badge_label(),
            source_fg,
            source_bg,
            false,
        )));

    match resolved.alert_level {
        UsageAlertLevel::Warning { threshold_pct } => {
            top_left = top_left.child(el().key("stats-usage-alert-badge").child(pill(
                format!("已达 {threshold_pct}% 提醒线"),
                p.warn_ink,
                p.warn_soft,
                false,
            )));
        }
        UsageAlertLevel::Critical { .. } => {
            top_left = top_left.child(el().key("stats-usage-alert-badge").child(pill(
                if over_quota {
                    "已超套餐上限"
                } else {
                    "已达套餐上限"
                },
                p.bad_ink,
                p.bad_soft,
                false,
            )));
        }
        UsageAlertLevel::None => {}
    }

    let cycle_meta = if resolved.elapsed_days == 0 {
        format!("每月 {} 日重置 · 等待周期数据", resolved.reset_day)
    } else if let Some(exp) = &resolved.expire_date {
        format!(
            "每月 {} 日重置 · 第 {}/{} 天（余 {} 天）· 到期 {exp}",
            resolved.reset_day, resolved.elapsed_days, resolved.cycle_days, resolved.days_remaining
        )
    } else {
        format!(
            "每月 {} 日重置 · 本周期第 {}/{} 天（余 {} 天）",
            resolved.reset_day, resolved.elapsed_days, resolved.cycle_days, resolved.days_remaining
        )
    };

    let cycle_meta = format!("{cycle_meta} · {}", resolved.reset_offset);

    let (used_num, used_unit) = format_bytes_parts(resolved.used_bytes);
    let ratio = if quota_total > 0 {
        (resolved.used_bytes as f32 / quota_total as f32).clamp(0.0, 1.0)
    } else {
        0.0
    };

    let progress_bar_el = {
        let mut track = el().w_full().h(8.0).radius(4.0).fill(p.bar_track);
        if ratio > 0.0 {
            track = track.child(
                el().w_frac(ratio.max(0.015))
                    .h(8.0)
                    .radius(4.0)
                    .fill(bar_color),
            );
        }
        track
    };

    let is_syncing = s.syncing_subscription() == Some(resolved.subscription_id.as_str())
        && !resolved.subscription_id.is_empty();
    let cal_status = match (&resolved.calibration_label, resolved.source_state) {
        (Some(lbl), _) if resolved.is_manual_calibrated() => format!("{lbl} · 本地估算"),
        (Some(lbl), _) => lbl.clone(),
        (None, UsageSourceState::ProviderData) => "基于上次机场同步快照，点击可拉取最新用量".into(),
        (None, _) => "未校准 · 按本周期本地代理流量与节点倍率估算".into(),
    };
    let status_color = if resolved.is_manual_calibrated() {
        p.ink2
    } else if resolved.is_sync_degraded() {
        p.warn_ink
    } else {
        p.ink3
    };

    let has_cal_err = s.stats_calibrate_error.is_some();
    let has_sync_err = resolved.sync_error.is_some();
    let cal_controls = match resolved.source_state {
        UsageSourceState::ProviderData => row()
            .key("stats-cal-controls-provider")
            .items_center()
            .gap(8.0)
            .child(button_tonal_busy(
                "stats-calibrate-btn",
                &icons::REFRESH,
                if is_syncing {
                    "同步中…"
                } else {
                    "同步机场用量"
                },
                is_syncing,
                p,
                UiState::submit_stats_calibration,
            )),
        UsageSourceState::LocalEstimate | UsageSourceState::Unconfigured => {
            let mut input_box = el()
                .w(116.0)
                .h(28.0)
                .radius(7.0)
                .continuous_corners()
                .fill(p.field_bg)
                .border(1.0, if has_cal_err { p.bad } else { p.line2 })
                .focus_within_ring(2.5, 1.0, p.focus_ring_color())
                .items_center()
                .child(
                    el().w_full()
                        .h_full()
                        .px(9.0)
                        .clip_rounded(6.0)
                        .items_center()
                        .child(
                            themed_text_input(&s.stats_calibrate_edit, mono(12.0, 400.0), p)
                                .key("stats-calibrate-in")
                                .single_line()
                                .w_full()
                                .min_w(0.0)
                                .placeholder("已用 GB", p.ink3)
                                .on_edit(|st: &mut UiState| &mut st.stats_calibrate_edit)
                                .on_input_change(|st: &mut UiState, _| {
                                    st.stats_calibrate_error = None;
                                })
                                .on_submit(|st: &mut UiState, _| st.submit_stats_calibration()),
                        ),
                );
            if has_cal_err {
                input_box = input_box.box_shadow(Shadow {
                    x: 0.0,
                    y: 0.0,
                    blur: 0.0,
                    spread: 2.5,
                    color: p.bad_soft,
                    inset: false,
                });
            }
            let mut controls = row()
                .key("stats-cal-controls-local")
                .items_center()
                .gap(8.0)
                .child(input_box)
                .child(button_primary(
                    "stats-calibrate-btn",
                    Some(&icons::CHECK),
                    "手动校准",
                    p,
                    UiState::submit_stats_calibration,
                ));
            if resolved.can_remote_sync && !has_sync_err {
                controls = controls.child(button_tonal_busy(
                    "stats-resync-btn",
                    &icons::REFRESH,
                    if is_syncing {
                        "同步中…"
                    } else {
                        "重试同步"
                    },
                    is_syncing,
                    p,
                    UiState::retry_stats_provider_sync,
                ));
            }
            controls
        }
    };

    let status_content = if resolved.is_manual_calibrated() {
        row()
            .w(0.0)
            .grow(1.0)
            .min_w(0.0)
            .items_center()
            .gap(6.0)
            .child(el().size(6.0, 6.0).radius(3.0).fill(p.good))
            .child(
                text(cal_status)
                    .key("stats-calibrate-status")
                    .font(sans(11.5, 500.0))
                    .color(status_color)
                    .grow(1.0)
                    .min_w(0.0)
                    .wrap(),
            )
    } else {
        el().w(0.0).grow(1.0).min_w(0.0).child(
            text(cal_status)
                .key("stats-calibrate-status")
                .font(sans(11.5, 400.0))
                .color(status_color)
                .w_full()
                .min_w(0.0)
                .wrap(),
        )
    };

    let mut cal_block = col()
        .key("stats-calibrate-row")
        .w_full()
        .pt(10.0)
        .gap(8.0)
        .border_sides([1.0, 0.0, 0.0, 0.0], p.line)
        .child(
            row()
                .w_full()
                .items_center()
                .justify_between()
                .gap(12.0)
                .child(status_content)
                .child(cal_controls),
        );
    if is_syncing {
        cal_block = cal_block.child(shimmer_bar("stats-sync-shimmer", p));
    }

    if let Some(sync_err) = &resolved.sync_error {
        let sync_notice = if resolved.is_manual_calibrated() {
            format!(
                "远端同步失败（{sync_err}）：不影响当前手动校准，后续将按本地代理流量继续累计。"
            )
        } else if resolved.anchor_baseline_bytes.is_some() {
            format!(
                "远端同步失败（{sync_err}）：已保留上次已知基准并累加本地代理流量，可手动校准或重试同步。"
            )
        } else {
            format!(
                "远端同步失败（{sync_err}）：当前按本周期本地代理流量估算，可手动输入已用 GB 校准或重试同步。"
            )
        };
        let mut banner = row()
            .key("stats-sync-err")
            .w_full()
            .min_w(0.0)
            .px(10.0)
            .py(7.0)
            .radius(7.0)
            .fill(p.warn_soft)
            .border(1.0, p.warn.alpha(0.35))
            .items_center()
            .justify_between()
            .gap(10.0)
            .child(
                text(sync_notice)
                    .w(0.0)
                    .grow(1.0)
                    .min_w(0.0)
                    .font(sans(11.5, 400.0).lh(17.0))
                    .color(p.warn_ink)
                    .wrap(),
            );
        if resolved.can_remote_sync {
            banner = banner.child(button_tonal_busy(
                "stats-resync-btn",
                &icons::REFRESH,
                if is_syncing {
                    "同步中…"
                } else {
                    "重试同步"
                },
                is_syncing,
                p,
                UiState::retry_stats_provider_sync,
            ));
        }
        cal_block = cal_block.child(banner);
    }

    if let Some(err) = &s.stats_calibrate_error {
        cal_block = cal_block.child(
            text(err)
                .key("stats-calibrate-err")
                .font(sans(11.5, 500.0))
                .color(p.bad_ink),
        );
    }

    let mut hero = card(p)
        .key("stats-usage-hero-card")
        .w_full()
        .padding(14.0)
        .gap(10.0);
    hero = match resolved.alert_level {
        UsageAlertLevel::Warning { .. } => hero.border(1.5, p.warn.alpha(0.75)),
        UsageAlertLevel::Critical { .. } => hero.border(1.5, p.bad.alpha(0.85)),
        UsageAlertLevel::None => hero,
    };

    let remain_el = if over_quota {
        text(format!(
            "已超出 {}",
            format_bytes(resolved.used_bytes.saturating_sub(quota_total))
        ))
        .key("stats-usage-remaining")
        .font(sans(12.0, 500.0))
        .color(p.bad_ink)
    } else {
        text(format!("剩余 {}", format_bytes(remaining)))
            .key("stats-usage-remaining")
            .font(sans(12.0, 400.0))
            .color(p.ink2)
    };

    hero.child(
        row()
            .w_full()
            .items_center()
            .justify_between()
            .gap(12.0)
            .child(top_left)
            .child(
                text(cycle_meta)
                    .key("stats-cycle-meta")
                    .font(sans(11.5, 400.0))
                    .color(p.ink3)
                    .truncate()
                    .min_w(0.0),
            ),
    )
    .child(
        row()
            .w_full()
            .items_end()
            .justify_between()
            .gap(12.0)
            .child(
                row()
                    .items_end()
                    .gap(6.0)
                    .child(
                        text(used_num)
                            .key("stats-usage-used-val")
                            .font(mono(28.0, 600.0))
                            .color(p.ink),
                    )
                    .child(
                        text(used_unit)
                            .font(sans(13.0, 400.0))
                            .color(p.ink2)
                            .pb(3.0),
                    )
                    .child(
                        text(format!("/ {}", format_bytes(quota_total)))
                            .key("stats-usage-quota-val")
                            .font(mono(13.0, 400.0))
                            .color(p.ink3)
                            .pb(3.0),
                    ),
            )
            .child(
                row().items_center().gap(10.0).child(remain_el).child(
                    el().key("stats-usage-pct").child(pill(
                        format!("{pct:.1}%"),
                        pct_fg,
                        pct_bg,
                        true,
                    )),
                ),
            ),
    )
    .child(progress_bar_el)
    .child(usage_budget(s, resolved, p))
    .child(cal_block)
    .into_el()
}

fn usage_budget(s: &UiState, usage: &ResolvedUsageView, p: &Palette) -> El {
    let (mut advice, color) = match usage.budget_outlook() {
        None => ("等待计费周期数据，暂时无法计算日预算。".into(), p.ink2),
        Some(UsageOutlook::OverQuota) => {
            ("本周期已超额，建议核对套餐或切换订阅。".into(), p.bad_ink)
        }
        Some(UsageOutlook::Exhausted) => ("本周期流量已用完，继续使用可能超额。".into(), p.bad_ink),
        Some(UsageOutlook::LastDay) => ("今天是本周期最后一天，明日重置。".into(), p.ink),
        Some(UsageOutlook::ResetToday) => ("今日重置，暂不预测用完时间。".into(), p.ink),
        Some(UsageOutlook::InsufficientHistory) => {
            ("用量样本不足，暂不预测用完时间。".into(), p.ink)
        }
        Some(UsageOutlook::EnoughUntilReset) => {
            ("按本周期日均用量，预计够用到重置。".into(), p.good_ink)
        }
        Some(UsageOutlook::LessThanOneDay) => {
            ("按本周期日均用量，余量不足 1 天。".into(), p.warn_ink)
        }
        Some(UsageOutlook::JustShortOfReset) => {
            ("按本周期日均用量，可能在重置前用完。".into(), p.warn_ink)
        }
        Some(UsageOutlook::RunsOutIn(days)) => {
            (format!("按本周期日均用量，约 {days} 天用完。"), p.warn_ink)
        }
    };
    if let Some(daily) = usage.daily_budget_label() {
        advice.push_str(&format!(
            "余下 {} 天，平均每天可用约 {daily}。",
            usage.days_remaining
        ));
    }

    let provider_sync = usage.anchor_source == UsageAnchorSource::ProviderSync;
    let synced = s
        .app
        .stats_target_subscription()
        .and_then(|sub| sub.userinfo_synced_at_unix)
        .filter(|&ts| ts > 0)
        .or(usage.anchor_updated_at_unix.filter(|_| provider_sync))
        .filter(|_| s.app.traffic_accounting.as_of_unix > 0);
    let basis = match (usage.sync_error.is_some(), usage.is_manual_calibrated()) {
        (true, true) => "同步失败，按手动校准值和本机新增用量估算",
        (true, false) => "同步失败，暂按本机估算",
        (false, true) => "按手动校准值和本机新增用量估算",
        (false, false) => "按本周期用量在本机估算",
    };
    let sync = if let Some(ts) = synced {
        format!(
            "上次同步 {} · ",
            format_relative_unix(ts, s.app.traffic_accounting.as_of_unix)
        )
    } else if provider_sync {
        "同步时间未知 · ".into()
    } else {
        String::new()
    };
    let details = col()
        .w_full()
        .gap(3.0)
        .child(
            text(advice)
                .key("stats-usage-budget")
                .w_full()
                .font(sans(12.5, 500.0).lh(18.0))
                .color(color)
                .wrap(),
        )
        .child(
            text(format!("{sync}{basis}，未计入其他设备的后续用量。"))
                .key("stats-usage-budget-note")
                .w_full()
                .font(sans(11.5, 400.0).lh(17.0))
                .color(p.ink3)
                .wrap(),
        );
    if s.app.settings.active_subscription_id.as_deref() == Some(usage.subscription_id.as_str())
        && matches!(
            usage.budget_outlook(),
            Some(
                UsageOutlook::RunsOutIn(_)
                    | UsageOutlook::LessThanOneDay
                    | UsageOutlook::JustShortOfReset
                    | UsageOutlook::Exhausted
                    | UsageOutlook::OverQuota
            )
        )
    {
        details.child(button_ghost(
            "stats-low-multiplier",
            None,
            "查看低倍率节点",
            true,
            false,
            p,
            UiState::go_to_low_multiplier_nodes,
        ))
    } else {
        details
    }
}

fn usage_curve_card(resolved: &ResolvedUsageView, p: &Palette) -> El {
    if resolved.elapsed_days == 0 {
        return card(p)
            .key("stats-usage-curve-card")
            .w_full()
            .padding(14.0)
            .child(
                text("收到计费周期数据后，将显示累计曲线和期末预测")
                    .key("stats-usage-projection-basis")
                    .font(sans(12.0, 400.0))
                    .color(p.ink3),
            )
            .into_el();
    }
    let proj_near_limit = resolved
        .quota_bytes
        .is_some_and(|q| q > 0 && (resolved.projected_end_bytes as f64 / q as f64) >= 0.85);
    let sample_limited =
        !resolved.has_usage_history || resolved.elapsed_days < 2 || resolved.used_bytes == 0;
    let proj_pill = if resolved.days_remaining == 0 {
        pill("本周期最后一天", p.ink2, p.tag_bg, false)
    } else if sample_limited {
        pill("样本不足", p.ink2, p.tag_bg, false)
    } else if resolved.projected_overage_bytes > 0 {
        pill(
            format!(
                "预计期末 {} · 超出 {}",
                format_bytes(resolved.projected_end_bytes),
                format_bytes(resolved.projected_overage_bytes)
            ),
            p.bad_ink,
            p.bad_soft,
            true,
        )
    } else if proj_near_limit {
        pill(
            format!("预计期末 {}", format_bytes(resolved.projected_end_bytes)),
            p.warn_ink,
            p.warn_soft,
            true,
        )
    } else {
        pill(
            format!("预计期末 {}", format_bytes(resolved.projected_end_bytes)),
            p.accent_text,
            p.accent_soft,
            true,
        )
    };

    let proj_dash_color = match resolved.quota_bytes {
        Some(q) if q > 0 && resolved.projected_end_bytes > q => p.bad,
        Some(q) if q > 0 && (resolved.projected_end_bytes as f64 / q as f64) >= 0.85 => p.warn,
        _ => p.accent_fill.alpha(0.85),
    };

    let has_anchor_marker = resolved.curve.anchor_day_index.is_some();
    let (actual_legend, anchor_legend) = match resolved.anchor_source {
        UsageAnchorSource::ManualCalibration if has_anchor_marker => ("校准后累计", "校准起点"),
        UsageAnchorSource::ProviderSync if has_anchor_marker => ("同步后累计", "同步基准"),
        _ => ("本周期累计", "基准起点"),
    };

    let mut legend = row().items_center().gap(12.0);
    if has_anchor_marker {
        legend = legend.child(
            row()
                .items_center()
                .gap(5.0)
                .child(
                    el().size(8.0, 8.0)
                        .radius(4.0)
                        .border(2.0, p.good)
                        .fill(p.card_top),
                )
                .child(text(anchor_legend).font(sans(11.0, 400.0)).color(p.ink3)),
        );
    }
    legend = legend
        .child(
            row()
                .items_center()
                .gap(5.0)
                .child(el().size(10.0, 2.5).radius(1.25).fill(p.accent_fill))
                .child(text(actual_legend).font(sans(11.0, 400.0)).color(p.ink3)),
        )
        .child(
            row()
                .items_center()
                .gap(5.0)
                .child(
                    row()
                        .items_center()
                        .gap(2.0)
                        .child(el().size(4.0, 2.0).radius(1.0).fill(proj_dash_color))
                        .child(el().size(4.0, 2.0).radius(1.0).fill(proj_dash_color)),
                )
                .child(text("期末预测").font(sans(11.0, 400.0)).color(p.ink3)),
        )
        .child(
            row()
                .items_center()
                .gap(5.0)
                .child(
                    row()
                        .items_center()
                        .gap(2.0)
                        .child(el().size(4.0, 1.5).fill(p.bad.alpha(0.85)))
                        .child(el().size(4.0, 1.5).fill(p.bad.alpha(0.85))),
                )
                .child(text("套餐上限").font(sans(11.0, 400.0)).color(p.ink3)),
        );

    let projection_basis = if resolved.days_remaining == 0 {
        "今天的新增流量仍计入本周期。".into()
    } else if resolved.used_bytes == 0 {
        "本周期暂无已用流量，记录至少两天的代理流量后再预测用完时间。".into()
    } else if sample_limited {
        "还没有两天的本机用量记录。虚线仅按本周期累计值折算，暂不判断能否用到重置。".into()
    } else if resolved.curve.has_pre_anchor_gap() {
        let anchor_ref = match (
            resolved.curve.anchor_date_label.as_deref(),
            resolved.curve.anchor_day_index,
        ) {
            (Some(date), Some(idx)) => format!("{date}（第 {} 天）", idx + 1),
            (_, Some(idx)) => format!("第 {} 天", idx + 1),
            _ => anchor_legend.into(),
        };
        format!(
            "按本周期日均用量预测（约 {}/天 · 第 {}/{} 天）；{anchor_legend}前缺少可信历史，曲线从 {anchor_ref} 开始绘制",
            format_bytes(resolved.cycle_daily_avg_bytes),
            resolved.elapsed_days,
            resolved.cycle_days,
        )
    } else {
        format!(
            "按本周期日均用量预测（约 {}/天 · 第 {}/{} 天）",
            format_bytes(resolved.cycle_daily_avg_bytes),
            resolved.elapsed_days,
            resolved.cycle_days,
        )
    };

    let today_frac = if resolved.cycle_days > 1 && resolved.elapsed_days > 0 {
        (f32::from(resolved.elapsed_days.saturating_sub(1)) / f32::from(resolved.cycle_days - 1))
            .clamp(0.0, 1.0)
    } else {
        0.0
    };
    let today_label = if resolved.curve.today_date_label.is_empty() {
        format!("今天 · 第 {} 天", resolved.elapsed_days)
    } else {
        format!(
            "今天 {} · 第 {} 天",
            resolved.curve.today_date_label, resolved.elapsed_days
        )
    };
    // Center the label in the span symmetric about today. Only the spacer shrinks at the edges.
    let spacer = el().w_frac((2.0 * today_frac - 1.0).abs()).shrink();
    let label = row().grow(1.0).justify_center().child(
        text(today_label)
            .key("stats-curve-today-label")
            .font(mono(10.5, 500.0))
            .color(p.accent_text),
    );
    let today_axis = row()
        .key("stats-curve-today-axis")
        .w_full()
        .pr(54.0)
        .items_center();
    let today_axis = if today_frac <= 0.5 {
        today_axis.child(label).child(spacer)
    } else {
        today_axis.child(spacer).child(label)
    };

    let start_axis_label = if resolved.curve.cycle_start_label.is_empty() {
        "第 1 天".into()
    } else {
        format!("{} · 第 1 天", resolved.curve.cycle_start_label)
    };
    let end_axis_label = if resolved.curve.cycle_end_label.is_empty() {
        format!("第 {} 天 · 期末", resolved.cycle_days)
    } else {
        format!(
            "下次重置 {} · {}",
            resolved.curve.cycle_end_label, resolved.reset_offset
        )
    };

    card(p)
        .key("stats-usage-curve-card")
        .w_full()
        .padding(14.0)
        .gap(8.0)
        .child(
            row()
                .w_full()
                .items_center()
                .justify_between()
                .gap(10.0)
                .child(
                    row()
                        .items_center()
                        .gap(12.0)
                        .child(
                            text("周期累计与期末预测")
                                .font(sans(12.5, 500.0))
                                .color(p.ink2),
                        )
                        .child(legend),
                )
                .child(el().key("stats-usage-projection-badge").child(proj_pill)),
        )
        .child(
            text(projection_basis)
                .key("stats-usage-projection-basis")
                .w_full()
                .min_w(0.0)
                .font(sans(11.0, 400.0).lh(16.0))
                .color(p.ink3)
                .wrap(),
        )
        .child(usage_projection_chart(
            &resolved.curve,
            resolved.cycle_days,
            resolved.projected_end_bytes,
            resolved.quota_bytes,
            p,
        ))
        .child(
            col().w_full().gap(2.0).child(today_axis).child(
                row()
                    .key("stats-curve-range-axis")
                    .w_full()
                    .pr(54.0)
                    .items_center()
                    .justify_between()
                    .child(text(start_axis_label).font(mono(10.5, 400.0)).color(p.ink3))
                    .child(text(end_axis_label).font(mono(10.5, 400.0)).color(p.ink3)),
            ),
        )
        .into_el()
}

fn usage_breakdown_card(s: &UiState, resolved: &ResolvedUsageView, p: &Palette) -> El {
    let mult_badge = if resolved.auto_parse_multiplier {
        pill("自动倍率：已开启", p.good_ink, p.good_soft, false)
    } else {
        pill("自动倍率：已关闭", p.ink2, p.tag_bg, false)
    };

    let metric_cell = |key: &'static str, label: &str, value: String, hint: String| {
        col()
            .key(key)
            .grow(1.0)
            .min_w(0.0)
            .px(12.0)
            .py(10.0)
            .radius(8.0)
            .fill(p.field_bg)
            .border(1.0, p.line)
            .gap(3.0)
            .child(text(label).font(sans(11.0, 400.0)).color(p.ink3))
            .child(
                text(value)
                    .font(mono(15.0, 600.0))
                    .color(p.ink)
                    .truncate()
                    .min_w(0.0),
            )
            .child(
                text(hint)
                    .font(sans(10.5, 400.0))
                    .color(p.ink3)
                    .truncate()
                    .min_w(0.0),
            )
    };

    let delta_hint = if resolved.auto_parse_multiplier {
        "已按节点倍率折算".into()
    } else {
        "按 1x 代理流量累计".into()
    };

    let (formula_subtitle, core_metrics, has_baseline) =
        if let Some(base) = resolved.anchor_baseline_bytes {
            let is_manual = resolved.anchor_source == UsageAnchorSource::ManualCalibration;
            let (base_title, delta_title, base_hint, formula) = if is_manual {
                let hint = match &resolved.anchor_updated_label {
                    Some(t) => format!("手动校准 · {t}"),
                    None => "手动校准基准".into(),
                };
                (
                    "校准基准",
                    "校准后新增",
                    hint,
                    "当前已用 = 校准基准 + 校准后本地新增（不含校准前历史与直连）",
                )
            } else {
                let hint = match &resolved.anchor_updated_label {
                    Some(t) => format!("机场同步 · {t}"),
                    None => "机场订阅快照".into(),
                };
                (
                    "机场基准",
                    "同步后新增",
                    hint,
                    "当前已用 = 机场基准 + 同步后新增（不含直连）",
                )
            };
            let strip = row()
                .key("stats-usage-core-metrics")
                .w_full()
                .gap(10.0)
                .child(metric_cell(
                    "stats-metric-baseline",
                    base_title,
                    format_bytes(base),
                    base_hint,
                ))
                .child(metric_cell(
                    "stats-metric-post-delta",
                    delta_title,
                    format_bytes(resolved.post_anchor_delta_bytes),
                    delta_hint,
                ))
                .child(metric_cell(
                    "stats-metric-current-used",
                    "当前已用",
                    format_bytes(resolved.used_bytes),
                    "基准 + 新增".into(),
                ));
            (formula, strip, true)
        } else {
            let strip = row()
                .key("stats-usage-core-metrics")
                .w_full()
                .gap(10.0)
                .child(metric_cell(
                    "stats-metric-cycle-raw",
                    "本周期原始代理流量",
                    format_bytes(resolved.raw_proxy_bytes),
                    "本周期实测代理上行 + 下行（不含直连）".into(),
                ))
                .child(metric_cell(
                    "stats-metric-cycle-weighted",
                    "本周期计费流量",
                    format_bytes(resolved.weighted_proxy_bytes),
                    if resolved.auto_parse_multiplier {
                        "已按节点倍率折算 · 即当前已用".into()
                    } else {
                        "未启用倍率折算 (1x) · 即当前已用".into()
                    },
                ));
            (
                "当前已用 = 本周期代理流量 × 节点倍率（不含直连）",
                strip,
                false,
            )
        };

    let (node_section_title, node_section_scope_note, node_empty_text) =
        match resolved.node_breakdown_scope {
            UsageNodeBreakdownScope::ActiveConnections => (
                "当前活跃连接节点流量",
                "仅统计当前活跃连接，非本周期或校准后累计",
                "当前暂无活跃代理连接",
            ),
            UsageNodeBreakdownScope::BillingCycle => (
                "本周期节点流量明细",
                "本周期代理流量按节点与倍率汇总",
                "本周期暂无按节点记录的代理流量",
            ),
            UsageNodeBreakdownScope::None => (
                "节点流量明细",
                "按代理节点与倍率展示",
                "暂无按节点记录的代理流量",
            ),
        };

    let node_list_el: El = if resolved.node_breakdown.is_empty() {
        el().w_full()
            .py(14.0)
            .center()
            .child(text(node_empty_text).font(sans(11.5, 400.0)).color(p.ink3))
    } else {
        let rows: Vec<El> = resolved
            .node_breakdown
            .iter()
            .enumerate()
            .map(|(idx, nr)| {
                let (m_fg, m_bg) = match nr.source {
                    MultiplierSource::ManualOverride => (p.info_ink, p.info_soft),
                    MultiplierSource::AutoParsed if nr.multiplier.milli() > 1_000 => {
                        (p.warn_ink, p.warn_soft)
                    }
                    MultiplierSource::AutoParsed => (p.good_ink, p.good_soft),
                    MultiplierSource::Default | MultiplierSource::Disabled => (p.ink2, p.tag_bg),
                };
                let mut r = row()
                    .key(format!("stats-node-mult-row-{idx}"))
                    .w_full()
                    .py(8.0)
                    .items_center()
                    .gap(10.0);
                if idx > 0 {
                    r = r.border_sides([1.0, 0.0, 0.0, 0.0], p.line);
                }
                r.child(
                    text(&nr.node_name)
                        .font(sans(12.5, 500.0))
                        .color(p.ink)
                        .grow(1.0)
                        .min_w(0.0)
                        .truncate(),
                )
                .child(pill(
                    format!("{} · {}", nr.multiplier, nr.source.label()),
                    m_fg,
                    m_bg,
                    true,
                ))
                .child(
                    text(format!("原始 {}", format_bytes(nr.raw_bytes)))
                        .font(mono(11.5, 400.0))
                        .color(p.ink3)
                        .w(116.0),
                )
                .child(
                    text(format!("计费 {}", format_bytes(nr.weighted_bytes)))
                        .font(mono(12.0, 500.0))
                        .color(p.ink)
                        .w(116.0),
                )
            })
            .collect();
        col().w_full().children(rows)
    };

    let node_section = col()
        .key("stats-usage-node-section")
        .w_full()
        .gap(6.0)
        .child(
            row()
                .w_full()
                .items_center()
                .justify_between()
                .gap(8.0)
                .child(
                    text(node_section_title)
                        .key("stats-node-scope-title")
                        .font(sans(11.5, 500.0))
                        .color(p.ink2),
                )
                .child(
                    text(node_section_scope_note)
                        .key("stats-node-scope-note")
                        .font(sans(11.0, 400.0))
                        .color(p.ink3)
                        .truncate()
                        .min_w(0.0),
                ),
        )
        .child(node_list_el);

    let secondary_section: El = if has_baseline {
        let expanded = s.stats_usage_details_expanded;
        let toggle = row()
            .key("stats-usage-details-toggle")
            .w_full()
            .px(10.0)
            .py(8.0)
            .radius(8.0)
            .fill(p.field_bg)
            .border(1.0, p.line)
            .items_center()
            .justify_between()
            .gap(8.0)
            .hover(p.nav_hover)
            .cursor(Cursor::Pointer)
            .on_press(|st: &mut UiState| {
                st.stats_usage_details_expanded = !st.stats_usage_details_expanded;
            })
            .child(
                row()
                    .items_center()
                    .gap(6.0)
                    .min_w(0.0)
                    .child(
                        icon(
                            if expanded {
                                &icons::CHEVRON_DOWN
                            } else {
                                &icons::CHEVRON_RIGHT
                            },
                            12.0,
                        )
                        .color(p.ink3),
                    )
                    .child(
                        text("本周期本地记录与节点明细")
                            .font(sans(11.5, 500.0))
                            .color(p.ink2),
                    )
                    .child(
                        text("仅供参考，不重复计入基准")
                            .font(sans(11.0, 400.0))
                            .color(p.ink3)
                            .truncate()
                            .min_w(0.0),
                    ),
            )
            .child(
                text(if expanded { "收起" } else { "展开" })
                    .font(sans(11.0, 500.0))
                    .color(p.ink3),
            );

        let mut wrapper = col().w_full().gap(10.0).child(toggle);
        if expanded {
            let local_record_strip = row()
                .key("stats-usage-local-cycle-ref")
                .w_full()
                .gap(10.0)
                .child(metric_cell(
                    "stats-ref-cycle-raw",
                    "本周期本地原始代理流量",
                    format_bytes(resolved.raw_proxy_bytes),
                    "本周期实测代理上行 + 下行（不含直连）".into(),
                ))
                .child(metric_cell(
                    "stats-ref-cycle-weighted",
                    "本周期本地倍率加权流量",
                    format_bytes(resolved.weighted_proxy_bytes),
                    if resolved.auto_parse_multiplier {
                        "本周期本地按节点倍率折算，不与基准叠加".into()
                    } else {
                        "本周期本地 1x 代理流量，不与基准叠加".into()
                    },
                ));
            wrapper = wrapper.child(
                col()
                    .key("stats-usage-details-panel")
                    .w_full()
                    .gap(12.0)
                    .pt(2.0)
                    .child(local_record_strip)
                    .child(node_section),
            );
        }
        wrapper
    } else {
        col()
            .w_full()
            .pt(4.0)
            .border_sides([1.0, 0.0, 0.0, 0.0], p.line)
            .child(node_section)
    };

    card(p)
        .key("stats-usage-breakdown-card")
        .w_full()
        .padding(14.0)
        .gap(10.0)
        .child(
            row()
                .w_full()
                .items_center()
                .justify_between()
                .gap(10.0)
                .child(
                    row()
                        .items_center()
                        .gap(8.0)
                        .min_w(0.0)
                        .child(text("用量明细").font(sans(12.5, 500.0)).color(p.ink2))
                        .child(
                            text(formula_subtitle)
                                .key("stats-breakdown-formula")
                                .font(sans(11.0, 400.0))
                                .color(p.ink3)
                                .truncate()
                                .min_w(0.0),
                        ),
                )
                .child(el().key("stats-mult-mode-badge").child(mult_badge)),
        )
        .child(core_metrics)
        .child(secondary_section)
        .into_el()
}

/// Usage estimation settings modal overlay rendered at the root shell level (clear of traffic lights).
pub fn usage_config_modal(s: &UiState, p: &Palette) -> El {
    let target_sub = s
        .stats_modal_target_sub_id
        .as_deref()
        .and_then(|id| s.app.settings.subscriptions.iter().find(|sub| sub.id == id))
        .or_else(|| s.app.stats_target_subscription());
    let target_name = target_sub
        .map(|sub| s.app.settings.subscription_label(sub))
        .unwrap_or_else(|| "默认配置".into());
    let has_saved_quota = s
        .app
        .settings
        .usage_estimate_for(target_sub.map(|sub| sub.id.as_str()))
        .quota_bytes
        .is_some();

    let quota_presets =
        row()
            .items_center()
            .gap(6.0)
            .children([100u32, 200, 500, 1000].into_iter().map(|gb| {
                let gb_str = gb.to_string();
                chip(
                    format!("stats-quota-preset-{gb}"),
                    &format!("{gb} GB"),
                    None,
                    s.stats_modal_quota_edit.text.trim() == gb_str,
                    p,
                    move |st| {
                        st.stats_modal_quota_edit.replace_text(gb.to_string());
                        st.stats_modal_error = None;
                    },
                )
            }));

    let threshold_chips =
        row()
            .items_center()
            .gap(6.0)
            .children(USAGE_ALERT_THRESHOLDS.into_iter().map(|t| {
                let active = s.stats_modal_thresholds.contains(&t);
                chip(
                    format!("stats-thresh-{t}"),
                    &format!("{t}%"),
                    None,
                    active,
                    p,
                    move |st| st.toggle_stats_modal_threshold(t),
                )
            }));

    let mut body = col()
        .key("stats-usage-modal")
        .w(460.0)
        .padding(18.0)
        .gap(14.0)
        .radius(R_MD)
        .continuous_corners()
        .backdrop_blur(12.0)
        .fill((if p.dark { p.pop } else { p.card_top }).alpha(0.94))
        .border(1.0, p.line2)
        .shadow(14.0, 36.0, p.shadow_color(if p.dark { 0.60 } else { 0.22 }))
        .transition(
            Transition::scale(0.96)
                .combined(Transition::opacity())
                .springs(motion::OVERLAY_SPRINGS),
        )
        .on_press(|_: &mut UiState| {})
        .child(
            row()
                .w_full()
                .items_center()
                .justify_between()
                .gap(8.0)
                .child(
                    row()
                        .items_center()
                        .gap(8.0)
                        .child(text("用量预估设置").font(sans(14.5, 600.0)).color(p.ink))
                        .child(
                            text(target_name)
                                .max_w(230.0)
                                .truncate()
                                .font(sans(12.0, 400.0))
                                .color(p.ink2),
                        ),
                )
                .child(
                    el().key("stats-modal-close")
                        .role("button")
                        .label("关闭弹窗")
                        .size(24.0, 24.0)
                        .radius(6.0)
                        .hover(p.nav_hover)
                        .cursor(Cursor::Pointer)
                        .center()
                        .on_press(|st: &mut UiState| st.close_stats_usage_modal())
                        .child(icon(&icons::CLOSE, 13.0).color(p.ink2)),
                ),
        )
        .child(
            col()
                .w_full()
                .gap(6.0)
                .child(text("套餐总额 (GB)").font(sans(12.0, 500.0)).color(p.ink2))
                .child(
                    row()
                        .w_full()
                        .h(32.0)
                        .px(10.0)
                        .radius(7.0)
                        .continuous_corners()
                        .fill(p.field_bg)
                        .border(1.0, p.line2)
                        .focus_within_ring(2.5, 1.0, p.focus_ring_color())
                        .items_center()
                        .gap(8.0)
                        .child(
                            themed_text_input(&s.stats_modal_quota_edit, mono(12.5, 400.0), p)
                                .key("stats-modal-quota-in")
                                .single_line()
                                .grow(1.0)
                                .min_w(0.0)
                                .placeholder("例如 200", p.ink3)
                                .on_edit(|st: &mut UiState| &mut st.stats_modal_quota_edit)
                                .on_input_change(|st: &mut UiState, _| {
                                    st.stats_modal_error = None;
                                })
                                .on_submit(|st: &mut UiState, _| st.save_stats_usage_modal()),
                        )
                        .child(text("GB").font(mono(11.5, 500.0)).color(p.ink3)),
                )
                .child(quota_presets),
        )
        .child(
            row()
                .w_full()
                .items_center()
                .justify_between()
                .gap(12.0)
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(2.0)
                        .child(text("每月重置日").font(sans(12.0, 500.0)).color(p.ink2))
                        .child(
                            text("按自然月计算周期（1–31，超出当月天数时取月末）")
                                .font(sans(11.0, 400.0))
                                .color(p.ink3)
                                .truncate()
                                .min_w(0.0),
                        ),
                )
                .child(
                    row()
                        .w(88.0)
                        .h(32.0)
                        .px(10.0)
                        .radius(7.0)
                        .continuous_corners()
                        .fill(p.field_bg)
                        .border(1.0, p.line2)
                        .focus_within_ring(2.5, 1.0, p.focus_ring_color())
                        .items_center()
                        .gap(6.0)
                        .child(
                            themed_text_input(&s.stats_modal_reset_edit, mono(12.5, 400.0), p)
                                .key("stats-modal-reset-in")
                                .single_line()
                                .grow(1.0)
                                .min_w(0.0)
                                .placeholder("1", p.ink3)
                                .on_edit(|st: &mut UiState| &mut st.stats_modal_reset_edit)
                                .on_input_change(|st: &mut UiState, _| {
                                    st.stats_modal_error = None;
                                })
                                .on_submit(|st: &mut UiState, _| st.save_stats_usage_modal()),
                        )
                        .child(text("日").font(sans(11.5, 400.0)).color(p.ink3)),
                ),
        )
        .child(
            row()
                .w_full()
                .items_center()
                .justify_between()
                .gap(10.0)
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(2.0)
                        .child(text("服务商重置时区").font(sans(12.0, 500.0)).color(p.ink2))
                        .child(
                            text("固定 UTC 偏移，如 +08:00，按该时区零点重置")
                                .font(sans(11.0, 400.0))
                                .color(p.ink3),
                        ),
                )
                .child(
                    row()
                        .w(126.0)
                        .h(32.0)
                        .px(10.0)
                        .radius(7.0)
                        .continuous_corners()
                        .fill(p.field_bg)
                        .border(1.0, p.line2)
                        .focus_within_ring(2.5, 1.0, p.focus_ring_color())
                        .items_center()
                        .gap(6.0)
                        .child(text("UTC").font(sans(11.5, 400.0)).color(p.ink3))
                        .child(
                            themed_text_input(&s.stats_modal_zone_edit, mono(12.5, 400.0), p)
                                .key("stats-modal-zone-in")
                                .single_line()
                                .grow(1.0)
                                .min_w(0.0)
                                .placeholder("+00:00", p.ink3)
                                .on_edit(|st: &mut UiState| &mut st.stats_modal_zone_edit)
                                .on_input_change(|st: &mut UiState, _| st.stats_modal_error = None)
                                .on_submit(|st: &mut UiState, _| st.save_stats_usage_modal()),
                        ),
                ),
        )
        .child(
            row()
                .w_full()
                .pt(10.0)
                .border_sides([1.0, 0.0, 0.0, 0.0], p.line)
                .items_center()
                .justify_between()
                .gap(12.0)
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(2.0)
                        .child(
                            text("自动解析节点倍率")
                                .font(sans(12.0, 500.0))
                                .color(p.ink2),
                        )
                        .child(
                            text("自动识别 0.5x / 1.5x / 2倍 等标记（配置已预留单节点覆写扩展）")
                                .font(sans(11.0, 400.0))
                                .color(p.ink3)
                                .wrap()
                                .min_w(0.0),
                        ),
                )
                .child(switch_control(
                    "stats-modal-auto-mult",
                    s.stats_modal_auto_mult,
                    false,
                    p,
                    |st| {
                        st.stats_modal_auto_mult = !st.stats_modal_auto_mult;
                    },
                )),
        )
        .child(
            col()
                .w_full()
                .pt(10.0)
                .border_sides([1.0, 0.0, 0.0, 0.0], p.line)
                .gap(8.0)
                .child(
                    row()
                        .w_full()
                        .items_center()
                        .justify_between()
                        .gap(12.0)
                        .child(
                            col()
                                .grow(1.0)
                                .min_w(0.0)
                                .gap(2.0)
                                .child(text("用量阈值提醒").font(sans(12.0, 500.0)).color(p.ink2))
                                .child(
                                    text("每个计费周期内，每条提醒线只提醒一次")
                                        .font(sans(11.0, 400.0))
                                        .color(p.ink3)
                                        .wrap()
                                        .min_w(0.0),
                                ),
                        )
                        .child(switch_control(
                            "stats-modal-alerts",
                            s.stats_modal_alerts_enabled,
                            false,
                            p,
                            |st| {
                                st.stats_modal_alerts_enabled = !st.stats_modal_alerts_enabled;
                            },
                        )),
                )
                .child(if s.stats_modal_alerts_enabled {
                    col()
                        .w_full()
                        .gap(10.0)
                        .child(
                            row()
                                .w_full()
                                .items_center()
                                .justify_between()
                                .child(text("触发阈值").font(sans(11.5, 400.0)).color(p.ink3))
                                .child(threshold_chips),
                        )
                        .child(
                            row()
                                .w_full()
                                .items_center()
                                .justify_between()
                                .child(
                                    col()
                                        .gap(2.0)
                                        .child(
                                            text("关窗后发送系统通知")
                                                .font(sans(12.0, 500.0))
                                                .color(p.ink2),
                                        )
                                        .child(
                                            text("仅显示触发的百分比，需允许 macOS 通知")
                                                .font(sans(11.0, 400.0))
                                                .color(p.ink3),
                                        ),
                                )
                                .child(switch_control(
                                    "stats-modal-system-notifications",
                                    s.stats_modal_system_notifications,
                                    false,
                                    p,
                                    |st| {
                                        st.stats_modal_system_notifications =
                                            !st.stats_modal_system_notifications;
                                    },
                                )),
                        )
                } else {
                    el()
                }),
        );

    if let Some(err) = &s.stats_modal_error {
        body = body.child(
            text(err)
                .key("stats-modal-error")
                .font(sans(11.5, 500.0))
                .color(p.bad_ink),
        );
    }

    let mut footer = row()
        .w_full()
        .pt(8.0)
        .border_sides([1.0, 0.0, 0.0, 0.0], p.line)
        .items_center()
        .justify_between()
        .gap(8.0);
    footer = footer.child(if has_saved_quota {
        button_ghost(
            "stats-modal-clear",
            None,
            "清除配置",
            false,
            true,
            p,
            UiState::clear_stats_usage_config,
        )
    } else {
        el()
    });
    footer = footer.child(
        row()
            .items_center()
            .gap(8.0)
            .child(button_tonal("stats-modal-cancel", None, "取消", p, |st| {
                st.close_stats_usage_modal();
            }))
            .child(button_primary(
                "stats-modal-save",
                None,
                if s.saving_usage() {
                    "保存中…"
                } else {
                    "保存设置"
                },
                p,
                |st| {
                    st.save_stats_usage_modal();
                },
            )),
    );

    body = body.child(footer);

    el().key("stats-modal-scrim")
        .pin(Some(0.0), Some(46.0), Some(0.0), Some(0.0))
        .fill(p.shadow_color(if p.dark { 0.48 } else { 0.20 }))
        .on_press(|st: &mut UiState| st.close_stats_usage_modal())
        .center()
        .child(body)
}
