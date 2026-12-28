//! Stats page (`Page::Stats`):
//! - 「分流」: locally retained traffic, sampled rankings and a separate active connection snapshot.
//! - 「订阅用量」: ProviderData / LocalEstimate / Unconfigured three-state view, cumulative curve +
//!   dashed cycle extrapolation + quota cap line, node-multiplier estimation breakdown, one-click
//!   calibration, alert card highlight + per-cycle deduplicated Toast, and usage config modal.

use std::fmt::Write;

use crate::layout::{
    ElementExt, card_row, dot, flex_col, full_row, inline_row, overlay_transition, row_strip,
    split_row, stack, styled_text,
};
use meowoo_model::StatsRankDimension::{App, Domain, Node, Rule};
use meowoo_model::format::{format_bytes, format_bytes_parts, format_count, format_relative_unix};
use meowoo_model::traffic_ledger::DAILY_RANK_LIMIT;
use meowoo_model::{
    BillingOffset, MultiplierSource, ResolvedUsageView, STATS_RETENTION_DAYS, SplitPeriodData,
    SplitRankItem, StatsRange, StatsRankDimension, StatsTab, USAGE_ALERT_THRESHOLDS,
    UsageAnchorSource, UsageNodeBreakdownScope, UsageSourceState,
};
use rune::{Cursor, El, TextEdit, Transition, col, el, icon, row, text};

use crate::chart::{split_donut_chart, split_stacked_bar_chart, usage_projection_chart};
use crate::icons;
use crate::state::UiState;
use crate::theme::{Palette, R_MD, mono, motion, sans};
use crate::widgets::ButtonStyle::{Primary, Tonal};
use crate::widgets::{
    ButtonState, app_avatar, chip, country_badge_box, pill, progress_bar_fluid_colored,
    shimmer_bar, switch_control, tag, themed_text_input,
};

pub fn view(s: &UiState, p: &Palette, content_w: f32) -> El {
    let tab = s.app.stats.tab;
    let tab_seg = p.segments(
        "stats:tab-seg",
        tab,
        [
            ("stats-tab-split", StatsTab::Split.label(), StatsTab::Split),
            ("stats-tab-usage", StatsTab::Usage.label(), StatsTab::Usage),
        ],
        |st, tab| {
            st.app.stats.tab = tab;
            if tab == StatsTab::Split {
                st.stats_calibrate_error = None;
            }
        },
    );
    let (right_controls, key, content) = match tab {
        StatsTab::Split => {
            let accounting = &s.app.traffic_accounting;
            let local = if accounting.as_of_unix > 0 {
                let zone = BillingOffset::from((accounting.local_offset_seconds / 60) as i16);
                format!("本地 {zone}")
            } else {
                "系统本地时间".into()
            };
            let range_seg = p.segments(
                "stats:range-seg",
                s.app.stats.range,
                StatsRange::ALL.map(|r| (format!("stats-range-{}", r.slug()), r.label(), r)),
                |st, range| st.app.stats.range = range,
            );
            let controls = inline_row(10.0).children([
                el().key("stats-retention-note")
                    .h(26.0)
                    .px(9.0)
                    .framed(7.0, p.tag_bg, p.line)
                    .center()
                    .child(p.caption(format!(
                        "{local} · 保留 {STATS_RETENTION_DAYS} 天（含今天）"
                    ))),
                range_seg,
            ]);
            (
                controls,
                "stats-body-split",
                split_tab_view(s, p, content_w),
            )
        }
        StatsTab::Usage => {
            let mut right = inline_row(8.0)
                .key("stats-usage-actions")
                .shrink()
                .flex_wrap()
                .justify_end();
            if s.app.settings.subscriptions.len() > 1 {
                right.push_child(p.hint("查看套餐不会切换线路").key("stats-usage-view-hint"));
            }
            let controls = right.child(usage_settings_button(true, p));
            (controls, "stats-body-usage", usage_tab_view(s, p))
        }
    };

    stack(16.0).children([
        split_row(12.0)
            .key("stats-header-row")
            .children([tab_seg, right_controls]),
        el().full_width(key)
            .transition(Transition::blur_replace().springs(motion::PAGE_SPRINGS))
            .child(content),
    ])
}

fn split_tab_view(s: &UiState, p: &Palette, content_w: f32) -> El {
    let stats = &s.app.stats;
    let live = stats.rank_live || requires_live_domain(s);
    let rank = live.then_some(stats.rank_dim);
    let current = s.app.split_for_display(stats.range, rank);
    let split = stats.active_split().unwrap_or(&current);
    let body = stack(16.0).key("stats-split-view");
    let body = if split.is_empty() {
        body.child(split_empty_view(stats.range, p))
    } else {
        let days = stats.range.days_per_bar(&s.app.traffic_accounting);
        let (kpis, charts) = split_summary(split, stats.range, days, content_w, p);
        body.child(kpis).child(charts.enter_delay(0.025))
    };
    body.child(split_rank_card(s, &current, live, p, content_w).enter_delay(0.050))
}

fn empty_content(gap: f32, width: f32, heading: [El; 2], subtitle: String, p: &Palette) -> El {
    stack(gap).items_center().children(heading).child(
        styled_text(subtitle, sans(12.0, 400.0).lh(18.0), p.ink3)
            .max_w(width)
            .wrap(),
    )
}

fn split_empty_view(range: StatsRange, p: &Palette) -> El {
    let mark = el()
        .size(42.0, 42.0)
        .framed(12.0, p.tag_bg, p.line2)
        .center()
        .child(icon(&icons::STATS, 20.0).color(p.ink3));
    let title = p.subheading(format!("{}暂无分流统计记录", range.label()));
    let subtitle = format!(
        "Meowoo 按系统本地日期汇总流量，保留最近 {STATS_RETENTION_DAYS} 天。可在下方查看当前活跃连接。"
    );
    let content = empty_content(10.0, 460.0, [mark, title], subtitle, p);
    col()
        .padding(36.0)
        .child(content)
        .in_page_card("stats-split-empty", p)
}

