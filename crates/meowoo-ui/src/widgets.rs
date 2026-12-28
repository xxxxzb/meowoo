//! Reusable switches, segmented controls, pills,
//! signal meters, search boxes, buttons, and error toasts.

use std::sync::{Arc, OnceLock};

use crate::layout::{
    ElementExt, bottom_row, dot, flex_col, full_row, inline_row, split_row, stack, styled_text,
};
use meowoo_model::{
    AppUpdateStatus, OutboundMode, ResolvedUsageView, ToastLevel, UsageSourceState,
    api::DelayStatus,
};
use rune::{
    Color, Cursor, Easing, El, Icon, ImageCache, LoopSpec, Pixels, TextEdit, TextStyle, Transition,
    col, el, icon, row, text_input,
};

use crate::icons;
use crate::state::UiState;
use crate::theme::{Palette, R_MD, R_SM, mono, motion, sans};

const BRAND_LOGO_RGBA: &[u8; 256 * 256 * 4] =
    include_bytes!(concat!(env!("OUT_DIR"), "/brand.rgba"));

fn brand_logo_pixels(device_px: f32) -> &'static Pixels {
    static LOGO: [OnceLock<Pixels>; 3] = [const { OnceLock::new() }; 3];
    let (idx, side, bytes): (usize, u32, &[u8]) = match device_px {
        _ if device_px > 16.0 && device_px <= 32.0 => (
            0,
            32,
            include_bytes!(concat!(env!("OUT_DIR"), "/brand-32.rgba")),
        ),
        _ if device_px > 32.0 && device_px <= 64.0 => (
            1,
            64,
            include_bytes!(concat!(env!("OUT_DIR"), "/brand-64.rgba")),
        ),
        _ => (2, 256, BRAND_LOGO_RGBA),
    };
    LOGO[idx].get_or_init(|| {
        let (done, ready) = std::sync::mpsc::sync_channel(1);
        let image = ImageCache::new(Arc::new(move || {
            let _ = done.send(());
        }))
        .rgba(side, side, bytes);
        let _ = ready.recv();
        image.pixels().clone()
    })
}

pub fn brand_mark(size: f32, scale: f32) -> El {
    el().size(size, size)
        .pixels(brand_logo_pixels(size * scale))
}

#[derive(Clone, Copy)]
pub(crate) struct PendingUpdate<'a> {
    pub version: &'a str,
    pub manual_url: Option<&'a str>,
}

pub(crate) fn pending_update(status: &AppUpdateStatus) -> Option<PendingUpdate<'_>> {
    let version = status.actionable_version()?;
    let manual_url = match status {
        AppUpdateStatus::ManualDownloadRequired { release_url, .. } => Some(release_url.as_str()),
        _ => None,
    };
    Some(PendingUpdate {
        version,
        manual_url,
    })
}

pub(crate) fn disclosure_icon(expanded: bool) -> &'static Icon {
    if expanded {
        &icons::CHEVRON_DOWN
    } else {
        &icons::CHEVRON_RIGHT
    }
}

pub fn switch_control(
    key: impl Into<String>,
    on: bool,
    compact: bool,
    p: &Palette,
    on_press: impl Fn(&mut UiState) + 'static,
) -> El {
    switch_track(key, on, compact, p, true)
        .motion(motion::CONTROL)
        .press_scale(0.95)
        .cursor(Cursor::Pointer)
        .on_press(on_press)
}

pub(crate) fn locked_rule_switch(key: String, on: bool, reason: &'static str, p: &Palette) -> El {
    switch_track(key, on, true, p, false)
        .label(reason)
        .opacity(0.45)
}

fn switch_track(
    key: impl Into<String>,
    on: bool,
    compact: bool,
    p: &Palette,
    animated: bool,
) -> El {
    let (w, h, knob) = if compact {
        (26.0, 15.0, 11.0)
    } else {
        (32.0, 18.0, 14.0)
    };
    let left = if on { w - knob - 2.0 } else { 2.0 };
    let knob = dot(knob, if on { p.knob_on } else { p.knob })
        .key("knob")
        .absolute(left, 2.0)
        .shadow(1.0, 2.0, p.shadow_color(0.28))
        .a11y_hidden();
    el().key(key)
        .role("switch")
        .checked(on)
        .size(w, h)
        .radius(h * 0.5)
        .fill(if on { p.accent_fill } else { p.switch_off })
        .child(if animated {
            knob.motion(motion::CONTROL)
        } else {
            knob
        })
}

