//! Reusable Catppuccin-themed widgets: cards, Mauve switch, segmented controls, pills,
//! signal meters, search boxes, buttons, and error toasts.

use std::sync::{Arc, OnceLock};

use meowoo_model::{ResolvedUsageView, ToastLevel, UsageSourceState, api::DelayStatus};
use rune::{
    Color, Cursor, Easing, El, Icon, ImageCache, LoopSpec, Pixels, Shadow, Span, TextEdit,
    TextStyle, Transition, col, el, icon, row, text, text_input,
};

use crate::icons;
use crate::state::UiState;
use crate::theme::{Palette, R_LG, R_MD, R_SM, mono, motion, sans};

/// Two-layer rounded card container that separates outer surface decoration from inner clipping.
///
/// In Rune, `clip_rounded` intersects the active clip rectangle with the element's own bounds
/// before outer `box_shadow`s are emitted, and `border` draws under children without taking layout
/// space unless `border_layout` is enabled. Splitting the outer shell (`radius`, `gradient`,
/// `border` + `border_layout`, inset highlight, and outer drop shadow) from the inner rounded
/// clip container (`clip_rounded(R_LG - 1.0)`) guarantees that filled table headers, hovered or
/// selected rows, and row dividers never bleed past the rounded corners or overwrite the 1px frame.
pub struct Card {
    outer: El,
    inner: El,
}

impl Card {
    pub fn key(mut self, key: impl Into<String>) -> Self {
        self.outer = self.outer.key(key);
        self
    }

    pub fn w_full(mut self) -> Self {
        self.outer = self.outer.w_full();
        self
    }

    pub fn w(mut self, width: f32) -> Self {
        self.outer = self.outer.w(width);
        self
    }

    pub fn grow(mut self, factor: f32) -> Self {
        self.outer = self.outer.grow(factor);
        self
    }

    pub fn min_w(mut self, width: f32) -> Self {
        self.outer = self.outer.min_w(width);
        self
    }

    pub fn min_h(mut self, height: f32) -> Self {
        self.outer = self.outer.min_h(height);
        self.inner = self.inner.min_h((height - 2.0).max(0.0));
        self
    }

    pub fn border(mut self, width: f32, color: Color) -> Self {
        self.outer = self.outer.border(width, color);
        self
    }

    /// Paints a subtle clipped radial glow across the card's interior surface.
    pub fn ambient_glow(mut self, center: [f32; 2], radius: [f32; 2], color: Color) -> Self {
        self.inner =
            self.inner
                .radial_gradient(center, radius, [(0.0, color), (1.0, color.alpha(0.0))]);
        self
    }

    pub fn padding(mut self, pad: f32) -> Self {
        self.inner = self.inner.padding(pad);
        self
    }

    pub fn px(mut self, pad: f32) -> Self {
        self.inner = self.inner.px(pad);
        self
    }

    pub fn py(mut self, pad: f32) -> Self {
        self.inner = self.inner.py(pad);
        self
    }

    pub fn gap(mut self, gap: f32) -> Self {
        self.inner = self.inner.gap(gap);
        self
    }

    pub fn child(mut self, child: El) -> Self {
        self.inner = self.inner.child(child);
        self
    }

    pub fn children(mut self, children: impl IntoIterator<Item = El>) -> Self {
        self.inner = self.inner.children(children);
        self
    }

    #[must_use]
    pub fn into_el(self) -> El {
        self.outer.child(self.inner)
    }
}

impl From<Card> for El {
    fn from(card: Card) -> Self {
        card.into_el()
    }
}

#[must_use]
pub fn card(p: &Palette) -> Card {
    let (card_top, card_bot) = p.card_surface_colors();
    let mut outer = col()
        .radius(R_LG)
        .continuous_corners()
        .gradient(card_top, card_bot)
        .border_gradient(1.0, p.card_top_border(), p.line)
        .border_layout()
        .box_shadow(Shadow {
            x: 0.0,
            y: 1.0,
            blur: 0.0,
            spread: 0.0,
            color: p.card_top_highlight(),
            inset: true,
        });
    if let Some(sh) = p.card_shadow {
        outer = outer.box_shadow(sh);
    }
    let inner_radius = (R_LG - 1.0).max(0.0);
    // Use `h_full()` instead of `grow(1.0)` so auto-height cards (e.g. inside `row().items_start()`)
    // size to their content instead of collapsing to `flex-basis: 0`, while stretched/bounded cards
    // still fill the outer shell's height.
    let inner = col()
        .w_full()
        .h_full()
        .min_w(0.0)
        .clip_rounded(inner_radius)
        .continuous_corners();
    Card { outer, inner }
}