fn split_summary(
    split: &SplitPeriodData,
    range: StatsRange,
    days: u64,
    content_w: f32,
    p: &Palette,
) -> (El, El) {
    let kpi_card =
        |key: &str, label: String, bytes, sub: String, dot_color: Option<rune::Color>| {
            let (val, unit) = format_bytes_parts(bytes);
            let head = full_row(6.0)
                .children(dot_color.map(|color| dot(6.0, color)))
                .child(styled_text(label, sans(11.5, 500.0), p.ink3).truncate_to_fit());

            let val_row = row_strip(4.0)
                .items_end()
                .child(styled_text(val, mono(20.0, 600.0), p.ink).truncate_to_fit())
                .children((!unit.is_empty()).then(|| p.small_detail(unit).pb(2.0)));

            col()
                .insets(14.0, 13.0)
                .gap(6.0)
                .children([head, val_row, p.caption(sub).truncate_to_fit()])
                .in_flex_card(key, p)
        };

    let total = kpi_card(
        "stats-kpi-total",
        "总流量".into(),
        split.total_bytes,
        format!("{}累计 · 上传和下载", range.label()),
        None,
    );
    let mut kpis = card_row(12.0).key("stats-kpi-row").child(total);
    let shares = p.traffic_shares(split);
    let mut donut_legend = stack(6.0);
    let keys = [
        ("stats-kpi-proxy", "stats-donut-proxy"),
        ("stats-kpi-direct", "stats-donut-direct"),
        ("stats-kpi-unclassified", "stats-donut-unclassified"),
    ];
    for ((kpi_key, donut_key), (label, color, bytes, pct)) in keys.into_iter().zip(shares) {
        kpis.push_child(kpi_card(
            kpi_key,
            format!("{label}流量"),
            bytes,
            format!("占比 {pct:.1}%"),
            Some(color),
        ));
        donut_legend.push_child(full_row(8.0).key(donut_key).children([
            dot(8.0, color),
            p.label(label).flexible().truncate(),
            styled_text(format!("{pct:.1}%"), mono(11.5, 500.0), p.ink),
            p.mono_caption(format_bytes(bytes)),
        ]));
    }

    let title = if days > 1 {
        format!("流量趋势 · 每柱 {days} 天，标首日")
    } else {
        "代理 / 直连流量趋势".into()
    };
    let chart = || col().padding(16.0).gap(12.0);
    let bar_card = chart()
        .child(split_row(8.0).children([p.section_title(title), p.traffic_legend()]))
        .child(split_stacked_bar_chart(&split.buckets, p))
        .in_flex_card("stats-split-bar-card", p);

    let donut_w = if content_w >= 860.0 { 276.0 } else { 248.0 };
    let donut_card = chart()
        .children([
            split_row(0.0)
                .child(p.section_title("分流占比"))
                .child(p.caption("含未归类")),
            el().w_full().center().child(split_donut_chart(
                shares.map(|(_, color, bytes, _)| (bytes, color)),
                format_bytes(split.total_bytes),
                p,
            )),
            donut_legend,
        ])
        .in_card(p)
        .key("stats-split-donut-card")
        .w(donut_w);

    let charts = card_row(16.0)
        .key("stats-charts-row")
        .child(bar_card)
        .child(donut_card);
    (kpis, charts)
}

fn historical_ranking(s: &UiState) -> (&[SplitRankItem], String) {
    let stats = &s.app.stats;
    let dim = stats.rank_dim;
    let range = stats.range.label();
    if dim != Domain
        && let Some(history) = stats.active_split()
    {
        return (
            history.ranking(dim),
            format!("{range} · 本地采样流量 · 按采样时的本地日期汇总"),
        );
    }
    if let Some(period) = s.app.traffic_accounting.sampled_rankings.get(&stats.range) {
        let (rank, label) = match dim {
            App => (&period.apps, dim.label()),
            Rule => (&period.rules, "规则类型"),
            Node => (&period.nodes, dim.label()),
            Domain => (&period.domains, dim.label()),
        };
        if !rank.items.is_empty() {
            let note = if period.truncated.contains(&dim) {
                format!("每日最多 {DAILY_RANK_LIMIT} 项，排行已截断，流量可能偏低")
            } else {
                "短连接可能遗漏".into()
            };
            let days = rank.days;
            let bytes = format_bytes(rank.sampled_bytes);
            let scope = format!(
                "{range} · 按{label}汇总 · 采样覆盖 {days} 个本地日，已记录 {bytes} · {note}"
            );
            return (&rank.items, scope);
        }
    }
    (&[], format!("{range} · 仅统计采样时能识别的代理和直连流量"))
}

fn requires_live_domain(s: &UiState) -> bool {
    s.app.stats.rank_dim == Domain && !s.app.traffic_accounting.domain_history_enabled
}

fn split_rank_card(
    s: &UiState,
    current: &SplitPeriodData,
    live: bool,
    p: &Palette,
    content_w: f32,
) -> El {
    let stats = &s.app.stats;
    let dim = stats.rank_dim;
    let enabled = s.app.traffic_accounting.domain_history_enabled;
    let dim_seg = p.segments(
        "stats:rank-seg",
        dim,
        StatsRankDimension::ALL.map(|d| {
            let label = if d == Domain && !enabled {
                "域名 · 实时"
            } else {
                d.label()
            };
            (format!("stats-rank-{}", d.slug()), label, d)
        }),
        |st, d| st.app.stats.rank_dim = d,
    );
    let scope_seg = p.segments(
        "stats:rank-scope-seg",
        live,
        [
            ("stats-rank-history", "区间排行", false),
            ("stats-rank-live", "实时排行", true),
        ],
        |st, live| {
            st.app.stats.rank_live = live;
            if !live && requires_live_domain(st) {
                st.app.stats.rank_dim = App;
            }
        },
    );
    let (items, scope) = if live {
        let note = if requires_live_domain(s) {
            "域名仅实时显示，不保存历史"
        } else {
            "不受日期筛选影响"
        };
        (
            current.ranking(dim),
            format!("当前活跃连接 · 从建立至今的流量 · {note}"),
        )
    } else {
        historical_ranking(s)
    };
    let max_bytes = items.iter().map(|i| i.bytes).max().unwrap_or(1).max(1);
    let bar_w = if content_w >= 860.0 { 164.0 } else { 108.0 };
    let rows_el: El = if items.is_empty() {
        let message = if live {
            "当前没有活跃连接".into()
        } else {
            format!("这段时间没有采到可用于{}排行的流量", dim.label())
        };
        el().full_width("stats-rank-empty")
            .py(24.0)
            .center()
            .child(styled_text(message, sans(12.5, 400.0), p.ink3))
    } else {
        col().w_full().children(
            items
                .iter()
                .enumerate()
                .map(|(idx, item)| split_rank_row(idx, item, dim, max_bytes, bar_w, live, p)),
        )
    };

    let mut ranking = col().children([
        split_row(10.0)
            .key("stats-active-connections")
            .insets(16.0, 11.0)
            .bottom_divider(p)
            .children([
                p.label(format!(
                    "当前活跃连接 {} 条 · 其中拦截标记 {} 条",
                    format_count(current.new_connections),
                    format_count(current.blocked_connections)
                )),
                p.caption("不随日期变化 · 历史新建与拦截次数未记录"),
            ]),
        split_row(12.0)
            .px(16.0)
            .pt(12.0)
            .child(scope_seg)
            .child(dim_seg),
        p.caption(scope)
            .full_width("stats-rank-scope")
            .wrap()
            .insets(16.0, 9.0),
    ]);
    if dim == Domain {
        let (description, action) = if enabled {
            (
                "本机只保留最近 90 天（含今天）的域名和流量。关闭后清空。",
                "关闭并清空域名历史",
            )
        } else {
            (
                "开启后才记录域名和流量，仅在本机保留最近 90 天（含今天）。",
                "开启域名历史",
            )
        };
        ranking.push_child(split_row(8.0).px(16.0).pb(8.0).children([
            p.small_detail(description).flexible().wrap(),
            p.tonal("stats-domain-history", action, move |st| {
                if st.dispatch(meowoo_model::UiCommand::SetDomainHistory(!enabled)) {
                    st.app.stats.rank_live = false;
                }
            }),
        ]));
    }
    ranking
        .child(rows_el)
        .in_page_card("stats-split-rank-card", p)
}

