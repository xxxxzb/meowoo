use crate::icons;
use crate::layout::{ElementExt, full_row, inline_row, split_row, styled_text};
use crate::state::UiState;
use crate::theme::{LIST_FADE_BOTTOM, LIST_FADE_TOP, Palette, sans};
use crate::widgets::ButtonStyle::Tonal;
use crate::widgets::{SearchField, quoted_search_filter};
use meowoo_model::ConnectionFilter;
use rune::{El, ScrollSpec, Span, col, el, row};

pub(super) fn page(gap: f32) -> El {
    col().w_full().h_full().min_h(0.0).gap(gap)
}

pub(super) fn toolbar(filter: El, summary: El) -> El {
    split_row(10.0)
        .flex_wrap()
        .child(inline_row(12.0).flex_wrap().child(filter).child(summary))
}

pub(super) fn pause(key: &str, paused: bool, p: &Palette, toggle: fn(&mut UiState)) -> El {
    let (icon, label) = if paused {
        (&icons::PLAY, "继续")
    } else {
        (&icons::PAUSE, "暂停")
    };
    p.button(key, Tonal, icon, label, toggle)
}

pub(super) fn header(key: &str, gap: f32, p: &Palette) -> El {
    full_row(gap)
        .key(key)
        .h(36.0)
        .px(16.0)
        .fill(p.card_top)
        .bottom_divider(p)
}

pub(super) fn or_dash(value: &str) -> &str {
    if value.is_empty() { "—" } else { value }
}

pub(super) fn right(width: f32, value: El) -> El {
    row().w(width).justify_end().child(value)
}

#[derive(Clone, Copy)]
pub(super) enum Table {
    Connections,
    Rules,
    Logs,
    Dns,
}

impl Table {
    pub fn page<'a, T>(
        self,
        entries: impl ExactSizeIterator<Item = T>,
        limit: usize,
        search: &'a str,
        category: Option<&'a str>,
        matches: impl FnMut(&T) -> bool,
    ) -> Rows<'a, T> {
        let total = entries.len();
        let active = category.is_some() || !search.is_empty();
        // Rule summaries include policies and hit counts beyond the visible page.
        let (visible, count) = if active || matches!(self, Self::Rules) {
            let mut filtered = entries.filter(matches);
            let rows: Vec<_> = filtered.by_ref().take(limit).collect();
            let count = rows.len() + filtered.count();
            (rows, count)
        } else {
            (entries.take(limit).collect(), total)
        };
        Rows {
            table: self,
            active,
            total,
            category,
            search,
            visible,
            count,
        }
    }

    fn reset(self, st: &mut UiState) {
        let search = match self {
            Self::Connections => {
                st.connections.filter = ConnectionFilter::All;
                SearchField::CONNECTIONS
            }
            Self::Rules => {
                st.rules.policy = None;
                SearchField::RULES
            }
            Self::Logs => {
                st.logs.level = None;
                SearchField::LOGS
            }
            Self::Dns => SearchField::DNS,
        };
        search.clear(st);
    }
}

pub(super) struct Rows<'a, T> {
    pub visible: Vec<T>,
    pub count: usize,
    pub total: usize,
    pub active: bool,
    table: Table,
    category: Option<&'a str>,
    search: &'a str,
}

impl<T> Rows<'_, T> {
    pub fn count_label(&self, p: &Palette) -> Option<El> {
        let count = self.count;
        if !self.active || self.total == 0 {
            return None;
        }
        let total = self.total;
        let (key, label, size) = match self.table {
            Table::Rules => ("rule-filtered-count", format!("{count} / {total}"), 11.0),
            Table::Connections => ("cx-filtered-count", count.to_string(), 12.0),
            Table::Logs | Table::Dns => return None,
        };
        let ink = if count == 0 { p.ink3 } else { p.accent_text };
        Some(styled_text(label, crate::theme::mono(size, 500.0), ink).key(key))
    }

    fn empty(&self, p: &Palette) -> El {
        let table = self.table;
        let (key, clear_key, no_data, noun) = match table {
            Table::Connections => (
                "conn-empty-state",
                "cx-clear-filter",
                "暂无活跃连接",
                "活跃连接",
            ),
            Table::Rules => ("rule-empty-state", "rule-clear-filter", "暂无规则", "规则"),
            Table::Logs => (
                "log-empty-state",
                "log-clear-filter",
                "暂无日志输出",
                "日志",
            ),
            Table::Dns => (
                "dns-empty-state",
                "dns-clear-filter",
                "暂无 DNS 解析记录",
                "解析记录",
            ),
        };
        let mut body = col().items_center();
        if self.total == 0 {
            body.push_child(styled_text(no_data, sans(13.0, 400.0), p.ink3));
        } else {
            let headline = if self.active {
                let query = (!self.search.is_empty()).then(|| quoted_search_filter(self.search));
                let parts = [self.category, query.as_deref()];
                no_match(parts.into_iter().flatten(), noun, 13.0, p)
                    .max_w(560.0)
                    .truncate()
            } else {
                styled_text(
                    format!("没有符合当前筛选条件的{noun}"),
                    sans(13.0, 400.0),
                    p.ink3,
                )
            };
            body = body.gap(12.0).children([
                col()
                    .items_center()
                    .gap(4.0)
                    .child(headline)
                    .child(p.caption(format!("当前共有 {} 条{noun}", self.total))),
                p.tonal(clear_key, "清除筛选", move |st| table.reset(st)),
            ]);
        }
        el().full_width(key).insets(24.0, 40.0).center().child(body)
    }
}