static BRAND_LOGO_PIXELS: OnceLock<Pixels> = OnceLock::new();
const BRAND_LOGO_BYTES: &[u8] = include_bytes!("../assets/brand-logo.png");

fn brand_logo_pixels() -> &'static Pixels {
    BRAND_LOGO_PIXELS.get_or_init(|| {
        let cache = ImageCache::new(Arc::new(|| {}));
        let image = cache.load(BRAND_LOGO_BYTES);
        let _ = image.wait();
        image.pixels().clone()
    })
}

pub fn brand_mark(_p: &Palette, size: f32) -> El {
    el().size(size, size).pixels(brand_logo_pixels())
}

pub fn switch_control(
    key: impl Into<String>,
    on: bool,
    compact: bool,
    p: &Palette,
    on_press: impl Fn(&mut UiState) + 'static,
) -> El {
    let (w, h, knob) = if compact {
        (26.0, 15.0, 11.0)
    } else {
        (32.0, 18.0, 14.0)
    };
    let left = if on { w - knob - 2.0 } else { 2.0 };
    el().key(key)
        .role("switch")
        .checked(on)
        .size(w, h)
        .radius(h * 0.5)
        .fill(if on { p.accent_fill } else { p.switch_off })
        .motion(motion::CONTROL)
        .press_scale(0.95)
        .cursor(Cursor::Pointer)
        .on_press(on_press)
        .child(
            el().key("knob")
                .size(knob, knob)
                .radius(knob * 0.5)
                .fill(if on { p.knob_on } else { p.knob })
                .absolute(left, 2.0)
                .shadow(1.0, 2.0, p.shadow_color(0.28))
                .motion(motion::CONTROL)
                .a11y_hidden(),
        )
}

/// A single option built by [`seg_item`] for [`seg_container`].
pub struct SegItem {
    el: El,
    active: bool,
}

pub fn seg_container(scope: &str, p: &Palette, items: Vec<SegItem>) -> El {
    let count = items.len().max(1);
    let active_idx = items.iter().position(|item| item.active);
    let mut root = row()
        .key(scope)
        .equal_columns(count)
        .padding(2.0)
        .radius(8.0)
        .continuous_corners()
        .fill(p.seg_bg)
        .border(1.0, p.line);
    if let Some(sel) = active_idx {
        // Persistent indicator in the active grid cell paints under all segment labels so it
        // glides cleanly on `motion::CONTROL` with zero text occlusion or duplicate labels.
        root = root.child(
            el().key("seg-indicator")
                .grid_cell(sel)
                .h(26.0)
                .radius(6.0)
                .continuous_corners()
                .fill(p.seg_on)
                .shadow(1.0, 2.0, p.shadow_color(if p.dark { 0.35 } else { 0.14 }))
                .motion(motion::CONTROL)
                .lead(motion::LEAD_FAST, motion::CONTROL)
                .width_leads()
                .a11y_hidden(),
        );
    }
    for (idx, item) in items.into_iter().enumerate() {
        root = root.child(item.el.grid_cell(idx));
    }
    root
}

pub fn seg_item(
    key: impl Into<String>,
    label: &str,
    active: bool,
    p: &Palette,
    on_press: impl Fn(&mut UiState) + 'static,
) -> SegItem {
    let mut b = el()
        .key(key)
        .h(26.0)
        .px(12.0)
        .radius(6.0)
        .continuous_corners()
        .center()
        .motion(motion::CONTROL)
        .press_scale(0.97)
        .hover_motion(motion::HOVER_IN, motion::HOVER_OUT)
        .cursor(Cursor::Pointer)
        .on_press(on_press)
        .child(
            text(label)
                .font(sans(12.0, 500.0))
                .color(if active { p.ink } else { p.ink2 }),
        );
    if !active {
        b = b.hover(p.nav_hover);
    }
    SegItem { el: b, active }
}

