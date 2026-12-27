//! Rules page: rule-provider cards + policy filter chips + add rule bar + ordered rule table
//! with hit counters, enable/disable toggle, and reorder controls.

use std::collections::BTreeSet;
use std::time::{SystemTime, UNIX_EPOCH};

use meowoo_model::format::{format_count, format_relative_time, format_updated_at};
use meowoo_model::{OutboundMode, RuleEntry, UiCommand, rule_overlay::first_fallback};
use rune::{Cursor, El, ScrollSpec, Transition, col, el, icon, row, text};

use crate::icons;
use crate::state::{PendingRule, UiState, next_request_id};
use crate::theme::{LIST_FADE_BOTTOM, LIST_FADE_TOP, Palette, mono, motion, sans};
use crate::widgets::{
    TableEmptyReason, button_ghost, button_primary, button_tonal, card, chip,
    contains_ascii_case_insensitive, progress_bar, quoted_search_filter, search_box,
    switch_control, table_empty_state, tag, themed_text_input,
};

fn provider_grid_cols(count: usize, narrow: bool) -> usize {
    let max_cols = if narrow { 3 } else { 4 };
    if count == 4 && narrow {
        2
    } else {
        count.clamp(1, max_cols)
    }
}

pub fn view(s: &UiState, p: &Palette, content_w: f32) -> El {
    let narrow = content_w < 840.0;
    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let providers: Vec<_> = s.app.rule_providers.providers.values().collect();
    let provider_cards: Vec<El> = providers
        .iter()
        .map(|prov| {
            let prov_name = prov.name.clone();
            let refresh_label = format!("刷新规则集 {}", prov.name);
            card(p)
                .key(format!("rp-card-{}", prov.name))
                .grow(1.0)
                .min_w(0.0)
                .px(14.0)
                .py(10.0)
                .gap(6.0)
                .child(
                    row()
                        .w_full()
                        .items_center()
                        .gap(8.0)
                        .child(
                            text(&prov.name)
                                .font(mono(12.0, 500.0))
                                .color(p.ink)
                                .truncate(),
                        )
                        .child(tag(&prov.behavior, p))
                        .child(el().grow(1.0))
                        .child(
                            el().key(format!("rp-ref-{}", prov.name))
                                .role("button")
                                .label(refresh_label)
                                .size(24.0, 24.0)
                                .radius(6.0)
                                .hover(p.nav_hover)
                                .cursor(Cursor::Pointer)
                                .center()
                                .on_press(move |st: &mut UiState| {
                                    st.dispatch(UiCommand::RefreshRuleProvider(prov_name.clone()));
                                })
                                .child(icon(&icons::REFRESH, 13.0).color(p.ink2)),
                        ),
                )
                .child(
                    row()
                        .w_full()
                        .items_end()
                        .justify_between()
                        .gap(8.0)
                        .child(
                            row()
                                .items_end()
                                .gap(5.0)
                                .child(
                                    text(format_count(prov.rule_count as u64))
                                        .font(mono(18.0, 500.0))
                                        .color(p.ink),
                                )
                                .child(text("条").font(sans(11.0, 400.0)).color(p.ink3).pb(2.0)),
                        )
                        .child(
                            text(format_updated_at(&prov.updated_at, now_unix))
                                .font(sans(11.0, 400.0))
                                .color(p.ink3)
                                .truncate()
                                .min_w(0.0)
                                .pb(2.0),
                        ),
                )
                .into_el()
        })
        .collect();

    let mut page = col()
        .w_full()
        .h_full()
        .min_h(0.0)
        .gap(if narrow { 10.0 } else { 16.0 });
    if !provider_cards.is_empty() {
        let provider_count = provider_cards.len();
        let cols = provider_grid_cols(provider_count, narrow);
        let mut grid_rows = Vec::new();
        let mut iter = provider_cards.into_iter();
        loop {
            let chunk: Vec<El> = iter.by_ref().take(cols).collect();
            if chunk.is_empty() {
                break;
            }
            let missing = cols - chunk.len();
            let mut r = row().w_full().gap(10.0).children(chunk);
            for _ in 0..missing {
                r = r.child(el().grow(1.0).min_w(0.0));
            }
            grid_rows.push(r);
        }
        let mut providers_grid = col()
            .key("rp-cards-grid")
            .w_full()
            .gap(10.0)
            .children(grid_rows);
        if provider_count > cols * 2 {
            providers_grid = providers_grid.max_h(166.0).scroll(ScrollSpec {
                stick_bottom: false,
            });
        }
        page = page.child(
            col()
                .w_full()
                .gap(10.0)
                .child(
                    row()
                        .w_full()
                        .items_center()
                        .px(4.0)
                        .gap(8.0)
                        .child(text("规则集").font(sans(12.0, 500.0)).color(p.ink2))
                        .child(
                            text(format!("· {provider_count} 个，每 24 小时更新"))
                                .font(sans(12.0, 400.0))
                                .color(p.ink3),
                        )
                        .child(el().grow(1.0))
                        .child(button_ghost(
                            "rp-refresh-all",
                            Some(&icons::REFRESH),
                            "全部更新",
                            false,
                            false,
                            p,
                            |st| {
                                st.dispatch(UiCommand::RefreshAllRuleProviders);
                            },
                        )),
                )
                .child(providers_grid),
        );
    }

    let trimmed_search = s.app.rule_search.trim();
    let compact_type_query = trimmed_search
        .contains('-')
        .then(|| trimmed_search.replace('-', ""))
        .filter(|query| !query.is_empty());
    let mut filter_parts = Vec::new();
    if let Some(pol) = &s.app.rule_policy_filter {
        filter_parts.push(pol.clone());
    }
    if !trimmed_search.is_empty() {
        filter_parts.push(quoted_search_filter(trimmed_search));
    }
    let is_filtered = !filter_parts.is_empty();

    let max_hits = s
        .app
        .rules
        .rules
        .iter()
        .map(|r| r.extra.hit_count)
        .max()
        .unwrap_or(1)
        .max(1);
    let total_rules = s.app.rules.rules.len();

    let filtered: Vec<&RuleEntry> = s
        .app
        .rules
        .rules
        .iter()
        .filter(|r| {
            let pol_ok = s
                .app
                .rule_policy_filter
                .as_deref()
                .is_none_or(|f| r.proxy == f);
            let q_ok = if let Some(id) = trimmed_search
                .strip_prefix('#')
                .and_then(|n| n.parse::<usize>().ok())
            {
                id == r.index + 1
            } else {
                trimmed_search.is_empty()
                    || contains_ascii_case_insensitive(&r.rule_type, trimmed_search)
                    || compact_type_query
                        .as_deref()
                        .is_some_and(|query| contains_ascii_case_insensitive(&r.rule_type, query))
                    || contains_ascii_case_insensitive(&r.payload, trimmed_search)
                    || contains_ascii_case_insensitive(&r.proxy, trimmed_search)
            };
            pol_ok && q_ok
        })
        .collect();
    let filtered_count = filtered.len();

    let mut policies: BTreeSet<&str> = BTreeSet::new();
    for r in &s.app.rules.rules {
        if !r.proxy.is_empty() {
            policies.insert(r.proxy.as_str());
        }
    }
    let mut chips = vec![chip(
        "rule-chip-all",
        "全部",
        Some(total_rules),
        s.app.rule_policy_filter.is_none(),
        p,
        |st| st.app.rule_policy_filter = None,
    )];
    for pol in policies.into_iter().take(7) {
        let active = s.app.rule_policy_filter.as_deref() == Some(pol);
        let pol_c = pol.to_string();
        chips.push(chip(
            format!("rule-chip-{pol}"),
            pol,
            None,
            active,
            p,
            move |st| st.app.rule_policy_filter = Some(pol_c.clone()),
        ));
    }

    let mut chips_row = row()
        .grow(1.0)
        .min_w(0.0)
        .flex_wrap()
        .items_center()
        .gap(6.0)
        .children(chips);
    if is_filtered && total_rules > 0 {
        chips_row = chips_row.child(
            row()
                .key("rule-count-summary")
                .pl(4.0)
                .items_center()
                .gap(4.0)
                .child(text("匹配").font(sans(11.0, 400.0)).color(p.ink3))
                .child(
                    text(format!("{filtered_count} / {total_rules}"))
                        .key("rule-filtered-count")
                        .font(mono(11.0, 500.0))
                        .color(if filtered_count == 0 {
                            p.ink3
                        } else {
                            p.accent_text
                        }),
                ),
        );
    }

    let tools = row()
        .w_full()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(10.0)
        .child(chips_row)
        .child(
            row()
                .items_center()
                .gap(8.0)
                .child(search_box(
                    "rule-search",
                    &s.rule_search_edit,
                    "搜索规则内容",
                    if narrow { 176.0 } else { 210.0 },
                    p,
                    |st| &mut st.rule_search_edit,
                    |st, _| st.app.rule_search = st.rule_search_edit.text.clone(),
                ))
                .child(button_primary(
                    "rule-add-open",
                    Some(&icons::PLUS),
                    "添加规则",
                    p,
                    |st| st.app.add_rule_open = !st.app.add_rule_open,
                )),
        );

    page = page.child(tools);

    let fallback = first_fallback(&s.app.rules.rules);
    if s.app.add_rule_open {
        let position = fallback.map_or_else(
            || format!("末尾第 {} 条", total_rules + 1),
            |i| format!("第 {} 条 · 兜底规则之前", i + 1),
        );
        let mode = if s.app.mode == OutboundMode::Rule {
            "仅影响新连接"
        } else {
            "切回规则模式后生效"
        };
        let scope = if s.app.active_subscription().is_some() {
            "当前订阅"
        } else {
            "默认配置"
        };
        let duplicate = fallback.is_some()
            && s.add_rule_edit
                .text
                .split_once(',')
                .is_some_and(|(kind, _)| meowoo_model::rule_overlay::is_fallback(kind));
        let hint = if duplicate {
            "已有启用的兜底规则，请先停用原规则".to_string()
        } else {
            format!("{scope} · {position} · {mode}")
        };
        page = page.child(
            card(p)
                .key("rule-add-form")
                .gap(8.0)
                .child(
                    text(hint)
                        .key("rule-position")
                        .font(sans(12.0, 500.0))
                        .color(if duplicate { p.bad_ink } else { p.ink2 })
                        .wrap(),
                )
                .w_full()
                .px(16.0)
                .py(12.0)
                .child(
                    row()
                        .w_full()
                        .items_center()
                        .gap(10.0)
                        .child(
                            el().grow(1.0)
                                .shrink()
                                .h(34.0)
                                .px(12.0)
                                .radius(8.0)
                                .continuous_corners()
                                .clip_rounded(8.0)
                                .fill(p.field_bg)
                                .border(1.0, p.line2)
                                .focus_within_ring(2.5, 1.0, p.focus_ring_color())
                                .items_center()
                                .child(
                                    themed_text_input(&s.add_rule_edit, mono(12.0, 400.0), p)
                                        .key("add-rule-input")
                                        .single_line()
                                        .w_full()
                                        .min_w(0.0)
                                        .placeholder("DOMAIN-SUFFIX,example.com,节点选择", p.ink3)
                                        .on_edit(|st: &mut UiState| &mut st.add_rule_edit)
                                        .on_submit(|st: &mut UiState, _| submit_new_rule(st)),
                                ),
                        )
                        .child(button_primary(
                            "add-rule-submit",
                            None,
                            "确认添加",
                            p,
                            submit_new_rule,
                        ))
                        .child(button_tonal("add-rule-cancel", None, "取消", p, |st| {
                            st.add_rule_edit.clear();
                            st.app.add_rule_open = false;
                        })),
                )
                .into_el()
                .transition(
                    Transition::offset(0.0, -8.0)
                        .combined(Transition::opacity())
                        .springs(motion::OVERLAY_SPRINGS),
                ),
        );
    }

    let type_w = if narrow { 98.0 } else { 128.0 };
    let pol_w = if narrow { 94.0 } else { 124.0 };
    let hit_w = if narrow { 92.0 } else { 148.0 };

    let mut header = row()
        .key("rule-table-header")
        .w_full()
        .h(36.0)
        .px(16.0)
        .gap(10.0)
        .items_center()
        .fill(p.card_top)
        .border_sides([0.0, 0.0, 1.0, 0.0], p.line)
        .child(el().w(24.0))
        .child(text("#").font(sans(11.0, 400.0)).color(p.ink3).w(30.0))
        .child(text("类型").font(sans(11.0, 400.0)).color(p.ink3).w(type_w))
        .child(
            text("内容")
                .font(sans(11.0, 400.0))
                .color(p.ink3)
                .grow(1.8)
                .min_w(0.0),
        )
        .child(text("策略").font(sans(11.0, 400.0)).color(p.ink3).w(pol_w))
        .child(text("命中").font(sans(11.0, 400.0)).color(p.ink3).w(hit_w));
    if !narrow {
        header = header.child(
            row()
                .w(80.0)
                .justify_end()
                .child(text("最近").font(sans(11.0, 400.0)).color(p.ink3)),
        );
    }
    header = header.child(el().w(34.0));

    let visible: Vec<&RuleEntry> = filtered.into_iter().take(s.rule_limit).collect();
    let row_count = visible.len();
    let row_ctx = RuleRowCtx {
        revision: s
            .app
            .rules
            .edit_revision(s.app.settings.active_subscription_id.as_deref()),
        saving: s.pending_rule.is_some(),
        fallback,
        max_hits,
        total_rules,
        locked_prefix: s.app.system_hosts_rule_count.min(total_rules),
        now_unix,
        narrow,
        is_filtered,
    };
    let mut rows: Vec<El> = if visible.is_empty() {
        let reason = if total_rules == 0 {
            TableEmptyReason::NoData("暂无规则")
        } else {
            TableEmptyReason::NoMatch {
                total: total_rules,
                item_noun: "规则",
                filter_parts: &filter_parts,
                clear_btn_key: "rule-clear-filter",
            }
        };
        vec![table_empty_state("rule-empty-state", reason, p, |st| {
            st.app.rule_policy_filter = None;
            st.app.rule_search.clear();
            st.rule_search_edit.clear();
        })]
    } else {
        visible
            .into_iter()
            .enumerate()
            .map(|(i, r)| rule_row(r, row_ctx, i + 1 == row_count, p))
            .collect()
    };

    if row_count < filtered_count {
        rows.push(button_tonal(
            "rule-load-more",
            None,
            "加载更多规则",
            p,
            |st| st.rule_limit += 150,
        ));
    }
    let rows_scroll = col()
        .key("rule-list-scroll")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .clip_fade(0.0, LIST_FADE_TOP, 0.0, LIST_FADE_BOTTOM)
        .child(
            col()
                .w_full()
                .pt(LIST_FADE_TOP)
                .pb(LIST_FADE_BOTTOM)
                .children(rows),
        );

    page.child(
        card(p)
            .key("rule-table-card")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .child(header)
            .child(rows_scroll)
            .into_el(),
    )
}