fn divided_row(idx: usize, gap: f32, p: &Palette) -> El {
    let line = full_row(gap);
    if idx == 0 {
        line
    } else {
        line.border_sides([1.0, 0.0, 0.0, 0.0], p.line)
    }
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
    let blocked = item.blocked_count > 0 && item.proxy_bytes == 0 && item.direct_bytes == 0;
    let (bar_color, proxy) = if blocked || item.name == "REJECT" {
        (p.bad, false)
    } else if item.name == "DIRECT" || item.direct_bytes > item.proxy_bytes {
        (p.up, false)
    } else {
        (p.accent_fill, true)
    };

    let badge_el = match dim {
        App => app_avatar(&item.badge, &item.name, 26.0, p),
        Node => country_badge_box(&item.badge, proxy, false, p),
        Domain | Rule => tag(&item.badge, p),
    };

    let subtitle = if live {
        item.subtitle.as_str()
    } else {
        "区间采样流量"
    };
    divided_row(idx, 12.0, p)
        .key(format!("stats-rank-row-{idx}"))
        .insets(16.0, 10.0)
        .hover(p.row_hover)
        .children([
            styled_text(format!("#{}", idx + 1), mono(11.0, 500.0), p.ink3).w(24.0),
            badge_el,
            p.rank_description(item, subtitle, matches!(dim, Domain | Rule), 2.0),
            el().w(bar_w)
                .child(progress_bar_fluid_colored(ratio, bar_color, p)),
            col().w(96.0).items_end().gap(2.0).children([
                p.mono_value(format_bytes(item.bytes)),
                if live {
                    p.fine_print(format!("{} 条活跃连接", format_count(item.connections)))
                } else {
                    el()
                },
            ]),
        ])
}

fn usage_tab_view(s: &UiState, p: &Palette) -> El {
    let target = s.app.stats_target_subscription();
    let synced = target.and_then(|sub| sub.userinfo_synced_at_unix);
    let mut resolved = s.app.resolve_subscription_usage_view(target);
    if let Some(sub) = target {
        resolved.subscription_name = s.app.settings.subscription_label(sub);
    }

    let mut view = stack(12.0).key("stats-usage-view");
    if s.app.settings.subscriptions.len() > 1 {
        view.push_child(usage_plan_comparison(s, &resolved, p));
    }
    if resolved.source_state == UsageSourceState::Unconfigured {
        return view.child(usage_unconfigured_view(&resolved, p));
    }

    let view = view.child(usage_hero_card(s, &resolved, synced, p));
    let breakdown = usage_breakdown_card(s, &resolved, p);
    let curve = usage_curve_card(&resolved, p);
    if resolved.anchor_baseline_bytes.is_some() {
        view.child(breakdown).child(curve)
    } else {
        view.child(curve).child(breakdown)
    }
}

fn usage_plan_comparison(s: &UiState, selected: &ResolvedUsageView, p: &Palette) -> El {
    let settings = &s.app.settings;
    let mut plans = row_strip(8.0).key("stats-usage-plans").flex_wrap();
    for sub in &settings.subscriptions {
        let viewing = sub.id == selected.subscription_id;
        let in_use = settings.active_subscription_id.as_ref() == Some(&sub.id);
        let other = (!viewing).then(|| s.app.resolve_subscription_usage_view(Some(sub)));
        let usage = other.as_ref().unwrap_or(selected);
        let name = settings.subscription_label(sub);
        let id = sub.id.clone();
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
        let status =
            |key: &str, label: &str, color| styled_text(label, sans(11.0, 500.0), color).key(key);
        let accessible = format!("查看 {name}，{balance}");
        let title = full_row(6.0)
            .child(
                styled_text(name, sans(12.0, 500.0), p.ink)
                    .key(format!("stats-sub-name-{id}"))
                    .w(0.0)
                    .flexible()
                    .truncate_middle(),
            )
            .children(in_use.then(|| status("stats-plan-active", "使用中", p.good_ink)))
            .children(viewing.then(|| status("stats-plan-viewing", "正在查看", p.accent_text)));
        plans.push_child(
            col()
                .key(format!("stats-sub-{id}"))
                .role("button")
                .label(accessible)
                .w(208.0)
                .grow(1.0)
                .gap(4.0)
                .insets(10.0, 7.0)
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
                .children([
                    title,
                    full_row(6.0).children([
                        styled_text(balance, sans(11.5, 500.0), color)
                            .key(format!("stats-plan-balance-{}", sub.id)),
                        p.caption(usage.source_badge_label()).shrink().truncate(),
                    ]),
                ]),
        );
    }
    plans
}