pub fn pill(label: impl Into<String>, fg: Color, bg: Color, is_mono: bool) -> El {
    let font = if is_mono {
        mono(11.0, 500.0)
    } else {
        sans(11.0, 500.0)
    };
    el().h(22.0)
        .px(8.0)
        .radius(11.0)
        .fill(bg)
        .center()
        .child(text(label).font(font).color(fg))
}

#[must_use]
pub fn usage_source_badge_colors(usage: &ResolvedUsageView, p: &Palette) -> (Color, Color) {
    if usage.source_state == UsageSourceState::Unconfigured {
        (p.ink2, p.tag_bg)
    } else if usage.is_manual_calibrated() {
        (p.accent_text, p.accent_soft)
    } else if usage.is_sync_degraded() {
        (p.warn_ink, p.warn_soft)
    } else {
        match usage.source_state {
            UsageSourceState::ProviderData => (p.good_ink, p.good_soft),
            UsageSourceState::LocalEstimate => (p.info_ink, p.info_soft),
            UsageSourceState::Unconfigured => (p.ink2, p.tag_bg),
        }
    }
}

pub fn tag(label: impl Into<String>, p: &Palette) -> El {
    el().h(20.0)
        .px(6.0)
        .radius(5.0)
        .fill(p.tag_bg)
        .border(1.0, p.line)
        .center()
        .child(text(label).font(sans(11.0, 400.0)).color(p.ink2))
}

pub fn country_badge_box(code: &str, accented: bool, large: bool, p: &Palette) -> El {
    let (w, h, fs, r) = if large {
        (36.0, 26.0, 12.0, 6.0)
    } else {
        (26.0, 18.0, 10.0, 4.0)
    };
    el().size(w, h)
        .radius(r)
        .fill(if accented { p.accent_soft } else { p.tag_bg })
        .border(1.0, if accented { p.accent_line } else { p.line2 })
        .center()
        .child(text(code).font(mono(fs, 600.0)).color(if accented {
            p.accent_text
        } else {
            p.ink2
        }))
}

pub fn button_primary(
    key: impl Into<String>,
    ic: Option<&'static Icon>,
    label: &str,
    p: &Palette,
    on_press: impl Fn(&mut UiState) + 'static,
) -> El {
    let mut inner = row().items_center().gap(6.0);
    if let Some(ic) = ic {
        inner = inner.child(icon(ic, 14.0).color(p.accent_ink));
    }
    inner = inner.child(text(label).font(sans(12.0, 500.0)).color(p.accent_ink));
    el().key(key)
        .h(28.0)
        .px(12.0)
        .radius(7.0)
        .continuous_corners()
        .fill(p.accent_fill)
        .hover(p.accent_2)
        .hover_motion(motion::HOVER_IN, motion::HOVER_OUT)
        .press_scale(0.97)
        .cursor(Cursor::Pointer)
        .center()
        .on_press(on_press)
        .child(inner)
}

pub fn button_primary_busy(
    key: impl Into<String>,
    ic: &'static Icon,
    label: &str,
    busy: bool,
    disabled: bool,
    p: &Palette,
    on_press: impl Fn(&mut UiState) + 'static,
) -> El {
    let mut glyph = icon(ic, 14.0).color(p.accent_ink);
    if busy {
        glyph = glyph.looping(LoopSpec::rotation(0.95));
    }
    let inner = row()
        .items_center()
        .gap(6.0)
        .child(glyph)
        .child(text(label).font(sans(12.0, 500.0)).color(p.accent_ink));
    let mut btn = el()
        .key(key)
        .h(28.0)
        .px(12.0)
        .radius(7.0)
        .continuous_corners()
        .fill(p.accent_fill)
        .center()
        .child(inner);
    if busy || disabled {
        btn = btn.opacity(if busy { 0.75 } else { 0.55 });
    } else {
        btn = btn
            .hover(p.accent_2)
            .hover_motion(motion::HOVER_IN, motion::HOVER_OUT)
            .press_scale(0.97)
            .cursor(Cursor::Pointer)
            .on_press(on_press);
    }
    btn
}