#[derive(Clone, Copy)]
struct RuleRowCtx {
    revision: u64,
    saving: bool,
    fallback: Option<usize>,
    max_hits: u64,
    total_rules: usize,
    locked_prefix: usize,
    now_unix: i64,
    narrow: bool,
    is_filtered: bool,
}

fn submit_new_rule(st: &mut UiState) {
    let trimmed = st.add_rule_edit.text.trim().to_string();
    if st.pending_rule.is_some() {
        st.show_toast(meowoo_model::ToastLevel::Info, "上一条规则正在保存", None);
        return;
    }
    let request_id = next_request_id();
    if !trimmed.is_empty()
        && st.dispatch(UiCommand::AppendRule {
            request_id,
            subscription_id: st.app.settings.active_subscription_id.clone(),
            rule: trimmed.clone(),
        })
    {
        st.pending_rule = Some(PendingRule {
            request_id,
            draft: trimmed,
            subscription_id: st.app.settings.active_subscription_id.clone(),
            submitted_at: std::time::Instant::now(),
        });
        st.add_rule_edit.clear();
        st.app.add_rule_open = false;
    }
}

fn rule_row(r: &RuleEntry, ctx: RuleRowCtx, is_last: bool, p: &Palette) -> El {
    let RuleRowCtx {
        revision,
        saving,
        fallback,
        max_hits,
        total_rules,
        locked_prefix,
        now_unix,
        narrow,
        is_filtered,
    } = ctx;
    let idx = r.index;
    let disabled = r.extra.disabled;
    let is_direct = r.proxy.eq_ignore_ascii_case("DIRECT");
    let is_reject = r.proxy.eq_ignore_ascii_case("REJECT");

    let dot_color = if is_reject {
        p.bad
    } else if is_direct {
        p.ink3
    } else {
        p.accent_fill
    };
    let pol_pill = row()
        .h(22.0)
        .px(8.0)
        .radius(6.0)
        .fill(p.tag_bg)
        .border(1.0, p.line)
        .items_center()
        .gap(6.0)
        .child(el().size(6.0, 6.0).radius(3.0).fill(dot_color))
        .child(
            text(&r.proxy)
                .font(sans(12.0, 400.0))
                .color(if is_reject { p.bad_ink } else { p.ink })
                .truncate(),
        );

    let payload_text = if r.size > 0 {
        format!("{}  {} 条", r.payload, format_count(r.size as u64))
    } else if r.payload.is_empty() {
        "—".into()
    } else {
        r.payload.clone()
    };

    let hit_ratio = r.extra.hit_count as f32 / max_hits as f32;
    let recent_label = if disabled {
        "已停用".into()
    } else {
        format_relative_time(&r.extra.hit_at, now_unix)
    };

    let type_w = if narrow { 98.0 } else { 128.0 };
    let pol_w = if narrow { 94.0 } else { 124.0 };
    let hit_w = if narrow { 92.0 } else { 148.0 };
    let bar_w = if narrow { 36.0 } else { 80.0 };
    let is_locked_hosts_rule = idx < locked_prefix;
    let managed_rules = total_rules.saturating_sub(locked_prefix);
    let is_first_managed = idx == locked_prefix;
    let reorder_glyph = if is_first_managed { "↓" } else { "↑" };

    let reorder_btn = if saving || is_filtered || is_locked_hosts_rule || managed_rules <= 1 {
        el().key(format!("rule-up-{idx}"))
            .w(24.0)
            .center()
            .child(text("·").font(mono(11.0, 400.0)).color(p.ink3.alpha(0.4)))
    } else {
        el().key(format!("rule-up-{idx}"))
            .role("button")
            .label(if is_first_managed {
                "下移规则"
            } else {
                "上移规则"
            })
            .w(24.0)
            .h(24.0)
            .radius(5.0)
            .continuous_corners()
            .group_opacity(0.45, 1.0)
            .hover(p.nav_hover)
            .hover_motion(motion::HOVER_IN, motion::HOVER_OUT)
            .press_scale(0.92)
            .center()
            .cursor(Cursor::Pointer)
            .on_press(move |st: &mut UiState| {
                if !is_first_managed {
                    st.dispatch(UiCommand::ReorderRule {
                        revision,
                        from: idx,
                        to: idx - 1,
                    });
                } else if idx + 1 < total_rules {
                    st.dispatch(UiCommand::ReorderRule {
                        revision,
                        from: idx,
                        to: idx + 1,
                    });
                }
            })
            .child(text(reorder_glyph).font(mono(11.0, 500.0)).color(p.ink3))
    };

    let mut row_el = row()
        .key(format!("rule-{idx}"))
        .w_full()
        .h(44.0)
        .px(16.0)
        .gap(10.0)
        .items_center()
        .hover_group()
        .hover(p.row_hover)
        .hover_motion(motion::HOVER_IN, motion::HOVER_OUT)
        .motion(motion::CONTROL)
        .child(reorder_btn)
        .child(
            text(format!("{:03}", idx + 1))
                .font(mono(11.0, 400.0))
                .color(p.ink3)
                .w(30.0),
        )
        .child(
            text(&r.rule_type)
                .font(mono(11.0, 400.0))
                .color(p.ink2)
                .truncate()
                .w(type_w),
        )
        .child(
            text(payload_text)
                .font(mono(12.0, 400.0))
                .color(p.ink)
                .truncate()
                .grow(1.8)
                .min_w(0.0),
        )
        .child(el().w(pol_w).min_w(0.0).child(pol_pill))
        .child(
            row()
                .w(hit_w)
                .items_center()
                .gap(8.0)
                .child(
                    row()
                        .w(if narrow { 44.0 } else { 52.0 })
                        .justify_end()
                        .child(
                            text(format_count(r.extra.hit_count))
                                .font(mono(11.0, 400.0))
                                .color(p.ink2),
                        ),
                )
                .child(progress_bar(hit_ratio, bar_w, is_direct, p)),
        );
    if !narrow {
        row_el = row_el.child(
            row().w(80.0).min_w(0.0).justify_end().child(
                text(recent_label)
                    .font(sans(11.0, 400.0))
                    .color(p.ink3)
                    .truncate(),
            ),
        );
    }
    row_el = row_el.child(if is_locked_hosts_rule || saving {
        locked_rule_switch(
            format!("rule-sw-{idx}"),
            !disabled,
            if is_locked_hosts_rule {
                "系统 /etc/hosts 规则已锁定"
            } else {
                "正在保存规则"
            },
            p,
        )
    } else {
        switch_control(format!("rule-sw-{idx}"), !disabled, true, p, move |st| {
            st.dispatch(UiCommand::ToggleRule {
                revision,
                index: idx,
                disabled: !disabled,
            });
        })
    });

    if !saving
        && !disabled
        && !is_locked_hosts_rule
        && let Some(to) = fallback.filter(|to| *to < idx && *to >= locked_prefix)
    {
        return col().w_full().child(row_el).child(
            row()
                .w_full()
                .px(16.0)
                .pb(8.0)
                .items_center()
                .gap(12.0)
                .child(
                    text(format!("第 {} 条已兜底，此规则不会执行", to + 1))
                        .font(sans(11.0, 500.0))
                        .color(p.warn_ink),
                )
                .child(button_tonal(
                    format!("rule-before-{idx}"),
                    None,
                    "移到兜底前",
                    p,
                    move |st| {
                        st.dispatch(UiCommand::ReorderRule {
                            revision,
                            from: idx,
                            to,
                        });
                    },
                )),
        );
    }
    if !is_last {
        row_el = row_el.border_sides([0.0, 0.0, 1.0, 0.0], p.line);
    }
    if disabled {
        row_el = row_el.opacity(0.45);
    }
    row_el
}

fn locked_rule_switch(key: String, on: bool, reason: &'static str, p: &Palette) -> El {
    let (w, h, knob) = (26.0, 15.0, 11.0);
    let left = if on { w - knob - 2.0 } else { 2.0 };
    el().key(key)
        .role("switch")
        .label(reason)
        .checked(on)
        .size(w, h)
        .radius(h * 0.5)
        .fill(if on { p.accent_fill } else { p.switch_off })
        .opacity(0.45)
        .child(
            el().key("knob")
                .size(knob, knob)
                .radius(knob * 0.5)
                .fill(if on { p.knob_on } else { p.knob })
                .absolute(left, 2.0)
                .shadow(1.0, 2.0, p.shadow_color(0.28))
                .a11y_hidden(),
        )
}
