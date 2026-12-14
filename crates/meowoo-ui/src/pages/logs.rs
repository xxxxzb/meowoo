//! Logs page: level filter + search + pause + open log folder + newest-first monospace stream.

use meowoo_model::{LogLevel, UiCommand};
use rune::{El, GrowthSpec, ScrollSpec, Transition, col, edge, el, row, text};

use crate::icons;
use crate::state::UiState;
use crate::theme::{LIST_FADE_BOTTOM, LIST_FADE_TOP, Palette, mono, motion, sans};
use crate::widgets::{
    TableEmptyReason, button_ghost, button_tonal, card, quoted_search_filter, search_box,
    seg_container, seg_item, table_empty_state,
};

pub fn view(s: &UiState, p: &Palette) -> El {
    let lv = s.app.log_level_filter;
    let total_logs = s.app.logs.len();
    let trimmed_search = s.app.log_search.trim();
    let q = trimmed_search.to_ascii_lowercase();
    let mut filter_parts = Vec::new();
    if let Some(level) = lv {
        filter_parts.push(level.label().into());
    }
    if !trimmed_search.is_empty() {
        filter_parts.push(quoted_search_filter(trimmed_search));
    }
    let is_filtered = !filter_parts.is_empty();

    let level_seg = seg_container(
        "logs:level-seg",
        p,
        vec![
            seg_item("lv-all", "全部", lv.is_none(), p, |st| {
                st.app.log_level_filter = None;
            }),
            seg_item("lv-dbg", "调试", lv == Some(LogLevel::Debug), p, |st| {
                st.app.log_level_filter = Some(LogLevel::Debug);
            }),
            seg_item("lv-inf", "信息", lv == Some(LogLevel::Info), p, |st| {
                st.app.log_level_filter = Some(LogLevel::Info);
            }),
            seg_item("lv-wrn", "警告", lv == Some(LogLevel::Warning), p, |st| {
                st.app.log_level_filter = Some(LogLevel::Warning);
            }),
            seg_item("lv-err", "错误", lv == Some(LogLevel::Error), p, |st| {
                st.app.log_level_filter = Some(LogLevel::Error);
            }),
        ],
    );

    let filtered: Vec<_> = s
        .app
        .logs
        .iter()
        .filter(|entry| {
            let lv_ok = lv.is_none_or(|min| entry.level >= min);
            let q_ok = q.is_empty()
                || entry.message.to_ascii_lowercase().contains(&q)
                || entry.module.to_ascii_lowercase().contains(&q);
            lv_ok && q_ok
        })
        .collect();
    let filtered_count = filtered.len();

    let count_label = if is_filtered && total_logs > 0 {
        format!("匹配 {filtered_count} / {total_logs} 条 · 最新在上")
    } else {
        format!("显示 {total_logs} 条 · 最新在上")
    };

    let tools = row()
        .w_full()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(10.0)
        .child(
            row()
                .flex_wrap()
                .items_center()
                .gap(12.0)
                .child(level_seg)
                .child(
                    text(count_label)
                        .key("log-count-summary")
                        .font(sans(11.0, 400.0))
                        .color(p.ink3),
                ),
        )
        .child(
            row()
                .items_center()
                .gap(8.0)
                .child(search_box(
                    "log-search",
                    &s.log_search_edit,
                    "搜索日志",
                    196.0,
                    p,
                    |st| &mut st.log_search_edit,
                    |st, _| st.app.log_search = st.log_search_edit.text.clone(),
                ))
                .child(button_tonal(
                    "log-pause",
                    Some(if s.app.log_paused {
                        &icons::PLAY
                    } else {
                        &icons::PAUSE
                    }),
                    if s.app.log_paused { "继续" } else { "暂停" },
                    p,
                    |st| st.app.log_paused = !st.app.log_paused,
                ))
                .child(button_ghost(
                    "log-open-folder",
                    None,
                    "打开日志文件夹",
                    false,
                    false,
                    p,
                    |st| {
                        st.dispatch(UiCommand::OpenLogFolder);
                    },
                )),
        );

    let visible: Vec<_> = filtered.into_iter().take(150).collect();
    let row_count = visible.len();
    let has_rows = !visible.is_empty();
    let rows: Vec<El> = if !has_rows {
        let reason = if total_logs == 0 {
            TableEmptyReason::NoData("暂无日志输出")
        } else {
            TableEmptyReason::NoMatch {
                total: total_logs,
                item_noun: "日志",
                filter_parts: &filter_parts,
                clear_btn_key: "log-clear-filter",
            }
        };
        vec![table_empty_state("log-empty-state", reason, p, |st| {
            st.app.log_level_filter = None;
            st.app.log_search.clear();
            st.log_search_edit.clear();
        })]
    } else {
        visible
            .into_iter()
            .enumerate()
            .map(|(idx, entry)| {
                let (fg, bg) = match entry.level {
                    LogLevel::Debug => (p.ink3, p.tag_bg),
                    LogLevel::Info => (p.info_ink, p.info_soft),
                    LogLevel::Warning => (p.warn_ink, p.warn_soft),
                    LogLevel::Error => (p.bad_ink, p.bad_soft),
                    LogLevel::Silent => (p.ink3, p.tag_bg),
                };
                let mut r = row()
                    .key(format!("log-{}", entry.id))
                    .w_full()
                    .h(34.0)
                    .px(16.0)
                    .gap(12.0)
                    .items_center()
                    .arrives_whole()
                    .transition(
                        Transition::offset(0.0, -4.0)
                            .combined(Transition::opacity())
                            .springs(motion::OVERLAY_SPRINGS),
                    )
                    .child(
                        text(if entry.timestamp.is_empty() {
                            "—"
                        } else {
                            entry.timestamp.as_str()
                        })
                        .font(mono(11.0, 400.0))
                        .color(p.ink3)
                        .w(92.0),
                    )
                    .child(
                        el().size(44.0, 18.0).radius(4.0).fill(bg).center().child(
                            text(entry.level.short_tag())
                                .font(mono(10.0, 600.0))
                                .color(fg),
                        ),
                    )
                    .child(
                        text(&entry.module)
                            .font(mono(11.0, 400.0))
                            .color(p.ink3)
                            .truncate()
                            .w(114.0),
                    )
                    .child(
                        text(&entry.message)
                            .font(mono(12.0, 400.0))
                            .color(p.ink2)
                            .truncate()
                            .grow(1.0)
                            .min_w(0.0),
                    );
                if idx + 1 < row_count {
                    r = r.border_sides([0.0, 0.0, 1.0, 0.0], p.line);
                }
                if entry.level == LogLevel::Error {
                    r = r.fill(p.bad_row);
                }
                r
            })
            .collect()
    };

    let mut inner_col = col()
        .key("log-growth-stack")
        .w_full()
        .pt(LIST_FADE_TOP)
        .pb(LIST_FADE_BOTTOM)
        .children(rows);
    if has_rows {
        inner_col = inner_col.growth(GrowthSpec {
            spring: motion::SURFACE,
            edge: edge::FEATHER,
        });
    }

    let rows_scroll = col()
        .key("log-list-scroll")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .clip_fade(0.0, LIST_FADE_TOP, 0.0, LIST_FADE_BOTTOM)
        .child(inner_col);

    col()
        .w_full()
        .h_full()
        .min_h(0.0)
        .gap(14.0)
        .child(tools)
        .child(
            card(p)
                .key("log-table-card")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .child(rows_scroll)
                .into_el(),
        )
}