pub fn button_tonal(
    key: impl Into<String>,
    ic: Option<&'static Icon>,
    label: &str,
    p: &Palette,
    on_press: impl Fn(&mut UiState) + 'static,
) -> El {
    let mut inner = row().items_center().gap(6.0);
    if let Some(ic) = ic {
        inner = inner.child(icon(ic, 14.0).color(p.ink2));
    }
    inner = inner.child(text(label).font(sans(12.0, 500.0)).color(p.ink));
    el().key(key)
        .h(28.0)
        .px(12.0)
        .radius(7.0)
        .continuous_corners()
        .fill(p.tag_bg)
        .border(1.0, p.line2)
        .hover(p.nav_active)
        .hover_motion(motion::HOVER_IN, motion::HOVER_OUT)
        .press_scale(0.97)
        .cursor(Cursor::Pointer)
        .center()
        .on_press(on_press)
        .child(inner)
}

pub fn button_tonal_busy(
    key: impl Into<String>,
    ic: &'static Icon,
    label: &str,
    busy: bool,
    p: &Palette,
    on_press: impl Fn(&mut UiState) + 'static,
) -> El {
    let mut glyph = icon(ic, 14.0).color(p.ink2);
    if busy {
        glyph = glyph.looping(LoopSpec::rotation(0.95));
    }
    let inner = row()
        .items_center()
        .gap(6.0)
        .child(glyph)
        .child(text(label).font(sans(12.0, 500.0)).color(p.ink));
    let mut btn = el()
        .key(key)
        .h(28.0)
        .px(12.0)
        .radius(7.0)
        .continuous_corners()
        .fill(p.tag_bg)
        .border(1.0, p.line2)
        .center()
        .child(inner);
    if busy {
        btn = btn.opacity(0.75);
    } else {
        btn = btn
            .hover(p.nav_active)
            .hover_motion(motion::HOVER_IN, motion::HOVER_OUT)
            .press_scale(0.97)
            .cursor(Cursor::Pointer)
            .on_press(on_press);
    }
    btn
}

pub fn button_ghost(
    key: impl Into<String>,
    ic: Option<&'static Icon>,
    label: &str,
    active: bool,
    danger: bool,
    p: &Palette,
    on_press: impl Fn(&mut UiState) + 'static,
) -> El {
    let fg = if danger {
        p.bad_ink
    } else if active {
        p.accent_text
    } else {
        p.ink2
    };
    let mut inner = row().items_center().gap(6.0);
    if let Some(ic) = ic {
        inner = inner.child(icon(ic, 14.0).color(fg));
    }
    inner = inner.child(text(label).font(sans(12.0, 500.0)).color(fg));
    let mut b = el()
        .key(key)
        .h(28.0)
        .px(10.0)
        .radius(7.0)
        .continuous_corners()
        .hover(p.nav_hover)
        .hover_motion(motion::HOVER_IN, motion::HOVER_OUT)
        .press_scale(0.97)
        .cursor(Cursor::Pointer)
        .center()
        .on_press(on_press)
        .child(inner);
    if active {
        b = b.fill(p.accent_soft).border(1.0, p.accent_line);
    }
    b
}

pub fn chip(
    key: impl Into<String>,
    label: &str,
    count: Option<usize>,
    active: bool,
    p: &Palette,
    on_press: impl Fn(&mut UiState) + 'static,
) -> El {
    let mut content = row().items_center().gap(6.0).shrink().child(
        text(label)
            .shrink()
            .truncate()
            .font(sans(12.0, 500.0))
            .color(if active { p.ink } else { p.ink2 }),
    );
    if let Some(c) = count {
        content = content.child(text(c.to_string()).font(mono(11.0, 400.0)).color(p.ink3));
    }
    el().key(key)
        .h(26.0)
        .px(10.0)
        .radius(13.0)
        .continuous_corners()
        .fill(if active {
            p.chip_bg
        } else {
            Color::TRANSPARENT
        })
        .border(1.0, if active { p.line3 } else { p.line2 })
        .hover(p.nav_hover)
        .hover_motion(motion::HOVER_IN, motion::HOVER_OUT)
        .press_scale(0.97)
        .cursor(Cursor::Pointer)
        .center()
        .on_press(on_press)
        .child(content)
}

/// Builds a themed [`text_input`] with palette text ink, accent caret, and selection highlight.
#[must_use]
pub fn themed_text_input(edit: &TextEdit, style: TextStyle, p: &Palette) -> El {
    text_input(edit, style)
        .color(p.ink)
        .caret(p.input_caret(), p.input_selection())
}

