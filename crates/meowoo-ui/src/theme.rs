//! Unified dual-mode design tokens (Obsidian Slate Dark & Cool Porcelain Light with Iris Indigo
//! accent) backed by mathematical WCAG 2.1 contrast and typographic hierarchy gates.

use rune::color::srgb_decode as srgb_to_linear;
use rune::{Color, Family, Shadow, TextStyle};

pub const SIDEBAR_WIDTH: f32 = 224.0;
pub const TOOLBAR_HEIGHT: f32 = 52.0;
pub const DRAWER_WIDTH: f32 = 360.0;
pub const FLYOUT_WIDTH: f32 = 340.0;

pub const R_SM: f32 = 6.0;
pub const R_MD: f32 = 10.0;
pub const R_LG: f32 = 14.0;

/// Soft-clip edge fade widths (in points) for scrollable list viewports.
pub const LIST_FADE_TOP: f32 = 8.0;
pub const LIST_FADE_BOTTOM: f32 = 10.0;

/// Semantic critically damped (`bounce = 0.0`) motion springs tuned for macOS utility UI:
/// crisp response, smooth velocity-preserving retargeting, zero overshoot, and zero idle redraws.
pub mod motion {
    use rune::{Spring, SpringPair};

    /// Small interactive controls answering a click: segmented pills, switches, and active fills.
    pub const CONTROL: Spring = Spring::new(0.22, 0.0);
    /// Faster leading-edge spring paired with `CONTROL` for liquid segmented-pill stretch.
    pub const LEAD_FAST: Spring = Spring::new(0.16, 0.0);
    /// Active navigation indicator bar gliding smoothly between sidebar items.
    pub const INDICATOR: Spring = Spring::new(0.24, 0.0);
    /// Restrained surface/panel motion (drawer and panel-scale transitions).
    pub const SURFACE: Spring = Spring::new(0.26, 0.0);
    /// Fast hover-in / gentle hover-out feel for tactile buttons and cards.
    pub const HOVER_IN: Spring = Spring::new(0.14, 0.0);
    pub const HOVER_OUT: Spring = Spring::new(0.22, 0.0);
    /// Page content soft-blur crossfade springs (enter / exit).
    pub const PAGE_SPRINGS: SpringPair =
        SpringPair::new(Spring::new(0.24, 0.0), Spring::new(0.16, 0.0));
    /// Slide-over drawer springs (composed entrance, crisp dismissal).
    pub const DRAWER_SPRINGS: SpringPair =
        SpringPair::new(Spring::new(0.26, 0.0), Spring::new(0.18, 0.0));
    /// Modal, toast, and takeover notice springs.
    pub const OVERLAY_SPRINGS: SpringPair =
        SpringPair::new(Spring::new(0.24, 0.0), Spring::new(0.16, 0.0));
    /// Vector chart/ring path-drawing entrance springs (crisp draw-on settling well within 1s).
    pub const CHART_DRAW: SpringPair =
        SpringPair::new(Spring::new(0.32, 0.0), Spring::new(0.16, 0.0));
}

