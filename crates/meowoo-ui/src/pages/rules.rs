//! Rules page: rule-provider cards + policy filter chips + add rule bar + ordered rule table
//! with hit counters, enable/disable toggle, and reorder controls.

use super::table;
use std::collections::BTreeSet;

use crate::layout::{ElementExt, full_row, inline_row, row_strip, split_row, stack, styled_text};
use meowoo_model::format::{format_count, format_relative_time, format_updated_at};
use meowoo_model::{OutboundMode, RuleEntry, UiCommand, rule_overlay::first_fallback};
use rune::{El, ScrollSpec, col, el, icon, row};

use crate::icons;
use crate::state::{PendingRule, UiState, next_request_id};
use crate::theme::{Palette, mono, motion, sans};
use crate::widgets::ButtonStyle::{Ghost, Primary};
use crate::widgets::{
    SearchField, chip, locked_rule_switch, progress_bar, switch_control, tag, themed_text_input,
};

pub fn view(s: &UiState, p: &Palette, content_w: f32) -> El {
    let narrow = content_w < 840.0;
    let now_unix = crate::state::unix_now() as i64;
    let providers = s.app.rule_providers.providers.values();
    let provider_count = providers.len();
    let provider_cards = providers.map(|prov| {
        let prov_name = prov.name.clone();
        let refresh_label = format!("刷新规则集 {}", prov.name);
        col()
            .insets(14.0, 10.0)
            .gap(6.0)
            .children([
                full_row(8.0).children([
                    p.mono_value(&prov.name).truncate(),
                    tag(&prov.behavior, p),
                    el().grow(1.0),
                    p.icon_button(format!("rp-ref-{}", prov.name), refresh_label, 24.0)
                        .on_press(move |st: &mut UiState| {
                            st.send_action(UiCommand::RefreshRuleProvider(prov_name.clone()))
                        })
                        .child(icon(&icons::REFRESH, 13.0).color(p.ink2)),
                ]),
                row_strip(8.0).items_end().justify_between().children([
                    row().items_end().gap(5.0).children([
                        styled_text(
                            format_count(prov.rule_count as u64),
                            mono(18.0, 500.0),
                            p.ink,
                        ),
                        p.caption("条").pb(2.0),
                    ]),
                    p.caption(format_updated_at(&prov.updated_at, now_unix))
                        .truncate_to_fit()
                        .pb(2.0),
                ]),
            ])
            .in_flex_card(format!("rp-card-{}", prov.name), p)
    });
    let mut page = table::page(if narrow { 10.0 } else { 16.0 });
    if provider_count > 0 {
        let cols = match (narrow, provider_count) {
            (true, 4) => 2,
            (true, n) => n.min(3),
            (false, n) => n.min(4),
        };
        let mut providers_grid = super::card_grid(provider_cards, cols).key("rp-cards-grid");
        if provider_count > cols * 2 {
            providers_grid = providers_grid.max_h(166.0).scroll(ScrollSpec {
                stick_bottom: false,
            });
        }
        page.push_child(stack(10.0).children([
            full_row(8.0).px(4.0).children([
                p.label("规则集"),
                p.note(format!("· {provider_count} 个，每 24 小时更新")),
                el().grow(1.0),
                p.button(
                    "rp-refresh-all",
                    Ghost(false),
                    &icons::REFRESH,
                    "全部更新",
                    |st| st.send_action(UiCommand::RefreshAllRuleProviders),
                ),
            ]),
            providers_grid,
        ]));
    }

    let query = s.rules.search.text.trim();
    let hit = crate::search_for(query);
    let compact_type_query = query
        .contains('-')
        .then(|| query.replace('-', ""))
        .filter(|query| !query.is_empty());
    let compact_hit = compact_type_query.as_deref().map(crate::search_for);
    let rules = &s.app.rules.rules;
    let policy = s.rules.policy.as_deref();
    let index = query
        .strip_prefix('#')
        .and_then(|n| n.parse::<usize>().ok());
    let mut max_hits = 1;
    const POLICY_LIMIT: usize = 7;
    let mut policies = BTreeSet::new();
    let rows = table::Table::Rules.page(rules.iter(), s.rules.limit, query, policy, |r| {
        max_hits = max_hits.max(r.extra.hit_count);
        if !r.proxy.is_empty()
            && (policies.len() < POLICY_LIMIT
                || policies.last().is_some_and(|&last| r.proxy.as_str() < last))
        {
            policies.insert(r.proxy.as_str());
            if policies.len() > POLICY_LIMIT {
                policies.pop_last();
            }
        }
        if policy.is_some_and(|f| r.proxy != f) {
            return false;
        }
        if let Some(id) = index {
            id == r.index + 1
        } else {
            query.is_empty()
                || hit(&r.rule_type)
                || compact_hit
                    .as_ref()
                    .is_some_and(|matches| matches(&r.rule_type))
                || hit(&r.payload)
                || hit(&r.proxy)
        }
    });
    let total_rules = rows.total;
    let mut chips_row = inline_row(6.0).flexible().flex_wrap();
    for choice in std::iter::once(None).chain(policies.into_iter().map(Some)) {
        let key = format!("rule-chip-{}", choice.unwrap_or("all"));
        let count = choice.is_none().then_some(total_rules);
        let selected = choice.map(str::to_owned);
        let label = choice.unwrap_or("全部");
        chips_row.push_child(chip(key, label, count, policy == choice, p, move |st| {
            st.rules.policy = selected.clone()
        }));
    }

    if let Some(count) = rows.count_label(p) {
        chips_row.push_child(
            inline_row(4.0)
                .key("rule-count-summary")
                .pl(4.0)
                .child(p.caption("匹配"))
                .child(count),
        );
    }

    page.push_child(split_row(10.0).flex_wrap().children([
        chips_row,
        inline_row(8.0).children([
            SearchField::RULES.render(
                &s.rules.search,
                "搜索规则内容",
                if narrow { 176.0 } else { 210.0 },
                p,
            ),
            p.button(
                "rule-add-open",
                Primary,
                &icons::PLUS,
                "添加规则",
                |st| st.rules.add_open = !st.rules.add_open,
            ),
        ]),
    ]));

    let fallback = first_fallback(rules);
    if s.rules.add_open {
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
            && s.rules
                .draft
                .text
                .split_once(',')
                .is_some_and(|(kind, _)| meowoo_model::rule_overlay::is_fallback(kind));
        let hint = if duplicate {
            "已有启用的兜底规则，请先停用原规则".to_string()
        } else {
            format!("{scope} · {position} · {mode}")
        };
        let ink = if duplicate { p.bad_ink } else { p.ink2 };
        let position = styled_text(hint, sans(12.0, 500.0), ink)
            .key("rule-position")
            .wrap();
        let form = full_row(10.0).children([
            p.query_field(el(), 34.0, 12.0, 8.0).child(
                themed_text_input(&s.rules.draft, mono(12.0, 400.0), p)
                    .key("add-rule-input")
                    .single_line()
                    .w_full()
                    .min_w(0.0)
                    .placeholder("DOMAIN-SUFFIX,example.com,节点选择", p.ink3)
                    .on_edit(|st: &mut UiState| &mut st.rules.draft)
                    .on_submit(|st: &mut UiState, _| submit_new_rule(st)),
            ),
            p.primary("add-rule-submit", "确认添加", submit_new_rule),
            p.tonal("add-rule-cancel", "取消", |st| {
                st.rules.draft.clear();
                st.rules.add_open = false;
            }),
        ]);
        page.push_child(
            col()
                .gap(8.0)
                .insets(16.0, 12.0)
                .children([position, form])
                .in_page_card("rule-add-form", p)
                .transition(crate::layout::slide_in(-8.0)),
        );
    }
    page.child(rule_table(s, p, rows, narrow, now_unix, fallback, max_hits))
}