pub fn search_box(
    key: &'static str,
    edit: &TextEdit,
    placeholder: &str,
    width: f32,
    p: &Palette,
    edit_access: fn(&mut UiState) -> &mut TextEdit,
    on_change: fn(&mut UiState, &mut rune::Tx),
) -> El {
    row()
        .h(28.0)
        .w(width)
        .px(10.0)
        .radius(7.0)
        .continuous_corners()
        .clip_rounded(7.0)
        .fill(p.field_surface())
        .border(1.0, p.line)
        .focus_within_ring(2.5, 1.0, p.focus_ring_color())
        .items_center()
        .gap(8.0)
        .child(icon(&icons::SEARCH, 13.0).color(p.ink3))
        .child(
            themed_text_input(edit, sans(12.0, 400.0), p)
                .key(key)
                .single_line()
                .grow(1.0)
                .shrink()
                .placeholder(placeholder, p.ink3)
                .on_edit(edit_access)
                .on_input_change(on_change),
        )
        .child(if edit.text.is_empty() {
            el().px(5.0)
                .py(1.0)
                .radius(4.0)
                .border(1.0, p.line2)
                .child(text("⌘F").font(mono(10.0, 400.0)).color(p.ink3))
        } else {
            el().key(format!("{key}-clear"))
                .role("button")
                .label("清除搜索")
                .size(22.0, 22.0)
                .radius(11.0)
                .cursor(Cursor::Pointer)
                .hover(p.nav_hover)
                .center()
                .child(icon(&icons::CLOSE, 16.0).color(p.ink2))
                .on_press_tx(move |st: &mut UiState, tx| {
                    edit_access(st).clear();
                    on_change(st, tx);
                    tx.focus(key, true);
                })
        })
}

pub(crate) fn contains_ascii_case_insensitive(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    h.len() >= n.len() && h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
}

/// Formats a trimmed search keyword in CJK corner quotes, capping very long queries so
/// centered empty-state copy cannot overflow narrow viewports.
#[must_use]
pub fn quoted_search_filter(trimmed: &str) -> String {
    const MAX_PREVIEW_CHARS: usize = 24;
    let mut chars = trimmed.chars();
    let preview: String = chars.by_ref().take(MAX_PREVIEW_CHARS).collect();
    if chars.next().is_some() {
        format!("「{preview}…」")
    } else {
        format!("「{trimmed}」")
    }
}

/// Distinguishes a genuinely empty table from an active filter/search yielding zero matches.
pub enum TableEmptyReason<'a> {
    /// Underlying collection is genuinely empty.
    NoData(&'a str),
    /// Underlying collection has `total` items, none matching `filter_parts`.
    NoMatch {
        total: usize,
        item_noun: &'a str,
        filter_parts: &'a [String],
        clear_btn_key: &'static str,
    },
}

/// Centered table empty state shared by Connections, Rules, and Logs, aligned with
/// `proxies::nodes_empty_box` copy and reset action conventions.
pub fn table_empty_state(
    key: &'static str,
    reason: TableEmptyReason<'_>,
    p: &Palette,
    on_clear: impl Fn(&mut UiState) + 'static,
) -> El {
    let content = match reason {
        TableEmptyReason::NoData(empty_label) => col()
            .items_center()
            .child(text(empty_label).font(sans(13.0, 400.0)).color(p.ink3)),
        TableEmptyReason::NoMatch {
            total,
            item_noun,
            filter_parts,
            clear_btn_key,
        } => {
            let headline = if filter_parts.is_empty() {
                text(format!("没有符合当前筛选条件的{item_noun}"))
                    .font(sans(13.0, 400.0))
                    .color(p.ink3)
            } else {
                let what = filter_parts.join(" · ");
                let prefix = "没有符合 ";
                let full = format!("{prefix}{what} 的{item_noun}");
                let highlight = Span::new(prefix.len(), prefix.len() + what.len())
                    .weight(500.0)
                    .color(p.ink2);
                text(full)
                    .font(sans(13.0, 400.0))
                    .color(p.ink3)
                    .spans(vec![highlight])
                    .max_w(560.0)
                    .truncate()
            };

            col()
                .items_center()
                .gap(12.0)
                .child(
                    col().items_center().gap(4.0).child(headline).child(
                        text(format!("当前共有 {total} 条{item_noun}"))
                            .font(sans(11.0, 400.0))
                            .color(p.ink3),
                    ),
                )
                .child(button_tonal(clear_btn_key, None, "清除筛选", p, on_clear))
        }
    };

    el().key(key)
        .w_full()
        .py(40.0)
        .px(24.0)
        .center()
        .child(content)
}