impl Palette {
    pub(crate) fn exit_header(
        &self,
        gap: f32,
        badge: &str,
        active: bool,
        name: El,
        detail: El,
        delay: Option<u16>,
    ) -> El {
        full_row(gap)
            .child(country_badge_box(badge, active, true, self))
            .child(flex_col(2.0).child(name).child(detail))
            .children(delay.map(|ms| {
                let (fg, _, bg, _) = self.latency(ms);
                pill(format!("{ms} ms"), fg, bg, true)
            }))
    }

    pub(crate) fn success_badge(&self, label: impl Into<String>) -> El {
        pill(label, self.good_ink, self.good_soft, false)
    }

    pub(crate) fn warning_badge(&self, label: impl Into<String>) -> El {
        pill(label, self.warn_ink, self.warn_soft, false)
    }

    pub(crate) fn icon_button(
        &self,
        key: impl Into<String>,
        label: impl Into<String>,
        size: f32,
    ) -> El {
        self.nav_button(key, label, size).w(size)
    }

    pub(crate) fn nav_button(
        &self,
        key: impl Into<String>,
        label: impl Into<String>,
        size: f32,
    ) -> El {
        el().key(key)
            .role("button")
            .label(label)
            .h(size)
            .radius(size * 0.25)
            .hover(self.nav_hover)
            .cursor(Cursor::Pointer)
            .center()
    }

