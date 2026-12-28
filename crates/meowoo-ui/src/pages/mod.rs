pub mod chains;
pub mod connections;
pub mod dns;
pub mod logs;
pub mod overview;
pub mod proxies;
pub mod rules;
pub mod settings;
pub mod stats;
pub mod subscription_import;

mod table;

use crate::layout::{ElementExt, flex_col, inline_row, row_strip, stack};
use crate::theme::{Palette, mono, sans};
use crate::widgets::{pill, usage_source_badge_colors};
use meowoo_model::{ResolvedUsageView, ToastLevel, UiCommand, UsageAlertLevel};
use rune::{Color, El, Shadow, el, text};

impl crate::state::UiState {
    fn send_action(&mut self, command: UiCommand) {
        self.dispatch(command);
    }

    fn inform(&mut self, title: &'static str) {
        self.show_toast(ToastLevel::Info, title, None);
    }

    fn warn(&mut self, title: &'static str) {
        self.show_toast(ToastLevel::Warning, title, None);
    }

    fn submission_failed(&mut self, title: &'static str) {
        self.show_toast(ToastLevel::Error, title, None);
    }

    fn copy_text(&mut self, tx: &mut rune::Tx, text: String, title: &'static str) {
        tx.copy(text);
        self.show_toast(ToastLevel::Success, title, None);
    }
}

impl Palette {
    fn legend_item(&self, mark: El, label: &str) -> El {
        inline_row(5.0).child(mark).child(self.caption(label))
    }

    fn rank_description(
        &self,
        item: &meowoo_model::SplitRankItem,
        subtitle: &str,
        monospace: bool,
        gap: f32,
    ) -> El {
        let font = if monospace {
            mono(12.0, 500.0)
        } else {
            sans(12.5, 500.0)
        };
        flex_col(gap).children([
            text(&item.name)
                .font(font)
                .color(self.ink)
                .truncate_to_fit(),
            self.caption(subtitle).truncate_to_fit(),
        ])
    }

    fn traffic_shares(
        &self,
        split: &meowoo_model::SplitPeriodData,
    ) -> [(&'static str, Color, u64, f64); 3] {
        [
            (
                "代理",
                self.accent_fill,
                split.proxy_bytes,
                split.proxy_share_pct(),
            ),
            (
                "直连",
                self.up,
                split.direct_bytes,
                split.direct_share_pct(),
            ),
            (
                "未归类",
                self.warn,
                split.unclassified_bytes,
                split.unclassified_share_pct(),
            ),
        ]
    }

    fn traffic_legend(&self) -> El {
        let swatch = |color| el().size(8.0, 8.0).radius(2.0).fill(color);
        inline_row(12.0)
            .child(self.legend_item(swatch(self.accent_fill), "代理"))
            .child(self.legend_item(swatch(self.up), "直连"))
    }

    fn query_field(&self, base: El, height: f32, padding: f32, radius: f32) -> El {
        base.grow(1.0)
            .shrink()
            .h(height)
            .px(padding)
            .rounded(radius)
            .clip_rounded(radius)
            .fill(self.field_bg)
            .border(1.0, self.line2)
            .focus_within_ring(2.5, 1.0, self.focus_ring_color())
            .items_center()
    }

    fn number_field(&self, input: El, width: f32, padding: f32, error_spread: Option<f32>) -> El {
        self.input_frame(el(), error_spread)
            .w(width)
            .h(28.0)
            .items_center()
            .child(
                el().w_full()
                    .h_full()
                    .px(padding)
                    .clip_rounded(6.0)
                    .items_center()
                    .child(input.single_line().w_full().min_w(0.0)),
            )
    }

    fn input_frame(&self, base: El, error_spread: Option<f32>) -> El {
        let frame = base
            .rounded(7.0)
            .fill(self.field_bg)
            .border(
                1.0,
                if error_spread.is_some() {
                    self.bad
                } else {
                    self.line2
                },
            )
            .focus_within_ring(2.5, 1.0, self.focus_ring_color());
        if let Some(spread) = error_spread {
            frame.box_shadow(Shadow {
                x: 0.0,
                y: 0.0,
                blur: 0.0,
                spread,
                color: self.bad_soft,
                inset: false,
            })
        } else {
            frame
        }
    }
}

fn card_grid(mut cards: impl ExactSizeIterator<Item = El>, columns: usize) -> El {
    let columns = columns.max(1);
    let mut grid = stack(10.0);
    while cards.len() > 0 {
        let count = cards.len().min(columns);
        let mut line = row_strip(10.0).children(cards.by_ref().take(count));
        for _ in count..columns {
            line.push_child(el().flexible());
        }
        grid.push_child(line);
    }
    grid
}

fn balance_label(usage: &ResolvedUsageView, quota: u64, over_quota: bool) -> String {
    use meowoo_model::format::format_bytes;
    if over_quota {
        format!(
            "已超出 {}",
            format_bytes(usage.used_bytes.saturating_sub(quota))
        )
    } else {
        format!("剩余 {}", format_bytes(usage.remaining_bytes.unwrap_or(0)))
    }
}

pub(crate) fn usage_ratio(used: u64, quota: u64) -> f32 {
    if quota == 0 {
        0.0
    } else {
        (used as f32 / quota as f32).min(1.0)
    }
}

impl Palette {
    fn usage_colors(&self, level: UsageAlertLevel) -> (Color, Color, Color) {
        match level {
            UsageAlertLevel::Critical { .. } => (self.bad, self.bad_ink, self.bad_soft),
            UsageAlertLevel::Warning { .. } => (self.warn, self.warn_ink, self.warn_soft),
            UsageAlertLevel::None => (self.accent_fill, self.accent_text, self.accent_soft),
        }
    }

    fn usage_source(&self, key: impl Into<String>, usage: &ResolvedUsageView) -> El {
        let (fg, bg) = usage_source_badge_colors(usage, self);
        el().key(key)
            .child(pill(usage.source_badge_label(), fg, bg, false))
    }

    fn usage_card(&self, usage: &ResolvedUsageView, content: El) -> El {
        let card = content.in_card(self);
        match usage.alert_level {
            UsageAlertLevel::Warning { .. } => card.border(1.5, self.warn.alpha(0.75)),
            UsageAlertLevel::Critical { .. } => card.border(1.5, self.bad.alpha(0.85)),
            UsageAlertLevel::None => card,
        }
    }

    fn usage_alert(
        &self,
        key: &str,
        level: UsageAlertLevel,
        compact: bool,
        over_quota: bool,
    ) -> Option<El> {
        let (_, ink, bg) = self.usage_colors(level);
        let label = match level {
            UsageAlertLevel::None => return None,
            UsageAlertLevel::Warning { threshold_pct } => {
                if compact {
                    format!("达 {threshold_pct}%")
                } else {
                    format!("已达 {threshold_pct}% 提醒线")
                }
            }
            UsageAlertLevel::Critical { .. } => match (compact, over_quota) {
                (true, true) => "超额",
                (true, false) => "已用满",
                (false, true) => "已超套餐上限",
                (false, false) => "已达套餐上限",
            }
            .into(),
        };
        Some(el().key(key).child(pill(label, ink, bg, false)))
    }
}