fn usage_settings_button(in_header: bool, p: &Palette) -> El {
    let (key, style, title) = if in_header {
        ("stats-usage-settings-btn", Tonal, "预估设置")
    } else {
        ("stats-unset-config-btn", Primary, "配置用量预估")
    };
    p.button(
        key,
        style,
        &icons::SETTINGS,
        title,
        UiState::open_stats_usage_modal,
    )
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

    let badge = pill(resolved.source_state.label(), p.ink2, p.tag_bg, false);
    let title = p.heading("尚未配置订阅用量预估");
    let action = usage_settings_button(false, p);
    let content = empty_content(12.0, 480.0, [badge, title], subtitle, p)
        .child(inline_row(10.0).pt(4.0).child(action));
    col()
        .padding(36.0)
        .child(content)
        .in_page_card("stats-usage-unset-card", p)
}

fn usage_hero_card(
    s: &UiState,
    resolved: &ResolvedUsageView,
    synced: Option<u64>,
    p: &Palette,
) -> El {
    let pct = resolved.usage_pct.unwrap_or(0.0);
    let quota_total = resolved.quota_bytes.unwrap_or(0);
    let over_quota = resolved.used_bytes > quota_total && quota_total > 0;

    let (bar_color, pct_fg, pct_bg) = p.usage_colors(resolved.alert_level);

    let top_left = inline_row(8.0)
        .w(0.0)
        .flexible()
        .children([
            p.subheading(&resolved.subscription_name)
                .key("stats-usage-subscription-name")
                .shrink()
                .truncate_middle(),
            p.usage_source("stats-source-badge", resolved),
        ])
        .children(p.usage_alert(
            "stats-usage-alert-badge",
            resolved.alert_level,
            false,
            over_quota,
        ));

    let ResolvedUsageView {
        reset_day,
        elapsed_days,
        cycle_days,
        days_remaining,
        reset_offset,
        ..
    } = resolved;
    let cycle_meta = if *elapsed_days == 0 {
        format!("每月 {reset_day} 日重置 · 等待周期数据 · {reset_offset}")
    } else if let Some(exp) = &resolved.expire_date {
        format!(
            "每月 {reset_day} 日重置 · 第 {elapsed_days}/{cycle_days} 天（余 {days_remaining} 天）· 到期 {exp} · {reset_offset}"
        )
    } else {
        format!(
            "每月 {reset_day} 日重置 · 本周期第 {elapsed_days}/{cycle_days} 天（余 {days_remaining} 天） · {reset_offset}"
        )
    };

    let (used_num, used_unit) = format_bytes_parts(resolved.used_bytes);
    let ratio = super::usage_ratio(resolved.used_bytes, quota_total);

    let progress_bar_el = crate::widgets::fluid_bar(ratio, bar_color, 8.0, false, p);

    let hero = col().padding(14.0).gap(10.0);

    let balance = super::balance_label(resolved, quota_total, over_quota);
    let remain_el = if over_quota {
        styled_text(balance, sans(12.0, 500.0), p.bad_ink)
    } else {
        p.detail(balance)
    }
    .key("stats-usage-remaining");

    let quota = format!("/ {}", format_bytes(quota_total));
    let amount = row().items_end().gap(6.0).children([
        styled_text(used_num, mono(28.0, 600.0), p.ink).key("stats-usage-used-val"),
        styled_text(used_unit, sans(13.0, 400.0), p.ink2).pb(3.0),
        styled_text(quota, mono(13.0, 400.0), p.ink3)
            .key("stats-usage-quota-val")
            .pb(3.0),
    ]);
    let percent = pill(format!("{pct:.1}%"), pct_fg, pct_bg, true);
    let remaining = inline_row(10.0)
        .child(remain_el)
        .child(el().key("stats-usage-pct").child(percent));
    let hero = hero.children([
        split_row(12.0)
            .child(top_left)
            .child(p.hint(cycle_meta).key("stats-cycle-meta").truncate_to_fit()),
        row_strip(12.0)
            .items_end()
            .justify_between()
            .child(amount)
            .child(remaining),
        progress_bar_el,
        usage_budget(s, resolved, synced, p),
        calibration_panel(s, resolved, p),
    ]);
    p.usage_card(resolved, hero)
        .full_width("stats-usage-hero-card")
}

fn calibration_panel(s: &UiState, resolved: &ResolvedUsageView, p: &Palette) -> El {
    let manual = resolved.is_manual_calibrated();
    let is_syncing = s.syncing_subscription() == Some(resolved.subscription_id.as_str())
        && !resolved.subscription_id.is_empty();
    let cal_status = match (&resolved.calibration_label, resolved.source_state) {
        (Some(lbl), _) if manual => format!("{lbl} · 本地估算"),
        (Some(lbl), _) => lbl.clone(),
        (None, UsageSourceState::ProviderData) => "基于上次机场同步快照，点击可拉取最新用量".into(),
        (None, _) => "未校准 · 按本周期本地代理流量与节点倍率估算".into(),
    };
    let status_color = if manual {
        p.ink2
    } else if resolved.is_sync_degraded() {
        p.warn_ink
    } else {
        p.ink3
    };

    let error = s.stats_calibrate_error.as_deref();
    let sync = |key: &str, label: &str, action: fn(&mut UiState)| {
        p.render_button(
            key,
            Tonal,
            Some(&icons::REFRESH),
            if is_syncing { "同步中…" } else { label },
            ButtonState::new(is_syncing, false),
            action,
        )
    };
    let retry = || {
        sync(
            "stats-resync-btn",
            "重试同步",
            UiState::retry_stats_provider_sync,
        )
    };
    let submit = UiState::submit_stats_calibration;
    let key = "stats-calibrate-btn";
    let controls = inline_row(8.0);
    let cal_controls = if resolved.source_state == UsageSourceState::ProviderData {
        controls
            .key("stats-cal-controls-provider")
            .child(sync(key, "同步机场用量", submit))
    } else {
        let input = themed_text_input(&s.stats_calibrate_edit, mono(12.0, 400.0), p)
            .key("stats-calibrate-in")
            .placeholder("已用 GB", p.ink3)
            .on_edit(|st: &mut UiState| &mut st.stats_calibrate_edit)
            .on_input_change(|st: &mut UiState, _| st.stats_calibrate_error = None)
            .on_submit(|st: &mut UiState, _| st.submit_stats_calibration());
        let show_retry = resolved.can_remote_sync && resolved.sync_error.is_none();
        controls
            .key("stats-cal-controls-local")
            .child(p.number_field(input, 116.0, 9.0, error.map(|_| 2.5)))
            .child(p.button(key, Primary, &icons::CHECK, "手动校准", submit))
            .children(show_retry.then(retry))
    };

    let status = text(cal_status)
        .key("stats-calibrate-status")
        .color(status_color)
        .min_w(0.0)
        .wrap();
    let status_content = if manual {
        inline_row(6.0)
            .child(dot(6.0, p.good))
            .child(status.font(sans(11.5, 500.0)).grow(1.0))
    } else {
        el().child(status.font(sans(11.5, 400.0)).w_full())
    }
    .w(0.0)
    .flexible();

    let cal_block = stack(8.0)
        .key("stats-calibrate-row")
        .section_break(10.0, p)
        .child(split_row(12.0).children([status_content, cal_controls]))
        .children(is_syncing.then(|| shimmer_bar("stats-sync-shimmer", p)));

    let sync_error = resolved.sync_error.as_ref().map(|sync_err| {
        let message = if manual {
            "不影响当前手动校准，后续将按本地代理流量继续累计。"
        } else if resolved.anchor_baseline_bytes.is_some() {
            "已保留上次已知基准并累加本地代理流量，可手动校准或重试同步。"
        } else {
            "当前按本周期本地代理流量估算，可手动输入已用 GB 校准或重试同步。"
        };
        let sync_notice = format!("远端同步失败（{sync_err}）：{message}");
        split_row(10.0)
            .key("stats-sync-err")
            .min_w(0.0)
            .insets(10.0, 7.0)
            .framed(7.0, p.warn_soft, p.warn.alpha(0.35))
            .child(
                styled_text(sync_notice, sans(11.5, 400.0).lh(17.0), p.warn_ink)
                    .w(0.0)
                    .flexible()
                    .wrap(),
            )
            .children(resolved.can_remote_sync.then(retry))
    });
    cal_block
        .children(sync_error)
        .children(inline_error("stats-calibrate-err", error, p))
}