    pub(crate) fn segments<K: Into<String>, T: Copy + PartialEq + 'static, const N: usize>(
        &self,
        scope: &str,
        current: T,
        options: [(K, &'static str, T); N],
        select: impl Fn(&mut UiState, T) + Copy + 'static,
    ) -> El {
        let active_idx = options.iter().position(|(_, _, value)| *value == current);
        let cell = |idx| {
            el().grid_cell(idx)
                .h(26.0)
                .rounded(6.0)
                .motion(motion::CONTROL)
        };
        let mut root = row()
            .key(scope)
            .equal_columns(N.max(1))
            .padding(2.0)
            .rounded_frame(8.0, self.seg_bg, self.line);
        if let Some(sel) = active_idx {
            // Persistent indicator in the active grid cell paints under all segment labels so it
            // glides cleanly on `motion::CONTROL` with zero text occlusion or duplicate labels.
            let shadow = self.shadow_color(if self.dark { 0.35 } else { 0.14 });
            root = root.child(
                cell(sel)
                    .key("seg-indicator")
                    .fill(self.seg_on)
                    .shadow(1.0, 2.0, shadow)
                    .lead(motion::LEAD_FAST, motion::CONTROL)
                    .width_leads()
                    .a11y_hidden(),
            );
        }
        for (idx, (key, label, value)) in options.into_iter().enumerate() {
            let active = current == value;
            let mut button = cell(idx)
                .key(key)
                .px(12.0)
                .center()
                .pressable(0.97)
                .on_press(move |st: &mut UiState| select(st, value))
                .child(self.choice_label(label, active));
            if !active {
                button = button.hover(self.nav_hover);
            }
            root = root.child(button);
        }
        root
    }

    fn choice_label(&self, label: &str, active: bool) -> El {
        self.label(label)
            .color(if active { self.ink } else { self.ink2 })
    }
}

pub(crate) fn mode_switch(mode: OutboundMode, menu: bool, p: &Palette) -> El {
    let (scope, keys) = if menu {
        (
            "menubar:mode-seg",
            ["mb-mode-rule", "mb-mode-global", "mb-mode-direct"],
        )
    } else {
        ("main:mode-seg", ["tb-rule", "tb-global", "tb-direct"])
    };
    let modes = OutboundMode::ALL;
    let options = std::array::from_fn::<_, 3, _>(|i| (keys[i], modes[i].label(), modes[i]));
    p.segments(scope, mode, options, UiState::set_mode)
}

pub fn pill(label: impl Into<String>, fg: Color, bg: Color, is_mono: bool) -> El {
    let font = if is_mono { mono } else { sans };
    el().h(22.0)
        .px(8.0)
        .radius(11.0)
        .fill(bg)
        .center()
        .child(styled_text(label, font(11.0, 500.0), fg))
}

#[must_use]
pub fn usage_source_badge_colors(usage: &ResolvedUsageView, p: &Palette) -> (Color, Color) {
    match usage.source_state {
        UsageSourceState::Unconfigured => (p.ink2, p.tag_bg),
        _ if usage.is_manual_calibrated() => (p.accent_text, p.accent_soft),
        _ if usage.is_sync_degraded() => (p.warn_ink, p.warn_soft),
        UsageSourceState::ProviderData => (p.good_ink, p.good_soft),
        UsageSourceState::LocalEstimate => (p.info_ink, p.info_soft),
    }
}

pub fn tag(label: impl Into<String>, p: &Palette) -> El {
    el().h(20.0)
        .px(6.0)
        .framed(5.0, p.tag_bg, p.line)
        .center()
        .child(p.small(label))
}

pub fn country_badge_box(code: &str, accented: bool, large: bool, p: &Palette) -> El {
    let (w, h, fs, r) = if large {
        (36.0, 26.0, 12.0, 6.0)
    } else {
        (26.0, 18.0, 10.0, 4.0)
    };
    let (fill, border, ink) = if accented {
        (p.accent_soft, p.accent_line, p.accent_text)
    } else {
        (p.tag_bg, p.line2, p.ink2)
    };
    el().size(w, h)
        .framed(r, fill, border)
        .center()
        .child(styled_text(code, mono(fs, 600.0), ink))
}

pub(crate) enum ButtonStyle {
    Primary,
    Tonal,
    Ghost(bool),
    Danger,
}

use ButtonStyle::*;

macro_rules! text_buttons {
    ($($name:ident => $style:ident),*) => {
        $(
            pub(crate) fn $name(
                &self,
                key: impl Into<String>,
                label: &str,
                action: impl Fn(&mut UiState) + 'static,
            ) -> El {
                self.render_button(key, $style, None, label, ButtonState::Ready, action)
            }
        )*
    };
}

impl Palette {
    pub(crate) fn button(
        &self,
        key: impl Into<String>,
        style: ButtonStyle,
        icon: &'static Icon,
        label: &str,
        action: impl Fn(&mut UiState) + 'static,
    ) -> El {
        self.render_button(key, style, Some(icon), label, ButtonState::Ready, action)
    }

    pub(crate) fn render_button(
        &self,
        key: impl Into<String>,
        style: ButtonStyle,
        ic: Option<&'static Icon>,
        label: &str,
        state: ButtonState,
        on_press: impl Fn(&mut UiState) + 'static,
    ) -> El {
        let p = self;
        let base = el().key(key).h(28.0).rounded(7.0).center();
        let (base, fg, hover) = match style {
            Primary => (base.px(12.0).fill(p.accent_fill), p.accent_ink, p.accent_2),
            Tonal => (
                base.px(12.0).fill(p.tag_bg).border(1.0, p.line2),
                p.ink,
                p.nav_active,
            ),
            Ghost(true) => (
                base.px(10.0).fill(p.accent_soft).border(1.0, p.accent_line),
                p.accent_text,
                p.nav_hover,
            ),
            Ghost(false) => (base.px(10.0), p.ink2, p.nav_hover),
            Danger => (base.px(10.0), p.bad_ink, p.nav_hover),
        };
        let glyph = ic.map(|ic| {
            let color = if matches!(style, Tonal) { p.ink2 } else { fg };
            let glyph = icon(ic, 14.0).color(color);
            if matches!(state, ButtonState::Busy) {
                glyph.looping(LoopSpec::rotation(0.95))
            } else {
                glyph
            }
        });
        let content = inline_row(6.0)
            .children(glyph)
            .child(p.label(label).color(fg));
        let btn = base.child(content);
        match state {
            ButtonState::Ready => btn.hover(hover).pressable(0.97).on_press(on_press),
            ButtonState::Busy => btn.opacity(0.75),
            ButtonState::Disabled => btn.opacity(0.55),
        }
    }