/// Four-bar signal strength meter + colored latency readout (`<100ms` good, `<180ms` warn, else bad).
pub fn latency_meter(status: DelayStatus, p: &Palette) -> El {
    let testing = status == DelayStatus::Testing;
    let (label, text_color, bar_color, lit_bars) = match status {
        DelayStatus::Untested => ("未测".into(), p.ink3, p.ink3, 0usize),
        DelayStatus::Testing => ("测速中".into(), p.ink2, p.accent_fill, 2),
        DelayStatus::Failed => ("失败".into(), p.bad_ink, p.bad, 0),
        DelayStatus::Timeout => ("超时".into(), p.warn_ink, p.warn, 0),
        DelayStatus::Success(ms) => {
            let (tc, bc, bars) = if ms < 100 {
                (p.good_ink, p.good, 4)
            } else if ms < 180 {
                (p.warn_ink, p.warn, 3)
            } else {
                (p.bad_ink, p.bad, 2)
            };
            (format!("{ms} ms"), tc, bc, bars)
        }
    };

    let bars: Vec<El> = [4.0, 6.0, 8.0, 10.0]
        .into_iter()
        .enumerate()
        .map(|(i, h)| {
            let mut bar = el().size(3.0, h).radius(1.0).fill(if testing {
                p.accent_fill
            } else if i < lit_bars {
                bar_color
            } else {
                p.switch_off
            });
            if testing {
                bar = bar.looping(LoopSpec::opacity(0.9, i as f64 * 0.14, 0.25, 1.0));
            }
            bar
        })
        .collect();

    row()
        .items_center()
        .gap(8.0)
        .child(text(label).font(mono(12.0, 400.0)).color(text_color))
        .child(row().items_end().gap(2.0).h(10.0).children(bars))
}

pub fn progress_bar(ratio: f32, width: f32, muted: bool, p: &Palette) -> El {
    let clamped = ratio.clamp(0.0, 1.0);
    let fill_w = (width * clamped).max(if clamped > 0.0 { 2.0 } else { 0.0 });
    let bar = el()
        .size(fill_w, 4.0)
        .radius(2.0)
        .fill(if muted {
            p.ink3.alpha(0.55)
        } else {
            p.accent_fill
        })
        .motion(motion::SURFACE);
    el().size(width, 4.0)
        .radius(2.0)
        .fill(p.bar_track)
        .child(bar)
}

/// Full-width fluid progress bar that scales cleanly to its container at any window size.
pub fn progress_bar_fluid(ratio: f32, muted: bool, p: &Palette) -> El {
    let clamped = ratio.clamp(0.0, 1.0);
    let mut track = el().w_full().h(4.0).radius(2.0).fill(p.bar_track);
    if clamped > 0.0 {
        let bar = el()
            .w_frac(clamped.max(0.015))
            .h(4.0)
            .radius(2.0)
            .fill(if muted {
                p.ink3.alpha(0.55)
            } else {
                p.accent_fill
            })
            .motion(motion::SURFACE);
        track = track.child(bar);
    }
    track
}

/// Full-width fluid progress bar tinted with a specific semantic slot color (used for rule hits).
pub fn progress_bar_fluid_colored(ratio: f32, fill_color: Color, p: &Palette) -> El {
    let clamped = ratio.clamp(0.0, 1.0);
    let mut track = el().w_full().h(4.0).radius(2.0).fill(p.bar_track);
    if clamped > 0.0 {
        track = track.child(
            el().w_frac(clamped.max(0.015))
                .h(4.0)
                .radius(2.0)
                .fill(fill_color)
                .motion(motion::SURFACE),
        );
    }
    track
}