fn inline_error(key: &str, error: Option<&str>, p: &Palette) -> Option<El> {
    error.map(|err| styled_text(err, sans(11.5, 500.0), p.bad_ink).key(key))
}

fn usage_budget(s: &UiState, usage: &ResolvedUsageView, synced: Option<u64>, p: &Palette) -> El {
    use meowoo_model::stats::UsageOutlook::*;
    let normal = |msg: &str, color| (msg.to_owned(), color, false);
    let critical = |msg: &str| (msg.to_owned(), p.bad_ink, true);
    let warning =
        |msg: std::fmt::Arguments<'_>| (format!("按本周期日均用量，{msg}。"), p.warn_ink, true);
    let (mut advice, color, low_balance) = match usage.budget_outlook() {
        None => normal("等待计费周期数据，暂时无法计算日预算。", p.ink2),
        Some(OverQuota) => critical("本周期已超额，建议核对套餐或切换订阅。"),
        Some(Exhausted) => critical("本周期流量已用完，继续使用可能超额。"),
        Some(LastDay) => normal("今天是本周期最后一天，明日重置。", p.ink),
        Some(ResetToday) => normal("今日重置，暂不预测用完时间。", p.ink),
        Some(InsufficientHistory) => normal("用量样本不足，暂不预测用完时间。", p.ink),
        Some(EnoughUntilReset) => normal("按本周期日均用量，预计够用到重置。", p.good_ink),
        Some(LessThanOneDay) => warning(format_args!("余量不足 1 天")),
        Some(JustShortOfReset) => warning(format_args!("可能在重置前用完")),
        Some(RunsOutIn(days)) => warning(format_args!("约 {days} 天用完")),
    };
    if let Some(daily) = usage.daily_budget_label() {
        let days = usage.days_remaining;
        let _ = write!(advice, "余下 {days} 天，平均每天可用约 {daily}。");
    }

    let as_of = s.app.traffic_accounting.as_of_unix;
    let provider_sync = usage.anchor_source == UsageAnchorSource::ProviderSync;
    let synced = synced
        .filter(|&ts| ts > 0)
        .or(usage.anchor_updated_at_unix.filter(|_| provider_sync))
        .filter(|_| as_of > 0);
    let basis = match (usage.sync_error.is_some(), usage.is_manual_calibrated()) {
        (true, true) => "同步失败，按手动校准值和本机新增用量估算",
        (true, false) => "同步失败，暂按本机估算",
        (false, true) => "按手动校准值和本机新增用量估算",
        (false, false) => "按本周期用量在本机估算",
    };
    let mut note = match synced {
        Some(ts) => format!("上次同步 {} · ", format_relative_unix(ts, as_of)),
        None if provider_sync => "同步时间未知 · ".into(),
        None => String::new(),
    };
    let _ = write!(note, "{basis}，未计入其他设备的后续用量。");
    let details = stack(3.0).children([
        styled_text(advice, sans(12.5, 500.0).lh(18.0), color)
            .full_width("stats-usage-budget")
            .wrap(),
        styled_text(note, sans(11.5, 400.0).lh(17.0), p.ink3)
            .full_width("stats-usage-budget-note")
            .wrap(),
    ]);
    let active = s.app.settings.active_subscription_id.as_ref() == Some(&usage.subscription_id);
    details.children((active && low_balance).then(|| {
        p.ghost(
            "stats-low-multiplier",
            "查看低倍率节点",
            true,
            UiState::go_to_low_multiplier_nodes,
        )
    }))
}