    pub(crate) fn ghost(
        &self,
        key: impl Into<String>,
        label: &str,
        active: bool,
        action: impl Fn(&mut UiState) + 'static,
    ) -> El {
        self.render_button(key, Ghost(active), None, label, ButtonState::Ready, action)
    }

    text_buttons!(primary => Primary, tonal => Tonal, danger => Danger);

    pub(crate) fn delay_button(
        &self,
        key: &str,
        style: ButtonStyle,
        label: &str,
        testing: bool,
        disabled: bool,
        action: impl Fn(&mut UiState) + 'static,
    ) -> El {
        let (ic, label) = if testing {
            (&icons::REFRESH, "测速中")
        } else {
            (&icons::BOLT, label)
        };
        let state = ButtonState::new(testing, disabled);
        self.render_button(key, style, Some(ic), label, state, action)
    }

    pub(crate) fn submit(
        &self,
        key: &str,
        label: &str,
        busy_label: &str,
        busy: bool,
        action: fn(&mut UiState),
    ) -> El {
        let state = ButtonState::new(busy, false);
        let icon = busy.then_some(&icons::REFRESH);
        let text = if busy { busy_label } else { label };
        self.render_button(key, Primary, icon, text, state, action)
    }
}
pub(crate) enum ButtonState {
    Ready,
    Busy,
    Disabled,
}

impl ButtonState {
    pub(crate) fn new(busy: bool, disabled: bool) -> Self {
        match (busy, disabled) {
            (true, _) => Self::Busy,
            (false, true) => Self::Disabled,
            (false, false) => Self::Ready,
        }
    }
}

pub fn chip(
    key: impl Into<String>,
    label: &str,
    count: Option<usize>,
    active: bool,
    p: &Palette,
    on_press: impl Fn(&mut UiState) + 'static,
) -> El {
    let content = inline_row(6.0)
        .shrink()
        .child(p.choice_label(label, active).shrink().truncate())
        .children(count.map(|c| p.mono_caption(c.to_string())));
    let (fill, border) = if active {
        (p.chip_bg, p.line3)
    } else {
        (Color::TRANSPARENT, p.line2)
    };
    el().key(key)
        .h(26.0)
        .px(10.0)
        .rounded_frame(13.0, fill, border)
        .hover(p.nav_hover)
        .pressable(0.97)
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

#[derive(Clone, Copy)]
pub(crate) struct SearchField {
    pub key: &'static str,
    edit: fn(&mut UiState) -> &mut TextEdit,
    changed: fn(&mut UiState),
}

impl SearchField {
    const fn new(key: &'static str, edit: fn(&mut UiState) -> &mut TextEdit) -> Self {
        Self {
            key,
            edit,
            changed: |_| {},
        }
    }
    pub const PROXIES: Self = Self::new("px-search", |s| &mut s.proxy.search);
    pub const CHAINS: Self = Self::new("chain-search", |s| &mut s.chain_search);
    pub const RULES: Self = Self::new("rule-search", |s| &mut s.rules.search);
    pub const LOGS: Self = Self::new("log-search", |s| &mut s.logs.search);
    pub const CONNECTIONS: Self = Self {
        changed: |s| s.connections.confirm = None,
        ..Self::new("cx-search", |s| &mut s.connections.search)
    };
    pub const DNS: Self = Self {
        changed: |s| s.dns.limit = crate::pages::dns::RECORD_PAGE_SIZE,
        ..Self::new("dns-search", |s| &mut s.dns.search)
    };

    pub(crate) fn clear(self, st: &mut UiState) {
        (self.edit)(st).clear();
        (self.changed)(st);
    }

    pub fn render(self, edit: &TextEdit, placeholder: &str, width: f32, p: &Palette) -> El {
        let key = self.key;
        inline_row(8.0)
            .h(28.0)
            .w(width)
            .px(10.0)
            .rounded_frame(7.0, p.field_surface(), p.line)
            .clip_rounded(7.0)
            .focus_within_ring(2.5, 1.0, p.focus_ring_color())
            .child(icon(&icons::SEARCH, 13.0).color(p.ink3))
            .child(
                themed_text_input(edit, sans(12.0, 400.0), p)
                    .key(key)
                    .single_line()
                    .grow(1.0)
                    .shrink()
                    .placeholder(placeholder, p.ink3)
                    .on_edit(self.edit)
                    .on_input_change(move |s: &mut UiState, _| (self.changed)(s)),
            )
            .child(if edit.text.is_empty() {
                el().insets(5.0, 1.0)
                    .radius(4.0)
                    .border(1.0, p.line2)
                    .child(styled_text("⌘F", mono(10.0, 400.0), p.ink3))
            } else {
                p.icon_button(format!("{key}-clear"), "清除搜索", 22.0)
                    .radius(11.0)
                    .child(icon(&icons::CLOSE, 16.0).color(p.ink2))
                    .on_press_tx(move |st: &mut UiState, tx| {
                        self.clear(st);
                        tx.focus(key, true);
                    })
            })
    }
}
/// Formats a trimmed search keyword in CJK corner quotes, capping very long queries so
/// centered empty-state copy cannot overflow narrow viewports.
#[must_use]
pub fn quoted_search_filter(trimmed: &str) -> String {
    const MAX_PREVIEW_CHARS: usize = 24;
    if let Some((end, _)) = trimmed.char_indices().nth(MAX_PREVIEW_CHARS) {
        let preview = &trimmed[..end];
        format!("「{preview}…」")
    } else {
        format!("「{trimmed}」")
    }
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
            let (tc, bc, _, bars) = p.latency(ms);
            (format!("{ms} ms"), tc, bc, bars)
        }
    };

