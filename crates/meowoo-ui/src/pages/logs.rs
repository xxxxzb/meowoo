//! Logs page: level filter + search + pause + open log folder + newest-first monospace stream.

use super::table;
use crate::layout::{ElementExt, inline_row, stack, styled_text};
use meowoo_model::{LogLevel, UiCommand};

use crate::state::UiState;
use crate::theme::{Palette, mono};
use crate::widgets::SearchField;
use rune::{El, col, el};

fn redacted_log(message: &str) -> String {
    let lower = message.to_ascii_lowercase();
    let cut = [
        "/",
        "\\",
        "://",
        "token",
        "authorization",
        "bearer ",
        "password",
        "secret",
        "cookie",
        "api_key",
        "apikey",
        "api-key",
        "passwd",
    ]
    .iter()
    .filter_map(|needle| lower.find(needle))
    .chain(meowoo_model::settings::credential_start(message))
    .min();
    if let Some(index) = cut {
        let prefix = &message[..index];
        let visible = prefix
            .rsplit_once(char::is_whitespace)
            .map_or("", |(head, _)| head);
        let gap = if visible.is_empty() { "" } else { " " };
        format!("{visible}{gap}[已隐藏后续敏感内容]")
    } else {
        message.to_owned()
    }
}

pub fn view(s: &UiState, p: &Palette) -> El {
    let lv = s.logs.level;
    let logs = s.logs.frozen.as_ref().unwrap_or(&s.app.logs);
    let query = s.logs.search.text.trim();
    let level_seg = p.segments(
        "logs:level-seg",
        lv,
        [
            ("lv-all", "全部", None),
            ("lv-dbg", "调试及以上", Some(LogLevel::Debug)),
            ("lv-inf", "信息及以上", Some(LogLevel::Info)),
            ("lv-wrn", "警告及以上", Some(LogLevel::Warning)),
            ("lv-err", "错误", Some(LogLevel::Error)),
        ],
        |st, level| st.logs.level = level,
    );
    let category = lv.map(LogLevel::label);
    let level_matches = |level| lv.is_none_or(|min| level >= min);
    let limit = s.logs.limit;
    let rows = if query.is_empty() {
        table::Table::Logs.page(logs.iter(), limit, query, category, |entry| {
            level_matches(entry.level)
        })
    } else {
        let hit = crate::search_for(query);
        table::Table::Logs.page(logs.iter(), limit, query, category, |entry| {
            level_matches(entry.level)
                && (hit(&entry.message) || hit(&entry.timestamp) || hit(&entry.module))
        })
    };
    let (loaded, count, total) = (rows.visible.len(), rows.count, rows.total);
    let count_label = if loaded < count {
        format!("已显示 {loaded} / {count} 条 · 缓存 {total} 条")
    } else if rows.active && total > 0 {
        format!("匹配 {count} / {total} 条 · 最新在上")
    } else {
        format!("显示 {total} 条 · 最新在上")
    };

    let tools = table::toolbar(level_seg, p.caption(count_label).key("log-count-summary")).child(
        inline_row(8.0).children([
            SearchField::LOGS.render(&s.logs.search, "搜索时间、模块或内容", 196.0, p),
            table::pause("log-pause", s.logs.frozen.is_some(), p, |st| {
                st.logs.frozen = st.logs.frozen.is_none().then(|| st.app.logs.clone());
            }),
            p.ghost("log-open-folder", "打开日志文件夹", false, |st| {
                st.send_action(UiCommand::OpenLogFolder)
            }),
        ]),
    );

    table::page(14.0).children([
        tools,
        rows.list(p, None, |entry, last| {
            let (fg, bg) = match entry.level {
                LogLevel::Debug | LogLevel::Silent => (p.ink3, p.tag_bg),
                LogLevel::Info => (p.info_ink, p.info_soft),
                LogLevel::Warning => (p.warn_ink, p.warn_soft),
                LogLevel::Error => (p.bad_ink, p.bad_soft),
            };
            let id = entry.id;
            let mut r = table::line(34.0, 12.0, last, p)
                .cursor(rune::Cursor::Pointer)
                .role("button")
                .label("展开或收起日志")
                .on_press(move |st: &mut UiState| {
                    st.logs.expanded = (st.logs.expanded != Some(id)).then_some(id)
                })
                .key(format!("log-{}", entry.id))
                .arrives_whole()
                .transition(crate::layout::slide_in(-4.0))
                .children([
                    p.mono_caption(table::or_dash(&entry.timestamp)).w(92.0),
                    el().size(44.0, 18.0)
                        .radius(4.0)
                        .fill(bg)
                        .center()
                        .child(styled_text(entry.level.short_tag(), mono(10.0, 600.0), fg)),
                    p.mono_caption(&entry.module).truncate().w(114.0),
                    p.data_text(&entry.message).truncate().flexible(),
                ]);
            if entry.level == LogLevel::Error {
                r = r.fill(p.bad_row);
            }
            if s.logs.expanded == Some(id) {
                let preview = redacted_log(&entry.message);
                col().w_full().children([
                    r,
                    stack(8.0).insets(16.0, 12.0).children([
                        styled_text(&entry.message, mono(12.0, 400.0), p.ink).wrap(),
                        p.mono_detail(format!("复制预览 · {preview}"))
                            .key("log-preview")
                            .wrap(),
                        el().key("log-copy")
                            .role("button")
                            .cursor(rune::Cursor::Pointer)
                            .py(4.0)
                            .child(p.accent_label("复制脱敏内容"))
                            .on_press_tx(move |st: &mut UiState, tx| {
                                st.copy_text(tx, preview.clone(), "已复制脱敏日志");
                            }),
                    ]),
                ])
            } else {
                r
            }
        }),
    ])
}