/// Sleek 2pt indeterminate light-sweep bar for active background probes, syncs, and update checks.
pub fn shimmer_bar(key: impl Into<String>, p: &Palette) -> El {
    el().key(key)
        .w_full()
        .h(2.0)
        .radius(1.0)
        .clip_rounded(1.0)
        .fill(p.bar_track)
        .child(
            el().w_frac(0.36)
                .h_full()
                .radius(1.0)
                .fill(p.accent_fill)
                .looping(LoopSpec::slide(1.3, [-1.0, 0.0], [2.8, 0.0]).easing(Easing::LINEAR)),
        )
}

pub fn app_avatar(letter: &str, app_name: &str, size: f32, p: &Palette) -> El {
    el().size(size, size)
        .radius(if size >= 32.0 { 9.0 } else { R_SM })
        .fill(p.app_badge_color(app_name))
        .border(1.0, Color::WHITE.alpha(0.14))
        .center()
        .child(
            text(letter)
                .font(sans(if size >= 32.0 { 13.0 } else { 10.0 }, 600.0))
                .color(p.app_badge_ink(app_name)),
        )
}

pub fn toast_card(s: &UiState, p: &Palette) -> Option<El> {
    let toast = s.app.toast.as_ref()?;
    let dot_color = match toast.level {
        ToastLevel::Info => p.info,
        ToastLevel::Success => p.good,
        ToastLevel::Warning => p.warn,
        ToastLevel::Error => p.bad,
    };
    let mut inner = col()
        .key("toast-card-body")
        .w_full()
        .padding(14.0)
        .gap(8.0)
        .radius(R_MD)
        .continuous_corners()
        .clip_rounded(R_MD)
        .child(
            row()
                .key("toast-header")
                .items_start()
                .gap(8.0)
                .child(el().size(7.0, 7.0).mt(5.5).radius(3.5).fill(dot_color))
                .child(
                    text(&toast.title)
                        .key("toast-title")
                        .font(sans(13.0, 500.0).lh(18.0))
                        .color(p.ink)
                        .grow(1.0)
                        .min_w(0.0)
                        .wrap(),
                )
                .child(
                    el().key("toast-close")
                        .role("button")
                        .label("关闭提示")
                        .size(22.0, 22.0)
                        .radius(5.0)
                        .hover(p.nav_hover)
                        .cursor(Cursor::Pointer)
                        .center()
                        .on_press(|st: &mut UiState| {
                            st.app.toast = None;
                            st.app.toast_details_open = false;
                            st.toast_shown_at = None;
                        })
                        .child(icon(&icons::CLOSE, 12.0).color(p.ink2)),
                ),
        );
    if let Some(summary) = &toast.summary {
        inner = inner.child(
            text(summary)
                .key("toast-summary")
                .font(sans(12.0, 400.0).lh(17.0))
                .color(p.ink2)
                .w_full()
                .min_w(0.0)
                .wrap()
                .transition(Transition::none()),
        );
    }
    if let Some(detail) = &toast.detail {
        if s.app.toast_details_open {
            let copy_text = detail.clone();
            inner = inner
                .child(
                    el().key("toast-detail-box")
                        .w_full()
                        .padding(8.0)
                        .radius(6.0)
                        .continuous_corners()
                        .fill(p.field_bg)
                        .border(1.0, p.line)
                        .transition(Transition::none())
                        .child(
                            text(detail)
                                .key("toast-detail-text")
                                .font(mono(11.0, 400.0).lh(15.0))
                                .color(p.ink2)
                                .w_full()
                                .min_w(0.0)
                                .wrap(),
                        ),
                )
                .child(
                    row()
                        .key("toast-actions")
                        .w_full()
                        .justify_between()
                        .items_center()
                        .gap(8.0)
                        .transition(Transition::none())
                        .child(
                            el().key("toast-actions-spacer")
                                .grow(1.0)
                                .transition(Transition::none()),
                        )
                        .child(
                            el().key("toast-copy")
                                .px(6.0)
                                .py(2.0)
                                .radius(4.0)
                                .hover(p.nav_hover)
                                .cursor(Cursor::Pointer)
                                .transition(Transition::none())
                                .on_press_tx(move |_: &mut UiState, tx| {
                                    tx.copy(copy_text.clone());
                                })
                                .child(text("复制详情").font(sans(11.0, 500.0)).color(p.ink2)),
                        )
                        .child(
                            el().key("toast-collapse")
                                .px(6.0)
                                .py(2.0)
                                .radius(4.0)
                                .hover(p.nav_hover)
                                .cursor(Cursor::Pointer)
                                .transition(Transition::none())
                                .on_press_tx(|st: &mut UiState, tx| {
                                    st.app.toast_details_open = false;
                                    tx.instant();
                                })
                                .child(text("收起").font(sans(11.0, 500.0)).color(p.accent)),
                        ),
                );
        } else {
            let hint = if toast.summary.is_some() {
                "技术诊断信息"
            } else {
                "点击右侧「详情」查看原始诊断信息"
            };
            inner = inner.child(
                row()
                    .key("toast-actions")
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap(8.0)
                    .transition(Transition::none())
                    .child(
                        text(hint)
                            .key("toast-hint")
                            .font(sans(11.0, 400.0))
                            .color(p.ink3)
                            .grow(1.0)
                            .min_w(0.0)
                            .transition(Transition::none()),
                    )
                    .child(
                        el().key("toast-more")
                            .px(6.0)
                            .py(2.0)
                            .radius(4.0)
                            .hover(p.nav_hover)
                            .cursor(Cursor::Pointer)
                            .transition(Transition::none())
                            .on_press_tx(|st: &mut UiState, tx| {
                                st.app.toast_details_open = true;
                                tx.instant();
                            })
                            .child(text("详情").font(sans(11.0, 500.0)).color(p.accent)),
                    ),
            );
        }
    }
    Some(
        el().key("toast-card")
            .w(380.0)
            .radius(R_MD)
            .continuous_corners()
            .backdrop_blur(14.0)
            .fill(p.pop.alpha(if p.dark { 0.88 } else { 0.92 }))
            .border(1.0, p.line2)
            .shadow(10.0, 28.0, p.shadow_color(if p.dark { 0.55 } else { 0.20 }))
            .transition(
                Transition::offset(0.0, 14.0)
                    .combined(Transition::opacity())
                    .springs(motion::OVERLAY_SPRINGS),
            )
            .child(inner),
    )
}