    let bars = [4.0, 6.0, 8.0, 10.0].into_iter().enumerate().map(|(i, h)| {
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
    });

    inline_row(8.0)
        .child(styled_text(label, mono(12.0, 400.0), text_color))
        .child(bottom_row(2.0).h(10.0).children(bars))
}

fn progress_color(muted: bool, p: &Palette) -> Color {
    if muted {
        p.ink3.alpha(0.55)
    } else {
        p.accent_fill
    }
}

pub fn progress_bar(ratio: f32, width: f32, muted: bool, p: &Palette) -> El {
    let clamped = ratio.clamp(0.0, 1.0);
    let fill_w = (width * clamped).max(if clamped > 0.0 { 2.0 } else { 0.0 });
    let fill = bar(4.0, progress_color(muted, p))
        .w(fill_w)
        .motion(motion::SURFACE);
    bar(4.0, p.bar_track).w(width).child(fill)
}

fn bar(height: f32, color: Color) -> El {
    el().h(height).radius(height * 0.5).fill(color)
}

/// Full-width fluid progress bar that scales cleanly to its container at any window size.
pub fn progress_bar_fluid(ratio: f32, muted: bool, p: &Palette) -> El {
    progress_bar_fluid_colored(ratio, progress_color(muted, p), p)
}

/// Full-width fluid progress bar tinted with a specific semantic slot color (used for rule hits).
pub fn progress_bar_fluid_colored(ratio: f32, fill_color: Color, p: &Palette) -> El {
    fluid_bar(ratio, fill_color, 4.0, true, p)
}

pub(crate) fn fluid_bar(ratio: f32, color: Color, height: f32, animated: bool, p: &Palette) -> El {
    let clamped = ratio.clamp(0.0, 1.0);
    let mut track = bar(height, p.bar_track).w_full();
    if clamped > 0.0 {
        let fill = bar(height, color).w_frac(clamped.max(0.015));
        track = track.child(if animated {
            fill.motion(motion::SURFACE)
        } else {
            fill
        });
    }
    track
}