fn rule_table(
    s: &UiState,
    p: &Palette,
    rows: table::Rows<'_, &RuleEntry>,
    narrow: bool,
    now_unix: i64,
    fallback: Option<usize>,
    max_hits: u64,
) -> El {
    let (type_w, pol_w, hit_w, bar_w, count_w) = if narrow {
        (98.0, 94.0, 92.0, 36.0, 44.0)
    } else {
        (128.0, 124.0, 148.0, 80.0, 52.0)
    };
    let mut header = table::header("rule-table-header", 10.0, p).children([
        el().w(24.0),
        p.caption("#").w(30.0),
        p.caption("类型").w(type_w),
        p.caption("内容").weighted(1.8),
        p.caption("策略").w(pol_w),
        p.caption("命中").w(hit_w),
    ]);
    if !narrow {
        header.push_child(table::right(80.0, p.caption("最近")));
    }
    header.push_child(el().w(34.0));

    let total_rules = rows.total;
    let locked_prefix = s.app.system_hosts_rule_count.min(total_rules);
    let saving = s.rules.pending.is_some();
    let reorderable = !saving && !rows.active && total_rules - locked_prefix > 1;
    let revision = s
        .app
        .rules
        .edit_revision(s.app.settings.active_subscription_id.as_deref());
    rows.list(p, Some(header), |r, is_last| {
        let idx = r.index;
        let disabled = r.extra.disabled;
        let is_direct = r.proxy.eq_ignore_ascii_case("DIRECT");
        let (dot_color, ink) = if r.proxy.eq_ignore_ascii_case("REJECT") {
            (p.bad, p.bad_ink)
        } else if is_direct {
            (p.ink3, p.ink)
        } else {
            (p.accent_fill, p.ink)
        };
        let pol_pill = inline_row(6.0)
            .h(22.0)
            .px(8.0)
            .framed(6.0, p.tag_bg, p.line)
            .children([
                crate::layout::dot(6.0, dot_color),
                styled_text(&r.proxy, sans(12.0, 400.0), ink).truncate(),
            ]);

        let payload_text = if r.size > 0 {
            format!("{}  {} 条", r.payload, format_count(r.size as u64))
        } else {
            table::or_dash(&r.payload).to_owned()
        };

        let hit_ratio = r.extra.hit_count as f32 / max_hits as f32;
        let locked = idx < locked_prefix;
        let reorder = move |to| {
            move |st: &mut UiState| {
                if to >= total_rules {
                    return;
                }
                st.dispatch(UiCommand::ReorderRule {
                    revision,
                    from: idx,
                    to,
                });
            }
        };
        let key = format!("rule-up-{idx}");
        let reorder_btn = if reorderable && !locked {
            let (glyph, label, to) = if idx == locked_prefix {
                ("↓", "下移规则", idx + 1)
            } else {
                ("↑", "上移规则", idx - 1)
            };
            p.icon_button(key, label, 24.0)
                .rounded(5.0)
                .group_opacity(0.45, 1.0)
                .pressable(0.92)
                .on_press(reorder(to))
                .child(styled_text(glyph, mono(11.0, 500.0), p.ink3))
        } else {
            el().key(key).w(24.0).center().child(styled_text(
                "·",
                mono(11.0, 400.0),
                p.ink3.alpha(0.4),
            ))
        };

        let mut row_el = table::line(44.0, 10.0, is_last, p)
            .key(format!("rule-{idx}"))
            .hover_row(p)
            .motion(motion::CONTROL)
            .children([
                reorder_btn,
                p.mono_caption(format!("{:03}", idx + 1)).w(30.0),
                p.mono_detail(&r.rule_type).truncate().w(type_w),
                styled_text(payload_text, mono(12.0, 400.0), p.ink)
                    .truncate()
                    .weighted(1.8),
                el().w(pol_w).min_w(0.0).child(pol_pill),
                inline_row(8.0).w(hit_w).children([
                    table::right(count_w, p.mono_detail(format_count(r.extra.hit_count))),
                    progress_bar(hit_ratio, bar_w, is_direct, p),
                ]),
            ]);
        if !narrow {
            let recent_label = if disabled {
                "已停用".into()
            } else {
                format_relative_time(&r.extra.hit_at, now_unix)
            };
            row_el.push_child(table::right(80.0, p.caption(recent_label).truncate()).min_w(0.0));
        }
        row_el.push_child(if locked || saving {
            locked_rule_switch(
                format!("rule-sw-{idx}"),
                !disabled,
                if locked {
                    "系统 /etc/hosts 规则已锁定"
                } else {
                    "正在保存规则"
                },
                p,
            )
        } else {
            switch_control(format!("rule-sw-{idx}"), !disabled, true, p, move |st| {
                st.send_action(UiCommand::ToggleRule {
                    revision,
                    index: idx,
                    disabled: !disabled,
                })
            })
        });

        if !saving
            && !disabled
            && !locked
            && let Some(to) = fallback.filter(|to| *to < idx && *to >= locked_prefix)
        {
            return col().w_full().children([
                row_el,
                full_row(12.0).px(16.0).pb(8.0).children([
                    styled_text(
                        format!("第 {} 条已兜底，此规则不会执行", to + 1),
                        sans(11.0, 500.0),
                        p.warn_ink,
                    ),
                    p.tonal(format!("rule-before-{idx}"), "移到兜底前", reorder(to)),
                ]),
            ]);
        }
        if disabled {
            row_el = row_el.opacity(0.45);
        }
        row_el
    })
}

fn submit_new_rule(st: &mut UiState) {
    if st.rules.pending.is_some() {
        st.inform("上一条规则正在保存");
        return;
    }
    let trimmed = st.rules.draft.text.trim().to_owned();
    let request_id = next_request_id();
    if !trimmed.is_empty()
        && st.dispatch(UiCommand::AppendRule {
            request_id,
            subscription_id: st.app.settings.active_subscription_id.clone(),
            rule: trimmed.clone(),
        })
    {
        st.rules.pending = Some(PendingRule {
            request_id,
            draft: trimmed,
            subscription_id: st.app.settings.active_subscription_id.clone(),
            submitted_at: std::time::Instant::now(),
        });
        st.rules.draft.clear();
        st.rules.add_open = false;
    }
}