pub fn sysproxy_takeover_card(s: &UiState, p: &Palette) -> Option<El> {
    let prompt = s.app.sysproxy_takeover.as_ref()?;
    Some(
        col()
            .key("sysproxy-takeover-card")
            .w(400.0)
            .padding(14.0)
            .gap(10.0)
            .radius(R_MD)
            .continuous_corners()
            .backdrop_blur(14.0)
            .fill(p.pop.alpha(if p.dark { 0.88 } else { 0.92 }))
            .border(1.0, p.warn.alpha(0.55))
            .shadow(10.0, 28.0, p.shadow_color(if p.dark { 0.55 } else { 0.20 }))
            .transition(
                Transition::scale(0.96)
                    .combined(Transition::opacity())
                    .springs(motion::OVERLAY_SPRINGS),
            )
            .child(
                row()
                    .w_full()
                    .items_center()
                    .gap(8.0)
                    .child(el().size(7.0, 7.0).radius(3.5).fill(p.warn))
                    .child(
                        text(prompt.title())
                            .font(sans(13.0, 600.0))
                            .color(p.ink)
                            .grow(1.0)
                            .min_w(0.0),
                    )
                    .child(
                        el().key("sysproxy-takeover-close")
                            .role("button")
                            .label("关闭提示")
                            .size(22.0, 22.0)
                            .radius(5.0)
                            .hover(p.nav_hover)
                            .cursor(Cursor::Pointer)
                            .center()
                            .on_press(|st: &mut UiState| st.dismiss_sysproxy_takeover())
                            .child(icon(&icons::CLOSE, 12.0).color(p.ink2)),
                    ),
            )
            .child(
                text(prompt.summary())
                    .font(sans(12.0, 400.0).lh(18.0))
                    .color(p.ink2)
                    .w_full()
                    .min_w(0.0)
                    .wrap(),
            )
            .child(
                row()
                    .w_full()
                    .justify_end()
                    .items_center()
                    .gap(8.0)
                    .child(button_tonal(
                        "sysproxy-takeover-cancel",
                        None,
                        "取消",
                        p,
                        UiState::dismiss_sysproxy_takeover,
                    ))
                    .child(button_primary(
                        "sysproxy-takeover-confirm",
                        None,
                        "仍然接管",
                        p,
                        UiState::confirm_sysproxy_takeover,
                    )),
            ),
    )
}