/// Sleek 2pt indeterminate light-sweep bar for active background probes, syncs, and update checks.
pub fn shimmer_bar(key: impl Into<String>, p: &Palette) -> El {
    bar(2.0, p.bar_track)
        .full_width(key)
        .clip_rounded(1.0)
        .child(
            el().w_frac(0.36)
                .h_full()
                .radius(1.0)
                .fill(p.accent_fill)
                .looping(LoopSpec::slide(1.3, [-1.0, 0.0], [2.8, 0.0]).easing(Easing::LINEAR)),
        )
}

pub fn app_avatar(letter: &str, app_name: &str, size: f32, p: &Palette) -> El {
    let (bg, ink) = p.app_badge_pair(app_name);
    let (radius, font_size) = if size >= 32.0 {
        (9.0, 13.0)
    } else {
        (R_SM, 10.0)
    };
    el().size(size, size)
        .framed(radius, bg, Color::WHITE.alpha(0.14))
        .center()
        .child(styled_text(letter, sans(font_size, 600.0), ink))
}

fn notice_close(key: &str, p: &Palette, close: fn(&mut UiState)) -> El {
    p.icon_button(key, "关闭提示", 22.0)
        .radius(5.0)
        .on_press(close)
        .child(icon(&icons::CLOSE, 12.0).color(p.ink2))
}

pub fn toast_card(s: &UiState, p: &Palette) -> Option<El> {
    let toast = s.app.toast.as_ref()?;
    let dot_color = match toast.level {
        ToastLevel::Info => p.info,
        ToastLevel::Success => p.good,
        ToastLevel::Warning => p.warn,
        ToastLevel::Error => p.bad,
    };
    let title = styled_text(&toast.title, sans(13.0, 500.0).lh(18.0), p.ink);
    let header = row().key("toast-header").items_start().gap(8.0).children([
        dot(7.0, dot_color).mt(5.5),
        title.key("toast-title").flexible().wrap(),
        notice_close("toast-close", p, UiState::dismiss_toast),
    ]);
    let mut inner = stack(8.0)
        .key("toast-card-body")
        .padding(14.0)
        .rounded(R_MD)
        .clip_rounded(R_MD)
        .child(header);
    let fixed = |key: &str, item: El| item.key(key).transition(Transition::none());
    if let Some(summary) = &toast.summary {
        let text = styled_text(summary, sans(12.0, 400.0).lh(17.0), p.ink2);
        inner = inner.child(fixed("toast-summary", text.paragraph()));
    }
    if let Some(detail) = &toast.detail {
        let action = |key: &str, label: &str, color| {
            fixed(key, el())
                .insets(6.0, 2.0)
                .radius(4.0)
                .hover(p.nav_hover)
                .cursor(Cursor::Pointer)
                .child(styled_text(label, sans(11.0, 500.0), color))
        };
        let mut actions = fixed("toast-actions", split_row(8.0));
        if s.toast_details_open {
            let copy_text = detail.clone();
            let text = styled_text(detail, mono(11.0, 400.0).lh(15.0), p.ink2);
            let body = el()
                .w_full()
                .padding(8.0)
                .rounded_frame(6.0, p.field_bg, p.line);
            inner = inner.child(
                fixed("toast-detail-box", body).child(text.key("toast-detail-text").paragraph()),
            );
            actions = actions
                .child(fixed("toast-actions-spacer", el().grow(1.0)))
                .child(
                    action("toast-copy", "复制详情", p.ink2)
                        .on_press_tx(move |_: &mut UiState, tx| tx.copy(copy_text.clone())),
                );
        } else {
            let hint = if toast.summary.is_some() {
                "技术诊断信息"
            } else {
                "点击右侧「详情」查看原始诊断信息"
            };
            actions = actions.child(fixed("toast-hint", p.caption(hint).flexible()));
        }
        let open = !s.toast_details_open;
        let (key, label) = if open {
            ("toast-more", "详情")
        } else {
            ("toast-collapse", "收起")
        };
        inner = inner.child(actions.child(action(key, label, p.accent).on_press_tx(
            move |st: &mut UiState, tx| {
                st.toast_details_open = open;
                tx.instant();
            },
        )));
    }
    Some(
        notice_surface(
            el().key("toast-card").w(380.0),
            p.line2,
            Transition::offset(0.0, 14.0),
            p,
        )
        .child(inner),
    )
}