fn usage_curve_card(resolved: &ResolvedUsageView, p: &Palette) -> El {
    let curve_card = col().padding(14.0);
    if resolved.elapsed_days == 0 {
        return curve_card
            .child(
                p.note("收到计费周期数据后，将显示累计曲线和期末预测")
                    .key("stats-usage-projection-basis"),
            )
            .in_page_card("stats-usage-curve-card", p);
    }
    let projected = resolved.projected_end_bytes;
    let quota = resolved.quota_bytes.filter(|&q| q > 0);
    let near_limit = quota.is_some_and(|q| projected as f64 / q as f64 >= 0.85);
    let proj_dash_color = match quota {
        Some(q) if projected > q => p.bad,
        _ if near_limit => p.warn,
        _ => p.accent_fill.alpha(0.85),
    };

    let curve = &resolved.curve;
    let elapsed = resolved.elapsed_days;
    let days = resolved.cycle_days;
    let has_anchor_marker = curve.anchor_day_index.is_some();
    let (actual_legend, anchor_legend) = match resolved.anchor_source {
        UsageAnchorSource::ManualCalibration if has_anchor_marker => ("校准后累计", "校准起点"),
        UsageAnchorSource::ProviderSync if has_anchor_marker => ("同步后累计", "同步基准"),
        _ => ("本周期累计", "基准起点"),
    };

    let mut legend = inline_row(12.0);
    if has_anchor_marker {
        let anchor = dot(8.0, p.card_top).border(2.0, p.good);
        legend.push_child(p.legend_item(anchor, anchor_legend));
    }
    let dash = || el().size(4.0, 2.0).radius(1.0).fill(proj_dash_color);
    let limit = || el().size(4.0, 1.5).fill(p.bad.alpha(0.85));
    let actual = el().size(10.0, 2.5).radius(1.25).fill(p.accent_fill);
    legend.extend_children([
        p.legend_item(actual, actual_legend),
        p.legend_item(inline_row(2.0).child(dash()).child(dash()), "期末预测"),
        p.legend_item(inline_row(2.0).child(limit()).child(limit()), "套餐上限"),
    ]);

    let (proj_pill, projection_basis) = if resolved.days_remaining == 0 {
        (
            pill("本周期最后一天", p.ink2, p.tag_bg, false),
            "今天的新增流量仍计入本周期。".into(),
        )
    } else if !resolved.has_usage_history || elapsed < 2 || resolved.used_bytes == 0 {
        let basis = if resolved.used_bytes == 0 {
            "本周期暂无已用流量，记录至少两天的代理流量后再预测用完时间。"
        } else {
            "还没有两天的本机用量记录。虚线仅按本周期累计值折算，暂不判断能否用到重置。"
        };
        (pill("样本不足", p.ink2, p.tag_bg, false), basis.into())
    } else {
        let mut label = format!("预计期末 {}", format_bytes(projected));
        let (fg, bg) = if resolved.projected_overage_bytes > 0 {
            let over = format_bytes(resolved.projected_overage_bytes);
            let _ = write!(label, " · 超出 {over}");
            (p.bad_ink, p.bad_soft)
        } else if near_limit {
            (p.warn_ink, p.warn_soft)
        } else {
            (p.accent_text, p.accent_soft)
        };
        let avg = format_bytes(resolved.cycle_daily_avg_bytes);
        let mut basis = format!("按本周期日均用量预测（约 {avg}/天 · 第 {elapsed}/{days} 天）");
        if let Some(idx) = curve.anchor_day_index
            && curve.has_pre_anchor_gap()
        {
            let _ = write!(basis, "；{anchor_legend}前缺少可信历史，曲线从 ");
            let day = idx + 1;
            let _ = match &curve.anchor_date_label {
                Some(date) => write!(basis, "{date}（第 {day} 天）"),
                None => write!(basis, "第 {day} 天"),
            };
            basis.push_str(" 开始绘制");
        }
        (pill(label, fg, bg, true), basis)
    };

    let today_frac = if days > 1 {
        (f32::from(elapsed - 1) / f32::from(days - 1)).min(1.0)
    } else {
        0.0
    };
    let today_label = match curve.today_date_label.as_ref() {
        "" => format!("今天 · 第 {elapsed} 天"),
        date => format!("今天 {date} · 第 {elapsed} 天"),
    };
    // Center the label in the span symmetric about today. Only the spacer shrinks at the edges.
    let spacer = el().w_frac((2.0 * today_frac - 1.0).abs()).shrink();
    let label = row().grow(1.0).justify_center().child(
        styled_text(today_label, mono(10.5, 500.0), p.accent_text).key("stats-curve-today-label"),
    );
    let axis = |key: &str| row().full_width(key).pr(54.0).items_center();
    let today_axis = axis("stats-curve-today-axis").children(if today_frac <= 0.5 {
        [label, spacer]
    } else {
        [spacer, label]
    });
    let start = match curve.cycle_start_label.as_ref() {
        "" => "第 1 天".into(),
        date => format!("{date} · 第 1 天"),
    };
    let end = match curve.cycle_end_label.as_ref() {
        "" => format!("第 {days} 天 · 期末"),
        date => format!("下次重置 {date} · {}", resolved.reset_offset),
    };

    curve_card
        .gap(8.0)
        .children([
            split_row(10.0).children([
                inline_row(12.0)
                    .child(p.section_title("周期累计与期末预测"))
                    .child(legend),
                el().key("stats-usage-projection-badge").child(proj_pill),
            ]),
            styled_text(projection_basis, sans(11.0, 400.0).lh(16.0), p.ink3)
                .key("stats-usage-projection-basis")
                .paragraph(),
            usage_projection_chart(curve, days, projected, resolved.quota_bytes, p),
            stack(2.0).children([
                today_axis,
                axis("stats-curve-range-axis").justify_between().children(
                    [start, end].map(|label| styled_text(label, mono(10.5, 400.0), p.ink3)),
                ),
            ]),
        ])
        .in_page_card("stats-usage-curve-card", p)
}

fn usage_node_section(resolved: &ResolvedUsageView, p: &Palette) -> El {
    let (title, note, empty) = match resolved.node_breakdown_scope {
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
        el().w_full().py(14.0).center().child(p.hint(empty))
    } else {
        let rows = resolved.node_breakdown.iter().enumerate().map(|(idx, nr)| {
            let rate = format!("{} · {}", nr.multiplier, nr.source.label());
            let raw = format!("原始 {}", format_bytes(nr.raw_bytes));
            let billed = format!("计费 {}", format_bytes(nr.weighted_bytes));
            let (m_fg, m_bg) = match nr.source {
                MultiplierSource::ManualOverride => (p.info_ink, p.info_soft),
                MultiplierSource::AutoParsed if nr.multiplier.milli() > 1_000 => {
                    (p.warn_ink, p.warn_soft)
                }
                MultiplierSource::AutoParsed => (p.good_ink, p.good_soft),
                MultiplierSource::Default | MultiplierSource::Disabled => (p.ink2, p.tag_bg),
            };
            divided_row(idx, 10.0, p)
                .key(format!("stats-node-mult-row-{idx}"))
                .py(8.0)
                .children([
                    p.emphasis(nr.node_name.as_ref()).flexible().truncate(),
                    pill(rate, m_fg, m_bg, true),
                    styled_text(raw, mono(11.5, 400.0), p.ink3).w(116.0),
                    p.mono_value(billed).w(116.0),
                ])
        });
        col().w_full().children(rows)
    };

    stack(6.0).key("stats-usage-node-section").children([
        split_row(8.0).children([
            styled_text(title, sans(11.5, 500.0), p.ink2).key("stats-node-scope-title"),
            p.caption(note)
                .key("stats-node-scope-note")
                .truncate_to_fit(),
        ]),
        node_list_el,
    ])
}