pub(super) fn append_joined<'a>(
    text: &mut String,
    parts: impl Iterator<Item = &'a str>,
    sep: &str,
) {
    for (i, part) in parts.enumerate() {
        if i != 0 {
            text.push_str(sep);
        }
        text.push_str(part);
    }
}

pub(super) fn no_match<'a>(
    parts: impl Iterator<Item = &'a str>,
    noun: &str,
    size: f32,
    p: &Palette,
) -> El {
    let prefix = "没有符合 ";
    let mut title = String::from(prefix);
    append_joined(&mut title, parts, " · ");
    let highlight = Span::new(prefix.len(), title.len())
        .weight(500.0)
        .color(p.ink2);
    title.push_str(" 的");
    title.push_str(noun);
    styled_text(title, sans(size, 400.0), p.ink3).spans(vec![highlight])
}

pub(super) fn scroll_column(key: &str) -> El {
    col()
        .full_width(key)
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
}

pub(super) fn scroll(key: &str, body: El) -> El {
    scroll_column(key)
        .clip_fade(0.0, LIST_FADE_TOP, 0.0, LIST_FADE_BOTTOM)
        .child(body)
}

pub(super) fn line(height: f32, gap: f32, last: bool, p: &Palette) -> El {
    let line = full_row(gap).h(height).px(16.0);
    if last { line } else { line.bottom_divider(p) }
}

impl<T> Rows<'_, T> {
    pub fn list(self, p: &Palette, mut header: Option<El>, render: impl Fn(T, bool) -> El) -> El {
        let loaded = self.visible.len();
        let inline = matches!(self.table, Table::Dns);
        let mut body = if inline {
            col().children(header.take())
        } else {
            col().w_full().pt(LIST_FADE_TOP).pb(LIST_FADE_BOTTOM)
        };
        if self.count == 0 || (!inline && loaded == 0) {
            body.push_child(self.empty(p));
        } else {
            body.extend_children(
                self.visible
                    .into_iter()
                    .enumerate()
                    .map(|(i, item)| render(item, i + 1 == loaded)),
            );
        }
        if loaded < self.count {
            body.push_child(self.table.more(p, loaded, self.count));
        }
        if matches!(self.table, Table::Logs) {
            body = body.key("log-growth-stack");
            if loaded > 0 {
                body = body.growth(rune::GrowthSpec {
                    spring: crate::theme::motion::SURFACE,
                    edge: rune::edge::FEATHER,
                });
            }
        }
        let (key, scroll_key) = match self.table {
            Table::Connections => ("conn-table-card", "conn-list-scroll"),
            Table::Rules => ("rule-table-card", "rule-list-scroll"),
            Table::Logs => ("log-table-card", "log-list-scroll"),
            Table::Dns => return body.in_page_card("dns-table-card", p),
        };
        col()
            .min_h(0.0)
            .children(header)
            .child(scroll(scroll_key, body))
            .in_page_card(key, p)
            .grow(1.0)
            .min_h(0.0)
    }
}

impl Table {
    fn more(self, p: &Palette, loaded: usize, matches: usize) -> El {
        let counted = || format!("加载更多 · 已显示 {loaded} / {matches} 条");
        match self {
            Table::Connections => p.tonal("cx-load-more", &counted(), |st| {
                st.connections.confirm = None;
                st.connections.limit = st.connections.limit.saturating_add(120);
            }),
            Table::Rules => p.tonal("rule-load-more", "加载更多规则", |st| {
                st.rules.limit += 150
            }),
            Table::Logs => p.tonal("log-load-more", "加载更多", |st| st.logs.limit += 150),
            Table::Dns => p.tonal("dns-load-more", &counted(), |st| {
                st.dns.limit = st.dns.limit.saturating_add(super::dns::RECORD_PAGE_SIZE)
            }),
        }
    }
}