fn notice_surface(base: El, border: Color, entrance: Transition, p: &Palette) -> El {
    let fill = p.pop.alpha(if p.dark { 0.88 } else { 0.92 });
    base.rounded_frame(R_MD, fill, border)
        .backdrop_blur(14.0)
        .shadow(10.0, 28.0, p.shadow_color(if p.dark { 0.55 } else { 0.20 }))
        .transition(crate::layout::overlay_transition(entrance))
}

pub fn sysproxy_takeover_card(s: &UiState, p: &Palette) -> Option<El> {
    let prompt = s.app.sysproxy_takeover.as_ref()?;
    let card = col()
        .key("sysproxy-takeover-card")
        .w(400.0)
        .padding(14.0)
        .gap(10.0);
    let card = notice_surface(card, p.warn.alpha(0.55), Transition::scale(0.96), p);
    Some(takeover_content(card, prompt, false, p))
}

pub(crate) fn takeover_content(
    card: El,
    prompt: &meowoo_model::SystemProxyTakeoverPrompt,
    compact: bool,
    p: &Palette,
) -> El {
    let (prefix, size, title_size, body) = if compact {
        ("mb-", 6.0, 12.0, sans(11.5, 400.0).lh(17.0))
    } else {
        ("", 7.0, 13.0, sans(12.0, 400.0).lh(18.0))
    };
    let mut header = full_row(size + 1.0)
        .child(dot(size, p.warn))
        .child(styled_text(prompt.title(), sans(title_size, 600.0), p.ink).flexible());
    if !compact {
        header = header.child(notice_close(
            "sysproxy-takeover-close",
            p,
            UiState::dismiss_sysproxy_takeover,
        ));
    }
    let cancel = [prefix, "sysproxy-takeover-cancel"].concat();
    let confirm = [prefix, "sysproxy-takeover-confirm"].concat();
    let actions = full_row(8.0)
        .justify_end()
        .child(p.tonal(cancel, "取消", UiState::dismiss_sysproxy_takeover))
        .child(p.primary(confirm, "仍然接管", UiState::confirm_sysproxy_takeover));
    card.child(header)
        .child(styled_text(prompt.summary(), body, p.ink2).paragraph())
        .child(actions)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime};

    #[test]
    fn search_clear_returns_keyboard_focus_to_the_matching_editor_only() {
        fn view(s: &UiState, _: &mut rune::Cx<UiState>) -> El {
            let p = Palette::light();
            let inputs = [
                (SearchField::PROXIES, &s.proxy.search),
                (SearchField::CHAINS, &s.chain_search),
                (SearchField::RULES, &s.rules.search),
                (SearchField::LOGS, &s.logs.search),
                (SearchField::CONNECTIONS, &s.connections.search),
                (SearchField::DNS, &s.dns.search),
            ];
            stack(4.0).children(inputs.map(|(field, edit)| field.render(edit, "", 230.0, &p)))
        }

        let mut state = UiState::new(Default::default(), None);
        state.connections.confirm = Some((vec!["pending".into()], 1));
        state.dns.limit = usize::MAX;
        let keys = [
            "px-search",
            "chain-search",
            "rule-search",
            "log-search",
            "cx-search",
            "dns-search",
        ];
        for edit in [
            &mut state.proxy.search,
            &mut state.chain_search,
            &mut state.rules.search,
            &mut state.logs.search,
            &mut state.connections.search,
            &mut state.dns.search,
        ] {
            edit.replace_text("draft");
        }
        let mut rt = Runtime::new(state, view, (300.0, 300.0), Env::new(false, 2.0));
        rt.frame(0.0);
        for (index, key) in keys.iter().enumerate() {
            let time = (index + 1) as f64;
            let (x, y) = rt.find(&format!("{key}-clear")).unwrap();
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(time);
            rt.key(rune::KeyEvent {
                key: rune::Key::Text((*key).into()),
                mods: Default::default(),
            });
            rt.frame(time + 0.01);
            let s = &rt.state;
            let edits = [
                &s.proxy.search,
                &s.chain_search,
                &s.rules.search,
                &s.logs.search,
                &s.connections.search,
                &s.dns.search,
            ];
            for (i, edit) in edits.iter().enumerate() {
                assert_eq!(edit.text, if i <= index { keys[i] } else { "draft" });
                assert_eq!(edit.focused, i == index);
            }
            assert_eq!(s.connections.confirm.is_some(), index < 4);
            assert_eq!(
                s.dns.limit,
                if index < 5 {
                    usize::MAX
                } else {
                    crate::pages::dns::RECORD_PAGE_SIZE
                }
            );
        }
    }

    #[test]
    fn busy_and_disabled_buttons_keep_their_opacity_and_ignore_clicks() {
        fn view(_: &UiState, _: &mut rune::Cx<UiState>) -> El {
            let p = Palette::dark();
            let press = |ui: &mut UiState| ui.go(meowoo_model::Page::Settings);
            col()
                .child(p.render_button(
                    "busy",
                    Primary,
                    Some(&icons::PROXIES),
                    "Busy",
                    ButtonState::new(true, true),
                    press,
                ))
                .child(p.render_button(
                    "disabled",
                    Primary,
                    Some(&icons::PROXIES),
                    "Disabled",
                    ButtonState::new(false, true),
                    press,
                ))
                .child(p.render_button(
                    "loading",
                    Tonal,
                    Some(&icons::PROXIES),
                    "Loading",
                    ButtonState::new(true, false),
                    press,
                ))
                .child(p.render_button(
                    "ready",
                    Tonal,
                    Some(&icons::PROXIES),
                    "Ready",
                    ButtonState::new(false, false),
                    press,
                ))
        }
        let state = UiState::new(Default::default(), None);
        let mut rt = Runtime::new(state, view, (400.0, 300.0), Env::new(true, 2.0));
        rt.frame(0.0);
        for (index, (key, opacity)) in [
            ("busy", 0.75),
            ("disabled", 0.55),
            ("loading", 0.75),
            ("ready", 1.0),
        ]
        .into_iter()
        .enumerate()
        {
            let Some((_, actual)) = rt.presented(key) else {
                panic!("missing {key}")
            };
            assert!((actual - opacity).abs() < 0.01, "{key} opacity {actual}");
            let Some((x, y)) = rt.find(key) else {
                panic!("missing {key}")
            };
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame((index + 1) as f64 * 0.1);
            assert_eq!(
                rt.state.app.page == meowoo_model::Page::Settings,
                key == "ready",
                "{key}"
            );
        }
    }

    #[test]
    fn window_and_menu_share_the_correct_logo_level_across_display_scales() {
        for (scale, edge) in [(1.0, 32), (2.0, 64), (3.0, 256)] {
            let icon = brand_logo_pixels(26.0 * scale);
            assert!(std::ptr::eq(icon, brand_logo_pixels(28.0 * scale)));
            assert_eq!(icon.size(), (edge, edge));
        }
        for (px, side) in [
            (16.0, 256),
            (16.1, 32),
            (32.0, 32),
            (32.1, 64),
            (64.0, 64),
            (64.1, 256),
        ] {
            assert_eq!(brand_logo_pixels(px).size(), (side, side));
        }
    }

    #[test]
    fn window_and_menu_share_the_original_full_resolution_logo() {
        let pixels = brand_logo_pixels(256.0);
        assert!(std::ptr::eq(pixels, brand_logo_pixels(256.0)));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while pixels.size() == (0, 0) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(pixels.size(), (256, 256));
        let rgba = BRAND_LOGO_RGBA.as_chunks::<4>().0;
        assert!(rgba.iter().any(|p| p[3] == 255));
        assert!(rgba.iter().any(|p| p[3] == 0));
    }
}