fn usage_breakdown_card(s: &UiState, resolved: &ResolvedUsageView, p: &Palette) -> El {
    let auto = resolved.auto_parse_multiplier;
    let mult_badge = if auto {
        p.success_badge("自动倍率：已开启")
    } else {
        pill("自动倍率：已关闭", p.ink2, p.tag_bg, false)
    };

    let panel = |base: El, x, y| base.insets(x, y).framed(8.0, p.field_bg, p.line);
    let metric_cell = |(key, label): (&str, &str), bytes, hint: &str| {
        let value = format_bytes(bytes);
        panel(flex_col(3.0).key(key), 12.0, 10.0).children([
            p.caption(label),
            p.metric(value).truncate_to_fit(),
            p.fine_print(hint).truncate_to_fit(),
        ])
    };

    let cycle_metrics = || {
        let anchored = resolved.anchor_baseline_bytes.is_some();
        let (key, raw, weighted) = if anchored {
            (
                "stats-usage-local-cycle-ref",
                ("stats-ref-cycle-raw", "本周期本地原始代理流量"),
                ("stats-ref-cycle-weighted", "本周期本地倍率加权流量"),
            )
        } else {
            (
                "stats-usage-core-metrics",
                ("stats-metric-cycle-raw", "本周期原始代理流量"),
                ("stats-metric-cycle-weighted", "本周期计费流量"),
            )
        };
        let hint = match (anchored, auto) {
            (true, true) => "本周期本地按节点倍率折算，不与基准叠加",
            (true, false) => "本周期本地 1x 代理流量，不与基准叠加",
            (false, true) => "已按节点倍率折算 · 即当前已用",
            (false, false) => "未启用倍率折算 (1x) · 即当前已用",
        };
        let raw_hint = "本周期实测代理上行 + 下行（不含直连）";
        row_strip(10.0).key(key).children([
            metric_cell(raw, resolved.raw_proxy_bytes, raw_hint),
            metric_cell(weighted, resolved.weighted_proxy_bytes, hint),
        ])
    };
    let (formula_subtitle, core_metrics, secondary_section) =
        if let Some(base) = resolved.anchor_baseline_bytes {
            let delta_hint = if auto {
                "已按节点倍率折算"
            } else {
                "按 1x 代理流量累计"
            };
            let is_manual = resolved.anchor_source == UsageAnchorSource::ManualCalibration;
            let (base_title, delta_title, formula) = if is_manual {
                (
                    "校准基准",
                    "校准后新增",
                    "当前已用 = 校准基准 + 校准后本地新增（不含校准前历史与直连）",
                )
            } else {
                (
                    "机场基准",
                    "同步后新增",
                    "当前已用 = 机场基准 + 同步后新增（不含直连）",
                )
            };
            let base_hint = match (is_manual, &resolved.anchor_updated_label) {
                (true, Some(t)) => format!("手动校准 · {t}"),
                (false, Some(t)) => format!("机场同步 · {t}"),
                (true, None) => "手动校准基准".into(),
                (false, None) => "机场订阅快照".into(),
            };
            let delta = ("stats-metric-post-delta", delta_title);
            let used = ("stats-metric-current-used", "当前已用");
            let strip = row_strip(10.0).key("stats-usage-core-metrics").children([
                metric_cell(("stats-metric-baseline", base_title), base, &base_hint),
                metric_cell(delta, resolved.post_anchor_delta_bytes, delta_hint),
                metric_cell(used, resolved.used_bytes, "基准 + 新增"),
            ]);
            let expanded = s.stats_usage_details_expanded;
            let action = if expanded { "收起" } else { "展开" };
            let toggle = panel(split_row(8.0).key("stats-usage-details-toggle"), 10.0, 8.0)
                .hover(p.nav_hover)
                .cursor(Cursor::Pointer)
                .on_press(|st: &mut UiState| {
                    st.stats_usage_details_expanded = !st.stats_usage_details_expanded;
                })
                .children([
                    inline_row(6.0).min_w(0.0).children([
                        icon(crate::widgets::disclosure_icon(expanded), 12.0).color(p.ink3),
                        styled_text("本周期本地记录与节点明细", sans(11.5, 500.0), p.ink2),
                        p.caption("仅供参考，不重复计入基准").truncate_to_fit(),
                    ]),
                    styled_text(action, sans(11.0, 500.0), p.ink3),
                ]);

            let details = stack(10.0).child(toggle).children(expanded.then(|| {
                stack(12.0)
                    .key("stats-usage-details-panel")
                    .pt(2.0)
                    .child(cycle_metrics())
                    .child(usage_node_section(resolved, p))
            }));
            (formula, strip, details)
        } else {
            let nodes = col()
                .w_full()
                .section_break(4.0, p)
                .child(usage_node_section(resolved, p));
            (
                "当前已用 = 本周期代理流量 × 节点倍率（不含直连）",
                cycle_metrics(),
                nodes,
            )
        };
    col()
        .padding(14.0)
        .gap(10.0)
        .children([
            split_row(10.0).children([
                inline_row(8.0).min_w(0.0).children([
                    p.section_title("用量明细"),
                    p.caption(formula_subtitle)
                        .key("stats-breakdown-formula")
                        .truncate_to_fit(),
                ]),
                el().key("stats-mult-mode-badge").child(mult_badge),
            ]),
            core_metrics,
            secondary_section,
        ])
        .in_page_card("stats-usage-breakdown-card", p)
}