macro_rules! palette {
    (|$dark:ident, $color:ident, $opacity:ident|
        $($(#[$meta:meta])* $token:ident: $value:expr,)+
        @card_shadow: $shadow:expr
    ) => {
        #[derive(Clone, Copy, Debug)]
        pub struct Palette {
            pub dark: bool,
            $($(#[$meta])* pub $token: Color,)+
            pub card_shadow: Option<Shadow>,
            /// Whether the window uses native behind-window translucency.
            pub translucent: bool,
            /// Whether the palette matches the system appearance.
            pub appearance_matched: bool,
        }

        impl Palette {
            fn build($dark: bool) -> Self {
                let $color = |night, day| rgb(if $dark { night } else { day });
                let $opacity = |night, day| if $dark { night } else { day };
                $(let $token: Color = $value;)+
                Self {
                    dark: $dark,
                    $($token,)+
                    card_shadow: $shadow,
                    translucent: false,
                    appearance_matched: true,
                }
            }
        }
    };
}

palette! {
    |dark, color, opacity|
    ink: color(0xf1f3fa, 0x131622),
    ink2: color(0xbabfd4, 0x434a61),
    win: color(0x11141c, 0xf5f7fb),
    side_top: color(0x0c0e15, 0xeef0f6),
    side_bot: side_top,
    card_top: color(0x181c27, 0xffffff),
    card_bot: color(0x151822, 0xfcfdfe),
    card_hover: color(0x202535, 0xf2f5fa),
    pop: color(0x1c202d, 0xf8f9fc),
    pop_tile: color(0x232838, 0xffffff),
    pop_tile_hover: color(0x2b3145, 0xf4f6fb),
    field_bg: color(0x0d1017, 0xffffff),
    seg_bg: ink.alpha(0.05),
    seg_on: color(0x252b3c, 0xffffff),
    switch_off: color(0x30384c, 0xc8d0de),
    knob: color(0xc8cfe2, 0xffffff),
    knob_on: Color::WHITE,
    hl: if dark {
        ink.alpha(0.045)
    } else {
        Color::WHITE.alpha(0.94)
    },
    line: ink.alpha(0.075),
    line2: ink.alpha(opacity(0.13, 0.125)),
    line3: ink.alpha(opacity(0.21, 0.20)),
    /// Calibrated hairlines for dashed outlines, prominent fields, and step rings.
    dashed_line: color(0x6b7391, 0x8c95ab).alpha(opacity(0.42, 0.55)),
    field_line: color(0x565e7a, 0xb3bccf).alpha(opacity(0.62, 0.85)),
    step_line: color(0x6b7391, 0x848da3).alpha(opacity(0.50, 0.55)),
    nav_hover: ink.alpha(opacity(0.045, 0.04)),
    nav_active: ink.alpha(opacity(0.08, 0.065)),
    row_hover: ink.alpha(opacity(0.035, 0.03)),
    chip_bg: nav_active,
    tag_bg: ink.alpha(opacity(0.055, 0.045)),
    bar_track: ink.alpha(opacity(0.085, 0.07)),
    ink3: color(0x9198b2, 0x596178),
    accent: color(0x8d92ff, 0x4c4fd4),
    accent_fill: color(0x5b5fe0, 0x4c4fd4),
    accent_2: color(0x4e52cf, 0x3f42bf),
    accent_text: color(0xadb1ff, 0x3b3eb8),
    accent_ink: Color::WHITE,
    accent_soft: accent.alpha(opacity(0.12, 0.085)),
    accent_line: accent.alpha(opacity(0.38, 0.34)),
    up: color(0x4ec4b5, 0x168577),
    up_ink: ink2,
    good: color(0x3fca94, 0x16875d),
    good_ink: color(0x72e0b6, 0x0f6142),
    good_soft: good.alpha(opacity(0.13, 0.11)),
    warn: color(0xeab454, 0xb87212),
    warn_ink: color(0xf5cd82, 0x7c4a08),
    warn_soft: warn.alpha(opacity(0.13, 0.14)),
    bad: color(0xef7282, 0xcc3349),
    bad_ink: color(0xf79fa9, 0x9c1b30),
    bad_soft: bad.alpha(opacity(0.11, 0.10)),
    bad_row: bad.alpha(opacity(0.06, 0.05)),
    info: color(0x64a7fa, 0x2563d8),
    info_ink: color(0x96c5fc, 0x1b4bb0),
    info_soft: info.alpha(opacity(0.13, 0.10)),

    @card_shadow: (!dark).then(|| Shadow {
        x: 0.0,
        y: 2.0,
        blur: 8.0,
        spread: -3.0,
        color: ink.alpha(0.08),
        inset: false,
    })
}

#[cfg(test)]
fn linear_to_srgb(c: f32) -> f32 {
    let c = c.clamp(0.0, 1.0);
    if c <= 0.003_130_8 {
        12.92 * c
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    }
}

#[cfg(test)]
fn relative_luminance(c: Color) -> f32 {
    0.2126 * c.r + 0.7152 * c.g + 0.0722 * c.b
}

#[cfg(test)]
fn contrast_ratio(fg: Color, bg: Color) -> f32 {
    let l1 = relative_luminance(fg);
    let l2 = relative_luminance(bg);
    let (hi, lo) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
    (hi + 0.05) / (lo + 0.05)
}

fn rgb(hex: u32) -> Color {
    let [_, r, g, b] = hex.to_be_bytes();
    let linear = |v| srgb_to_linear(f32::from(v) / 255.0);
    Color {
        r: linear(r),
        g: linear(g),
        b: linear(b),
        a: 1.0,
    }
}

impl Palette {
    #[must_use]
    pub fn dark() -> Self {
        Self::for_mode(true)
    }

    #[must_use]
    pub fn light() -> Self {
        Self::for_mode(false)
    }

    #[must_use]
    pub fn for_mode(dark: bool) -> Self {
        use std::sync::LazyLock;
        static DARK: LazyLock<Palette> = LazyLock::new(|| Palette::build(true));
        static LIGHT: LazyLock<Palette> = LazyLock::new(|| Palette::build(false));
        if dark { *DARK } else { *LIGHT }
    }

    /// Selects a restrained semantic rule-hit bar color based on policy name.
    #[must_use]
    pub fn rule_hit_bar_color(&self, policy: &str, muted: bool, _row_idx: usize) -> Color {
        let contains = |query: &str| crate::search_for(query)(policy);
        if muted || policy.eq_ignore_ascii_case("DIRECT") {
            self.up
        } else if contains("REJECT") || contains("BLOCK") {
            self.bad
        } else {
            self.accent_fill
        }
    }

    /// Neutral shadow tint matching the active mode's darkest ink/crust base.
    #[must_use]
    pub fn shadow_color(&self, alpha: f32) -> Color {
        if self.dark { rgb(0x080a10) } else { self.ink }.alpha(alpha)
    }

    pub(crate) fn app_badge_pair(&self, app_name: &str) -> (Color, Color) {
        const COLORS: &[(&str, [(u32, u32); 2])] = &[
            ("chrome", [(0x1b2b44, 0x8ab8ff), (0xe6effd, 0x1f4fa8)]),
            ("safari", [(0x18303b, 0x7ad4e6), (0xe2f3f7, 0x126073)]),
            ("spotify", [(0x193127, 0x70dbab), (0xe3f5ec, 0x126644)]),
            ("telegram", [(0x182f42, 0x7ec8f8), (0xe3f1fc, 0x135c96)]),
            ("code", [(0x192e36, 0x6fd6c7), (0xe2f4f2, 0x11665c)]),
            ("slack", [(0x29213d, 0xc4a8ff), (0xefe9fc, 0x5531a8)]),
            ("discord", [(0x222544, 0xa3afff), (0xeaeefe, 0x3545b5)]),
            ("music", [(0x3a1e28, 0xf599a8), (0xfce8ec, 0xa61e37)]),
            ("steam", [(0x222838, 0xb6c2db), (0xebeff6, 0x3c485e)]),
        ];
        let pair = COLORS
            .iter()
            .find(|(name, _)| app_name.eq_ignore_ascii_case(name))
            .map_or([(0x222736, 0xa8b3cc), (0xeef1f7, 0x475269)], |(_, pair)| {
                *pair
            });
        let (bg, ink) = pair[usize::from(!self.dark)];
        (rgb(bg), rgb(ink))
    }

    pub(crate) fn latency(&self, ms: u16) -> (Color, Color, Color, usize) {
        match ms {
            0..100 => (self.good_ink, self.good, self.good_soft, 4),
            100..180 => (self.warn_ink, self.warn, self.warn_soft, 3),
            _ => (self.bad_ink, self.bad, self.bad_soft, 2),
        }
    }

    /// Theme accent caret color used by all text inputs.
    #[must_use]
    pub fn input_caret(&self) -> Color {
        self.accent
    }

    /// Translucent accent-family text selection highlight that stays clearly distinct from
    /// `field_bg` while keeping selected `ink` text WCAG AA readable across dark and light modes.
    #[must_use]
    pub fn input_selection(&self) -> Color {
        self.accent.alpha(if self.dark { 0.32 } else { 0.28 })
    }

    /// Soft accent outer focus ring for keyboard navigation and focused text inputs.
    #[must_use]
    pub fn focus_ring_color(&self) -> Color {
        self.accent.alpha(if self.dark { 0.48 } else { 0.36 })
    }

    /// Configures palette surfaces for native behind-window translucency while preserving
    /// legibility when a manual theme override opposes macOS system appearance.
    #[must_use]
    pub fn with_translucent(mut self, translucent: bool, appearance_matched: bool) -> Self {
        self.translucent = translucent;
        self.appearance_matched = appearance_matched;
        self
    }

    fn glass_alpha(&self, matched: (f32, f32), opposite: (f32, f32)) -> f32 {
        let (dark, light) = if self.appearance_matched {
            matched
        } else {
            opposite
        };
        if self.dark { dark } else { light }
    }

    #[must_use]
    pub fn sidebar_veil_alpha(&self) -> f32 {
        self.glass_alpha((0.42, 0.46), (0.78, 0.82))
    }

    #[must_use]
    pub fn toolbar_alpha(&self) -> f32 {
        if !self.translucent {
            return if self.dark { 0.86 } else { 0.90 };
        }
        self.glass_alpha((0.46, 0.54), (0.84, 0.88))
    }

    #[must_use]
    pub fn canvas_alpha(&self) -> f32 {
        self.glass_alpha((0.56, 0.64), (0.88, 0.90))
    }

    #[must_use]
    pub fn card_surface_colors(&self) -> (Color, Color) {
        if !self.translucent {
            return (self.card_top, self.card_bot);
        }
        let top = self.glass_alpha((0.50, 0.66), (0.90, 0.92));
        let bottom = self.glass_alpha((0.38, 0.54), (0.86, 0.88));
        (self.card_top.alpha(top), self.card_bot.alpha(bottom))
    }

    #[must_use]
    pub fn sidebar_card_surface_colors(&self) -> (Color, Color) {
        if !self.translucent {
            return (self.card_top, self.card_bot);
        }
        if !self.appearance_matched {
            return (self.card_top.alpha(0.86), self.card_bot.alpha(0.82));
        }
        if self.dark {
            (self.ink.alpha(0.055), self.ink.alpha(0.025))
        } else {
            (Color::WHITE.alpha(0.56), Color::WHITE.alpha(0.36))
        }
    }

    #[must_use]
    pub fn card_top_border(&self) -> Color {
        if self.translucent {
            self.line3
        } else {
            self.line2
        }
    }

    #[must_use]
    pub fn card_top_highlight(&self) -> Color {
        if !self.translucent {
            return self.hl;
        }
        if self.dark {
            self.ink.alpha(0.085)
        } else {
            Color::WHITE.alpha(0.72)
        }
    }

    #[must_use]
    pub fn field_surface(&self) -> Color {
        if !self.translucent {
            return self.field_bg;
        }
        let a = self.glass_alpha((0.54, 0.68), (0.90, 0.90));
        self.field_bg.alpha(a)
    }
}

#[must_use]
pub const fn sans(size: f32, weight: f32) -> TextStyle {
    TextStyle::new(size, weight)
}

#[must_use]
pub const fn mono(size: f32, weight: f32) -> TextStyle {
    TextStyle::new(size, weight)
        .family(Family::SystemMono)
        .features("'tnum' 1")
}

#[cfg(test)]
mod tests {
    use super::*;

    const APP_BADGE_SAMPLES: [&str; 10] = [
        "Chrome", "Safari", "Spotify", "Telegram", "Code", "Slack", "Discord", "Music", "Steam",
        "Unknown",
    ];

    /// Mirrors Rune's default `srgb_blend = true` shader (`srgb_out = fg_srgb * a + bg_srgb * (1 - a)`).
    fn composite_over(fg: Color, bg: Color) -> Color {
        let a = fg.a.clamp(0.0, 1.0);
        let blend = |fc: f32, bc: f32| {
            let s = linear_to_srgb(fc) * a + linear_to_srgb(bc) * (1.0 - a);
            srgb_to_linear(s)
        };
        Color {
            r: blend(fg.r, bg.r),
            g: blend(fg.g, bg.g),
            b: blend(fg.b, bg.b),
            a: 1.0,
        }
    }

    fn to_srgb_u8(c: Color) -> (u8, u8, u8) {
        let ch = |v: f32| (linear_to_srgb(v) * 255.0).round().clamp(0.0, 255.0) as u8;
        (ch(c.r), ch(c.g), ch(c.b))
    }

    fn max_srgb_channel_delta(a: Color, b: Color) -> u8 {
        let (ar, ag, ab) = to_srgb_u8(a);
        let (br, bg, bb) = to_srgb_u8(b);
        ar.abs_diff(br).max(ag.abs_diff(bg)).max(ab.abs_diff(bb))
    }

    fn assert_contrast(label: &str, fg: Color, bg: Color, min_ratio: f32) {
        let ratio = contrast_ratio(fg, bg);
        assert!(
            ratio >= min_ratio,
            "{label}: contrast {ratio:.2}:1 is below WCAG {min_ratio:.1}:1"
        );
    }

    fn assert_full_palette_wcag_aa(theme_name: &str, p: &Palette) {
        // Distinct 3-tier typographic hierarchy guard (prevents collapsing ink2 == ink3).
        assert_contrast(
            &format!("{theme_name} ink vs ink2 hierarchy step"),
            p.ink,
            p.ink2,
            1.5,
        );
        assert_contrast(
            &format!("{theme_name} ink2 vs ink3 hierarchy step"),
            p.ink2,
            p.ink3,
            1.35,
        );

        let nav_on_side = composite_over(p.nav_active, p.side_bot);
        let nav_on_card_top = composite_over(p.nav_active, p.card_top);
        let nav_on_card_bot = composite_over(p.nav_active, p.card_bot);
        let bad_row_top = composite_over(p.bad_row, p.card_top);
        let bad_row_bot = composite_over(p.bad_row, p.card_bot);
        let tag_on_card_top = composite_over(p.tag_bg, p.card_top);
        let tag_on_card_bot = composite_over(p.tag_bg, p.card_bot);
        let tag_on_pop = composite_over(p.tag_bg, p.pop);
        let chip_on_win = composite_over(p.chip_bg, p.win);
        let selected_node_top = composite_over(p.accent_soft, p.win);
        let selected_on_card_top = composite_over(p.accent_soft, p.card_top);
        let selected_on_pop = composite_over(p.accent_soft, p.pop);
        let tag_on_selected_node = composite_over(p.tag_bg, selected_node_top);

        let surfaces = [
            ("win", p.win),
            ("card_top", p.card_top),
            ("card_bot", p.card_bot),
            ("side_top", p.side_top),
            ("side_bot", p.side_bot),
            ("nav_active@side_bot", nav_on_side),
            ("nav_active@card_top", nav_on_card_top),
            ("nav_active@card_bot", nav_on_card_bot),
            ("pop", p.pop),
            ("pop_tile", p.pop_tile),
            ("field_bg", p.field_bg),
            ("bad_row@card_top", bad_row_top),
            ("bad_row@card_bot", bad_row_bot),
            ("tag_bg@card_top", tag_on_card_top),
            ("tag_bg@card_bot", tag_on_card_bot),
            ("tag_bg@pop", tag_on_pop),
            ("tag_bg@selected_node", tag_on_selected_node),
            ("chip_bg@win", chip_on_win),
            ("selected_node@win", selected_node_top),
            ("accent_soft@card_top", selected_on_card_top),
            ("accent_soft@pop", selected_on_pop),
        ];

        for (ink_label, fg) in [("ink", p.ink), ("ink2", p.ink2), ("ink3", p.ink3)] {
            for (surf, bg) in surfaces {
                assert_contrast(&format!("{theme_name} {ink_label} on {surf}"), fg, bg, 4.5);
            }
        }

        assert_contrast(
            &format!("{theme_name} accent_ink on accent_fill"),
            p.accent_ink,
            p.accent_fill,
            4.5,
        );
        assert_contrast(
            &format!("{theme_name} accent_ink on accent_2"),
            p.accent_ink,
            p.accent_2,
            4.5,
        );
        assert_contrast(&format!("{theme_name} accent on win"), p.accent, p.win, 4.5);
        assert_contrast(
            &format!("{theme_name} accent on card_top"),
            p.accent,
            p.card_top,
            4.5,
        );
        assert_contrast(
            &format!("{theme_name} accent on card_bot"),
            p.accent,
            p.card_bot,
            4.5,
        );
        for (label, bg) in [
            ("accent_soft@card_top", selected_on_card_top),
            (
                "accent_soft@card_bot",
                composite_over(p.accent_soft, p.card_bot),
            ),
            ("accent_soft@win", selected_node_top),
            (
                "accent_soft@side_bot",
                composite_over(p.accent_soft, p.side_bot),
            ),
            (
                "accent_soft@pop_tile",
                composite_over(p.accent_soft, p.pop_tile),
            ),
            ("accent_soft@pop", selected_on_pop),
            ("pop", p.pop),
        ] {
            assert_contrast(
                &format!("{theme_name} accent_text on {label}"),
                p.accent_text,
                bg,
                4.5,
            );
        }

        // Semantic text tokens must remain distinct from neutral `ink` (never grey-on-color).
        assert_ne!(
            to_srgb_u8(p.good_ink),
            to_srgb_u8(p.ink),
            "{theme_name} good_ink must stay chromatic, not neutral ink"
        );
        assert_ne!(
            to_srgb_u8(p.warn_ink),
            to_srgb_u8(p.ink),
            "{theme_name} warn_ink must stay chromatic, not neutral ink"
        );
        assert_ne!(
            to_srgb_u8(p.info_ink),
            to_srgb_u8(p.ink),
            "{theme_name} info_ink must stay chromatic, not neutral ink"
        );

        let good_on_card_top = composite_over(p.good_soft, p.card_top);
        let good_on_card_bot = composite_over(p.good_soft, p.card_bot);
        let good_on_pop = composite_over(p.good_soft, p.pop);
        let good_on_pop_tile = composite_over(p.good_soft, p.pop_tile);
        for (label, bg) in [
            ("good_soft@card_top", good_on_card_top),
            ("good_soft@card_bot", good_on_card_bot),
            ("good_soft@pop", good_on_pop),
            ("good_soft@pop_tile", good_on_pop_tile),
            ("card_top", p.card_top),
            ("selected_node@win", selected_node_top),
            ("pop", p.pop),
        ] {
            assert_contrast(
                &format!("{theme_name} good_ink on {label}"),
                p.good_ink,
                bg,
                4.5,
            );
        }

        let warn_on_card_top = composite_over(p.warn_soft, p.card_top);
        let warn_on_card_bot = composite_over(p.warn_soft, p.card_bot);
        let warn_on_pop = composite_over(p.warn_soft, p.pop);
        let warn_on_pop_tile = composite_over(p.warn_soft, p.pop_tile);
        let warn_on_side_bot = composite_over(p.warn_soft, p.side_bot);
        for (label, bg) in [
            ("warn_soft@card_top", warn_on_card_top),
            ("warn_soft@card_bot", warn_on_card_bot),
            ("warn_soft@pop", warn_on_pop),
            ("warn_soft@pop_tile", warn_on_pop_tile),
            ("warn_soft@side_bot", warn_on_side_bot),
            ("card_top", p.card_top),
            ("card_bot", p.card_bot),
            ("pop", p.pop),
            ("pop_tile", p.pop_tile),
        ] {
            assert_contrast(
                &format!("{theme_name} warn_ink on {label}"),
                p.warn_ink,
                bg,
                4.5,
            );
        }

        for (label, bg) in [
            (
                "info_soft@card_top",
                composite_over(p.info_soft, p.card_top),
            ),
            (
                "info_soft@card_bot",
                composite_over(p.info_soft, p.card_bot),
            ),
        ] {
            assert_contrast(
                &format!("{theme_name} info_ink on {label}"),
                p.info_ink,
                bg,
                4.5,
            );
        }

        let bad_on_card_top = composite_over(p.bad_soft, p.card_top);
        let bad_on_card_bot = composite_over(p.bad_soft, p.card_bot);
        let bad_on_bad_row_top = composite_over(p.bad_soft, bad_row_top);
        let bad_on_bad_row_bot = composite_over(p.bad_soft, bad_row_bot);
        let bad_on_pop = composite_over(p.bad_soft, p.pop);
        let bad_on_pop_tile = composite_over(p.bad_soft, p.pop_tile);
        for (label, bg) in [
            ("win", p.win),
            ("card_top", p.card_top),
            ("card_bot", p.card_bot),
            ("tag_bg@pop", tag_on_pop),
            ("bad_soft@card_top", bad_on_card_top),
            ("bad_soft@card_bot", bad_on_card_bot),
            ("bad_soft@bad_row@card_top", bad_on_bad_row_top),
            ("bad_soft@bad_row@card_bot", bad_on_bad_row_bot),
            ("bad_soft@pop", bad_on_pop),
            ("bad_soft@pop_tile", bad_on_pop_tile),
            ("selected_node@win", selected_node_top),
        ] {
            assert_contrast(
                &format!("{theme_name} bad_ink on {label}"),
                p.bad_ink,
                bg,
                4.5,
            );
        }

        // Graphical UI components, traffic curves, and switches (>= 3.0:1).
        for (gfx_label, fg) in [
            ("good", p.good),
            ("bad", p.bad),
            ("info", p.info),
            ("up", p.up),
            ("accent_fill", p.accent_fill),
        ] {
            assert_contrast(
                &format!("{theme_name} {gfx_label} graphical on card_top"),
                fg,
                p.card_top,
                3.0,
            );
        }
        assert_contrast(
            &format!("{theme_name} knob_on on accent_fill"),
            p.knob_on,
            p.accent_fill,
            3.0,
        );

        for app in APP_BADGE_SAMPLES {
            assert_contrast(
                &format!("{theme_name} app_badge_ink({app}) on app_badge_color({app})"),
                p.app_badge_pair(app).1,
                p.app_badge_pair(app).0,
                4.5,
            );
        }

        assert_input_caret_and_selection(theme_name, p);
    }

    fn assert_input_caret_and_selection(theme_name: &str, p: &Palette) {
        let caret = p.input_caret();
        let selection = p.input_selection();

        assert_eq!(
            caret, p.accent,
            "{theme_name} input_caret must match theme accent"
        );
        assert!(
            (caret.a - 1.0).abs() < 1e-5,
            "{theme_name} input_caret must stay opaque (got alpha={})",
            caret.a
        );
        assert_contrast(
            &format!("{theme_name} input_caret on field_bg"),
            caret,
            p.field_bg,
            4.5,
        );

        assert!(
            (selection.r - p.accent.r).abs() < 1e-5
                && (selection.g - p.accent.g).abs() < 1e-5
                && (selection.b - p.accent.b).abs() < 1e-5,
            "{theme_name} input_selection RGB must stay in the accent color family"
        );
        assert!(
            (0.20..=0.45).contains(&selection.a),
            "{theme_name} input_selection alpha {} must stay translucent yet distinct",
            selection.a
        );

        let sel_on_field = composite_over(selection, p.field_bg);
        assert_contrast(
            &format!("{theme_name} ink on input_selection@field_bg"),
            p.ink,
            sel_on_field,
            4.5,
        );
        assert_contrast(
            &format!("{theme_name} input_selection@field_bg vs field_bg"),
            sel_on_field,
            p.field_bg,
            1.45,
        );
        let delta = max_srgb_channel_delta(sel_on_field, p.field_bg);
        assert!(
            delta >= 40,
            "{theme_name} input_selection@field_bg max sRGB channel delta {delta} is below 40 (sel={:?}, field_bg={:?})",
            to_srgb_u8(sel_on_field),
            to_srgb_u8(p.field_bg)
        );
    }

    #[test]
    fn dual_mode_palettes_meet_wcag_aa_contrast_and_hierarchy() {
        assert_full_palette_wcag_aa("obsidian-dark", &Palette::dark());
        assert_full_palette_wcag_aa("porcelain-light", &Palette::light());
    }

    #[test]
    fn semantic_motion_springs_are_critically_damped_and_crisp() {
        for (name, spring) in [
            ("CONTROL", motion::CONTROL),
            ("INDICATOR", motion::INDICATOR),
            ("SURFACE", motion::SURFACE),
        ] {
            assert!(
                spring.bounce.abs() < f32::EPSILON,
                "{name} must be critically damped (bounce == 0.0) for macOS utility feel"
            );
            assert!(
                (0.18..=0.30).contains(&spring.duration),
                "{name} duration {} should stay crisp (0.18..=0.30s)",
                spring.duration
            );
        }
    }

    #[test]
    fn glass_layers_keep_their_mode_and_appearance_specific_opacities() {
        for (dark, matched, expected) in [
            (true, true, [0.42, 0.46, 0.56]),
            (true, false, [0.78, 0.84, 0.88]),
            (false, true, [0.46, 0.54, 0.64]),
            (false, false, [0.82, 0.88, 0.90]),
        ] {
            let p = Palette::for_mode(dark).with_translucent(true, matched);
            assert_eq!(
                [p.sidebar_veil_alpha(), p.toolbar_alpha(), p.canvas_alpha()],
                expected
            );
            assert!(!Palette::for_mode(dark).translucent);
        }
    }

    #[test]
    fn latency_thresholds_and_case_insensitive_theme_lookups_match_for_both_modes() {
        for p in [Palette::dark(), Palette::light()] {
            for (ms, ink, dot, soft, bars) in [
                (99, p.good_ink, p.good, p.good_soft, 4),
                (100, p.warn_ink, p.warn, p.warn_soft, 3),
                (179, p.warn_ink, p.warn, p.warn_soft, 3),
                (180, p.bad_ink, p.bad, p.bad_soft, 2),
            ] {
                assert_eq!(p.latency(ms), (ink, dot, soft, bars));
            }
            assert_eq!(p.rule_hit_bar_color("广告-ReJeCt", false, 0), p.bad);
            assert_eq!(p.rule_hit_bar_color("广告-block", true, 0), p.up);
            assert_eq!(
                to_srgb_u8(p.app_badge_pair("ChRoMe").0),
                if p.dark {
                    (27, 43, 68)
                } else {
                    (230, 239, 253)
                }
            );
        }
    }
}