/// Usage estimation settings modal overlay rendered at the root shell level (clear of traffic lights).
pub fn usage_config_modal(s: &UiState, p: &Palette) -> El {
    let settings = &s.app.settings;
    let target_sub = s
        .stats_modal_target_sub_id
        .as_deref()
        .and_then(|id| s.subscription(id))
        .or_else(|| s.app.stats_target_subscription());
    let target_name = target_sub
        .map(|sub| settings.subscription_label(sub))
        .unwrap_or_else(|| "默认配置".into());
    let scope = meowoo_model::AppSettings::rule_scope_key(target_sub.map(|sub| sub.id.as_str()));
    let has_saved_quota = settings
        .usage_estimate(scope)
        .is_some_and(|cfg| cfg.quota_bytes.is_some());
    let quota = s.stats_modal_quota_edit.text.trim();
    let quota_presets =
        inline_row(6.0).children(["100", "200", "500", "1000"].into_iter().map(|gb| {
            let key = format!("stats-quota-preset-{gb}");
            chip(key, &format!("{gb} GB"), None, quota == gb, p, move |st| {
                st.stats_modal_quota_edit.replace_text(gb);
                st.stats_modal_error = None;
            })
        }));
    let input = |edit: &TextEdit,
                 key: &str,
                 placeholder: &str,
                 access: fn(&mut UiState) -> &mut TextEdit| {
        themed_text_input(edit, mono(12.5, 400.0), p)
            .key(key)
            .single_line()
            .flexible()
            .placeholder(placeholder, p.ink3)
            .on_edit(access)
            .on_input_change(|st: &mut UiState, _| st.stats_modal_error = None)
            .on_submit(|st: &mut UiState, _| st.save_stats_usage_modal())
    };
    let field = |gap| p.input_frame(inline_row(gap), None).h(32.0).px(10.0);
    let description =
        |title: &str, subtitle: El| flex_col(2.0).child(p.label(title)).child(subtitle);
    let toggle = |title: &str, subtitle: &str, key: &str, on: bool, action: fn(&mut UiState)| {
        split_row(12.0)
            .child(description(title, p.caption(subtitle).wrap().min_w(0.0)))
            .child(switch_control(key, on, false, p, action))
    };
    let alert_options = if s.stats_modal_alerts_enabled {
        let thresholds = USAGE_ALERT_THRESHOLDS.into_iter().map(|t| {
            let key = format!("stats-thresh-{t}");
            let active = s.stats_modal_thresholds.contains(&t);
            chip(key, &format!("{t}%"), None, active, p, move |st| {
                st.toggle_stats_modal_threshold(t)
            })
        });
        let notifications = switch_control(
            "stats-modal-system-notifications",
            s.stats_modal_system_notifications,
            false,
            p,
            |st| st.stats_modal_system_notifications = !st.stats_modal_system_notifications,
        );
        stack(10.0).children([
            split_row(0.0).children([p.hint("触发阈值"), inline_row(6.0).children(thresholds)]),
            split_row(0.0).children([
                col().gap(2.0).children([
                    p.label("关窗后发送系统通知"),
                    p.caption("仅显示触发的百分比，需允许 macOS 通知"),
                ]),
                notifications,
            ]),
        ])
    } else {
        el()
    };
    let body = col()
        .key("stats-usage-modal")
        .w(460.0)
        .padding(18.0)
        .gap(14.0)
        .rounded(R_MD)
        .backdrop_blur(12.0)
        .fill((if p.dark { p.pop } else { p.card_top }).alpha(0.94))
        .border(1.0, p.line2)
        .shadow(14.0, 36.0, p.shadow_color(if p.dark { 0.60 } else { 0.22 }))
        .transition(overlay_transition(Transition::scale(0.96)))
        .on_press(|_: &mut UiState| {})
        .children([
            split_row(8.0).children([
                inline_row(8.0)
                    .child(styled_text("用量预估设置", sans(14.5, 600.0), p.ink))
                    .child(p.detail(target_name).max_w(230.0).truncate()),
                p.icon_button("stats-modal-close", "关闭弹窗", 24.0)
                    .on_press(UiState::close_stats_usage_modal)
                    .child(icon(&icons::CLOSE, 13.0).color(p.ink2)),
            ]),
            stack(6.0).children([
                p.label("套餐总额 (GB)"),
                field(8.0).w_full().children([
                    input(
                        &s.stats_modal_quota_edit,
                        "stats-modal-quota-in",
                        "例如 200",
                        |st| &mut st.stats_modal_quota_edit,
                    ),
                    styled_text("GB", mono(11.5, 500.0), p.ink3),
                ]),
                quota_presets,
            ]),
            split_row(12.0).children([
                description(
                    "每月重置日",
                    p.caption("按自然月计算周期（1–31，超出当月天数时取月末）")
                        .truncate_to_fit(),
                ),
                field(6.0).w(88.0).children([
                    input(
                        &s.stats_modal_reset_edit,
                        "stats-modal-reset-in",
                        "1",
                        |st| &mut st.stats_modal_reset_edit,
                    ),
                    p.hint("日"),
                ]),
            ]),
            split_row(10.0).children([
                description(
                    "服务商重置时区",
                    p.caption("固定 UTC 偏移，如 +08:00，按该时区零点重置"),
                ),
                field(6.0).w(126.0).children([
                    p.hint("UTC"),
                    input(
                        &s.stats_modal_zone_edit,
                        "stats-modal-zone-in",
                        "+00:00",
                        |st| &mut st.stats_modal_zone_edit,
                    ),
                ]),
            ]),
            toggle(
                "自动解析节点倍率",
                "自动识别 0.5x / 1.5x / 2倍 等标记（配置已预留单节点覆写扩展）",
                "stats-modal-auto-mult",
                s.stats_modal_auto_mult,
                |st| st.stats_modal_auto_mult = !st.stats_modal_auto_mult,
            )
            .section_break(10.0, p),
            col().w_full().section_break(10.0, p).gap(8.0).children([
                toggle(
                    "用量阈值提醒",
                    "每个计费周期内，每条提醒线只提醒一次",
                    "stats-modal-alerts",
                    s.stats_modal_alerts_enabled,
                    |st| st.stats_modal_alerts_enabled = !st.stats_modal_alerts_enabled,
                ),
                alert_options,
            ]),
        ]);

    let body = body.children(inline_error(
        "stats-modal-error",
        s.stats_modal_error.as_deref(),
        p,
    ));
    let clear = if has_saved_quota {
        p.danger(
            "stats-modal-clear",
            "清除配置",
            UiState::clear_stats_usage_config,
        )
    } else {
        el()
    };
    let save = if s.saving_usage() {
        "保存中…"
    } else {
        "保存设置"
    };
    let actions = inline_row(8.0).children([
        p.tonal(
            "stats-modal-cancel",
            "取消",
            UiState::close_stats_usage_modal,
        ),
        p.primary("stats-modal-save", save, UiState::save_stats_usage_modal),
    ]);
    let footer = split_row(8.0)
        .section_break(8.0, p)
        .children([clear, actions]);

    el().key("stats-modal-scrim")
        .pin(Some(0.0), Some(46.0), Some(0.0), Some(0.0))
        .fill(p.shadow_color(if p.dark { 0.48 } else { 0.20 }))
        .on_press(UiState::close_stats_usage_modal)
        .center()
        .child(body.child(footer))
}
