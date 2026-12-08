//! Unified dual-mode design tokens (Obsidian Slate Dark & Cool Porcelain Light with Iris Indigo
//! accent) backed by mathematical WCAG 2.1 contrast and typographic hierarchy gates.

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

#[derive(Clone, Copy, Debug)]
pub struct Palette {
    pub dark: bool,

    pub win: Color,
    pub side_top: Color,
    pub side_bot: Color,
    pub card_top: Color,
    pub card_bot: Color,
    pub card_hover: Color,
    pub pop: Color,
    pub pop_tile: Color,
    pub pop_tile_hover: Color,
    pub field_bg: Color,
    pub seg_bg: Color,
    pub seg_on: Color,
    pub switch_off: Color,
    pub knob: Color,
    pub knob_on: Color,
    pub hl: Color,
    pub line: Color,
    pub line2: Color,
    pub line3: Color,
    /// Calibrated hairline tokens for sRGB-blended dashed outlines, prominent fields, and step rings.
    pub dashed_line: Color,
    pub field_line: Color,
    pub step_line: Color,
    pub nav_hover: Color,
    pub nav_active: Color,
    pub row_hover: Color,
    pub chip_bg: Color,
    pub tag_bg: Color,
    pub bar_track: Color,

    pub ink: Color,
    pub ink2: Color,
    pub ink3: Color,

    pub accent: Color,
    pub accent_fill: Color,
    pub accent_2: Color,
    pub accent_text: Color,
    pub accent_ink: Color,
    pub accent_soft: Color,
    pub accent_line: Color,

    pub up: Color,
    pub up_ink: Color,
    pub good: Color,
    pub good_ink: Color,
    pub good_soft: Color,
    pub warn: Color,
    pub warn_ink: Color,
    pub warn_soft: Color,
    pub bad: Color,
    pub bad_ink: Color,
    pub bad_soft: Color,
    pub bad_row: Color,
    pub info: Color,
    pub info_ink: Color,
    pub info_soft: Color,

    shadow_base: (u8, u8, u8),

    pub card_shadow: Option<Shadow>,
    /// True when native macOS behind-window translucency (`WindowMaterial::Popover` / `Glass`) is active.
    pub translucent: bool,
    /// True when the active palette matches macOS system appearance (controls veil density).
    pub appearance_matched: bool,
}

fn srgb_u8_to_linear(v: u8) -> f32 {
    srgb_to_linear(f32::from(v) / 255.0)
}

fn srgb_to_linear(c: f32) -> f32 {
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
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

fn rgb(r: u8, g: u8, b: u8) -> Color {
    Color {
        r: srgb_u8_to_linear(r),
        g: srgb_u8_to_linear(g),
        b: srgb_u8_to_linear(b),
        a: 1.0,
    }
}

fn rgb_tuple((r, g, b): (u8, u8, u8)) -> Color {
    rgb(r, g, b)
}

fn rgba(r: u8, g: u8, b: u8, a: f32) -> Color {
    Color {
        r: srgb_u8_to_linear(r),
        g: srgb_u8_to_linear(g),
        b: srgb_u8_to_linear(b),
        a,
    }
}

fn overlay((r, g, b): (u8, u8, u8), css_alpha: f32) -> Color {
    rgba(r, g, b, css_alpha.clamp(0.0, 1.0))
}

impl Palette {
    /// Resolves the unified dual-mode palette for dark or light appearance.
    #[must_use]
    pub fn for_mode(dark: bool) -> Self {
        if dark { Self::dark() } else { Self::light() }
    }

    /// Obsidian Slate dark mode paired with calm Iris Indigo (`#5b5fe0` / `#8d92ff`)
    /// and sea-salt teal (`#4ec4b5`) secondary encoding.
    #[must_use]
    pub fn dark() -> Self {
        let ink_base = (0xf1, 0xf3, 0xfa);
        let crust = (0x08, 0x0a, 0x10);
        let accent_hi = (0x8d, 0x92, 0xff);
        let accent_fill = (0x5b, 0x5f, 0xe0);
        let good = (0x3f, 0xca, 0x94);
        let warn = (0xea, 0xb4, 0x54);
        let bad = (0xef, 0x72, 0x82);
        let info = (0x64, 0xa7, 0xfa);

        Self {
            dark: true,
            win: rgb(0x11, 0x14, 0x1c),
            side_top: rgb(0x0c, 0x0e, 0x15),
            side_bot: rgb(0x0c, 0x0e, 0x15),
            card_top: rgb(0x18, 0x1c, 0x27),
            card_bot: rgb(0x15, 0x18, 0x22),
            card_hover: rgb(0x20, 0x25, 0x35),
            pop: rgb(0x1c, 0x20, 0x2d),
            pop_tile: rgb(0x23, 0x28, 0x38),
            pop_tile_hover: rgb(0x2b, 0x31, 0x45),
            field_bg: rgb(0x0d, 0x10, 0x17),
            seg_bg: overlay(ink_base, 0.05),
            seg_on: rgb(0x25, 0x2b, 0x3c),
            switch_off: rgb(0x30, 0x38, 0x4c),
            knob: rgb(0xc8, 0xcf, 0xe2),
            knob_on: rgb(0xff, 0xff, 0xff),
            hl: overlay(ink_base, 0.045),
            line: overlay(ink_base, 0.075),
            line2: overlay(ink_base, 0.13),
            line3: overlay(ink_base, 0.21),
            dashed_line: overlay((0x6b, 0x73, 0x91), 0.42),
            field_line: overlay((0x56, 0x5e, 0x7a), 0.62),
            step_line: overlay((0x6b, 0x73, 0x91), 0.50),
            nav_hover: overlay(ink_base, 0.045),
            nav_active: overlay(ink_base, 0.08),
            row_hover: overlay(ink_base, 0.035),
            chip_bg: overlay(ink_base, 0.08),
            tag_bg: overlay(ink_base, 0.055),
            bar_track: overlay(ink_base, 0.085),

            ink: rgb_tuple(ink_base),
            ink2: rgb(0xba, 0xbf, 0xd4),
            ink3: rgb(0x91, 0x98, 0xb2),

            accent: rgb_tuple(accent_hi),
            accent_fill: rgb_tuple(accent_fill),
            accent_2: rgb(0x4e, 0x52, 0xcf),
            accent_text: rgb(0xad, 0xb1, 0xff),
            accent_ink: rgb(0xff, 0xff, 0xff),
            accent_soft: overlay(accent_hi, 0.12),
            accent_line: overlay(accent_hi, 0.38),

            up: rgb(0x4e, 0xc4, 0xb5),
            up_ink: rgb(0xba, 0xbf, 0xd4),
            good: rgb_tuple(good),
            good_ink: rgb(0x72, 0xe0, 0xb6),
            good_soft: overlay(good, 0.13),
            warn: rgb_tuple(warn),
            warn_ink: rgb(0xf5, 0xcd, 0x82),
            warn_soft: overlay(warn, 0.13),
            bad: rgb_tuple(bad),
            bad_ink: rgb(0xf7, 0x9f, 0xa9),
            bad_soft: overlay(bad, 0.11),
            bad_row: overlay(bad, 0.06),
            info: rgb_tuple(info),
            info_ink: rgb(0x96, 0xc5, 0xfc),
            info_soft: overlay(info, 0.13),

            shadow_base: crust,
            card_shadow: None,
            translucent: false,
            appearance_matched: true,
        }
    }

    /// Cool Architectural Porcelain light mode paired with restrained Iris Indigo (`#4c4fd4`)
    /// and deep sea-salt teal (`#168577`) secondary encoding.
    #[must_use]
    pub fn light() -> Self {
        let ink_base = (0x13, 0x16, 0x22);
        let accent = (0x4c, 0x4f, 0xd4);
        let good = (0x16, 0x87, 0x5d);
        let warn = (0xb8, 0x72, 0x12);
        let bad = (0xcc, 0x33, 0x49);
        let info = (0x25, 0x63, 0xd8);

        Self {
            dark: false,
            win: rgb(0xf5, 0xf7, 0xfb),
            side_top: rgb(0xee, 0xf0, 0xf6),
            side_bot: rgb(0xee, 0xf0, 0xf6),
            card_top: rgb(0xff, 0xff, 0xff),
            card_bot: rgb(0xfc, 0xfd, 0xfe),
            card_hover: rgb(0xf2, 0xf5, 0xfa),
            pop: rgb(0xf8, 0xf9, 0xfc),
            pop_tile: rgb(0xff, 0xff, 0xff),
            pop_tile_hover: rgb(0xf4, 0xf6, 0xfb),
            field_bg: rgb(0xff, 0xff, 0xff),
            seg_bg: overlay(ink_base, 0.05),
            seg_on: rgb(0xff, 0xff, 0xff),
            switch_off: rgb(0xc8, 0xd0, 0xde),
            knob: rgb(0xff, 0xff, 0xff),
            knob_on: rgb(0xff, 0xff, 0xff),
            hl: rgba(255, 255, 255, 0.94),
            line: overlay(ink_base, 0.075),
            line2: overlay(ink_base, 0.125),
            line3: overlay(ink_base, 0.20),
            dashed_line: overlay((0x8c, 0x95, 0xab), 0.55),
            field_line: overlay((0xb3, 0xbc, 0xcf), 0.85),
            step_line: overlay((0x84, 0x8d, 0xa3), 0.55),
            nav_hover: overlay(ink_base, 0.04),
            nav_active: overlay(ink_base, 0.065),
            row_hover: overlay(ink_base, 0.03),
            chip_bg: overlay(ink_base, 0.065),
            tag_bg: overlay(ink_base, 0.045),
            bar_track: overlay(ink_base, 0.07),

            ink: rgb_tuple(ink_base),
            ink2: rgb(0x43, 0x4a, 0x61),
            ink3: rgb(0x59, 0x61, 0x78),

            accent: rgb_tuple(accent),
            accent_fill: rgb_tuple(accent),
            accent_2: rgb(0x3f, 0x42, 0xbf),
            accent_text: rgb(0x3b, 0x3e, 0xb8),
            accent_ink: rgb(0xff, 0xff, 0xff),
            accent_soft: overlay(accent, 0.085),
            accent_line: overlay(accent, 0.34),

            up: rgb(0x16, 0x85, 0x77),
            up_ink: rgb(0x43, 0x4a, 0x61),
            good: rgb_tuple(good),
            good_ink: rgb(0x0f, 0x61, 0x42),
            good_soft: overlay(good, 0.11),
            warn: rgb_tuple(warn),
            warn_ink: rgb(0x7c, 0x4a, 0x08),
            warn_soft: overlay(warn, 0.14),
            bad: rgb_tuple(bad),
            bad_ink: rgb(0x9c, 0x1b, 0x30),
            bad_soft: overlay(bad, 0.10),
            bad_row: overlay(bad, 0.05),
            info: rgb_tuple(info),
            info_ink: rgb(0x1b, 0x4b, 0xb0),
            info_soft: overlay(info, 0.10),

            shadow_base: ink_base,
            card_shadow: Some(Shadow {
                x: 0.0,
                y: 2.0,
                blur: 8.0,
                spread: -3.0,
                color: overlay(ink_base, 0.08),
                inset: false,
            }),
            translucent: false,
            appearance_matched: true,
        }
    }

    /// Selects a restrained semantic rule-hit bar color based on policy name.
    #[must_use]
    pub fn rule_hit_bar_color(&self, policy: &str, muted: bool, _row_idx: usize) -> Color {
        let upper = policy.to_ascii_uppercase();
        if muted || upper == "DIRECT" {
            self.up
        } else if upper.contains("REJECT") || upper.contains("BLOCK") {
            self.bad
        } else {
            self.accent_fill
        }
    }

    /// Neutral shadow tint matching the active mode's darkest ink/crust base.
    #[must_use]
    pub fn shadow_color(&self, alpha: f32) -> Color {
        rgba(
            self.shadow_base.0,
            self.shadow_base.1,
            self.shadow_base.2,
            alpha,
        )
    }

    fn app_badge_pair(&self, app_name: &str) -> ((u8, u8, u8), (u8, u8, u8)) {
        if self.dark {
            match app_name.to_ascii_lowercase().as_str() {
                "chrome" => ((0x1b, 0x2b, 0x44), (0x8a, 0xb8, 0xff)),
                "safari" => ((0x18, 0x30, 0x3b), (0x7a, 0xd4, 0xe6)),
                "spotify" => ((0x19, 0x31, 0x27), (0x70, 0xdb, 0xab)),
                "telegram" => ((0x18, 0x2f, 0x42), (0x7e, 0xc8, 0xf8)),
                "code" => ((0x19, 0x2e, 0x36), (0x6f, 0xd6, 0xc7)),
                "slack" => ((0x29, 0x21, 0x3d), (0xc4, 0xa8, 0xff)),
                "discord" => ((0x22, 0x25, 0x44), (0xa3, 0xaf, 0xff)),
                "music" => ((0x3a, 0x1e, 0x28), (0xf5, 0x99, 0xa8)),
                "steam" => ((0x22, 0x28, 0x38), (0xb6, 0xc2, 0xdb)),
                _ => ((0x22, 0x27, 0x36), (0xa8, 0xb3, 0xcc)),
            }
        } else {
            match app_name.to_ascii_lowercase().as_str() {
                "chrome" => ((0xe6, 0xef, 0xfd), (0x1f, 0x4f, 0xa8)),
                "safari" => ((0xe2, 0xf3, 0xf7), (0x12, 0x60, 0x73)),
                "spotify" => ((0xe3, 0xf5, 0xec), (0x12, 0x66, 0x44)),
                "telegram" => ((0xe3, 0xf1, 0xfc), (0x13, 0x5c, 0x96)),
                "code" => ((0xe2, 0xf4, 0xf2), (0x11, 0x66, 0x5c)),
                "slack" => ((0xef, 0xe9, 0xfc), (0x55, 0x31, 0xa8)),
                "discord" => ((0xea, 0xee, 0xfe), (0x35, 0x45, 0xb5)),
                "music" => ((0xfc, 0xe8, 0xec), (0xa6, 0x1e, 0x37)),
                "steam" => ((0xeb, 0xef, 0xf6), (0x3c, 0x48, 0x5e)),
                _ => ((0xee, 0xf1, 0xf7), (0x47, 0x52, 0x69)),
            }
        }
    }

    /// Soft tinted app badge background (flipped contrast so list icons never overpower domains).
    #[must_use]
    pub fn app_badge_color(&self, app_name: &str) -> Color {
        rgb_tuple(self.app_badge_pair(app_name).0)
    }

    /// Matching high-contrast same-hue foreground for [`Self::app_badge_color`].
    #[must_use]
    pub fn app_badge_ink(&self, app_name: &str) -> Color {
        rgb_tuple(self.app_badge_pair(app_name).1)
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

    #[must_use]
    pub fn sidebar_veil_alpha(&self) -> f32 {
        if self.appearance_matched {
            if self.dark { 0.42 } else { 0.46 }
        } else if self.dark {
            0.78
        } else {
            0.82
        }
    }

    #[must_use]
    pub fn toolbar_alpha(&self) -> f32 {
        if !self.translucent {
            return if self.dark { 0.86 } else { 0.90 };
        }
        if self.appearance_matched {
            if self.dark { 0.46 } else { 0.54 }
        } else if self.dark {
            0.84
        } else {
            0.88
        }
    }

    #[must_use]
    pub fn canvas_alpha(&self) -> f32 {
        if self.appearance_matched {
            if self.dark { 0.56 } else { 0.64 }
        } else if self.dark {
            0.88
        } else {
            0.90
        }
    }

    #[must_use]
    pub fn card_surface_colors(&self) -> (Color, Color) {
        if !self.translucent {
            return (self.card_top, self.card_bot);
        }
        let (top_a, bot_a) = if self.appearance_matched {
            if self.dark {
                (0.50, 0.38)
            } else {
                (0.66, 0.54)
            }
        } else if self.dark {
            (0.90, 0.86)
        } else {
            (0.92, 0.88)
        };
        (self.card_top.alpha(top_a), self.card_bot.alpha(bot_a))
    }

    /// Luminous lifted-glass tile surface for the sidebar core status card so it blends
    /// smoothly with the translucent sidebar instead of reading as an opaque dark patch.
    #[must_use]
    pub fn sidebar_card_surface_colors(&self) -> (Color, Color) {
        if !self.translucent {
            return (self.card_top, self.card_bot);
        }
        if !self.appearance_matched {
            return (self.card_top.alpha(0.86), self.card_bot.alpha(0.82));
        }
        if self.dark {
            (
                overlay((0xf1, 0xf3, 0xfa), 0.055),
                overlay((0xf1, 0xf3, 0xfa), 0.025),
            )
        } else {
            (rgba(255, 255, 255, 0.56), rgba(255, 255, 255, 0.36))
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
            overlay((0xf1, 0xf3, 0xfa), 0.085)
        } else {
            rgba(255, 255, 255, 0.72)
        }
    }

    #[must_use]
    pub fn field_surface(&self) -> Color {
        if !self.translucent {
            return self.field_bg;
        }
        let a = if self.appearance_matched {
            if self.dark { 0.54 } else { 0.68 }
        } else {
            0.90
        };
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

    fn assert_full_palette_wcag_aa(theme_name: &str, p: Palette) {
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
                p.app_badge_ink(app),
                p.app_badge_color(app),
                4.5,
            );
        }

        assert_input_caret_and_selection(theme_name, p);
    }

    fn assert_input_caret_and_selection(theme_name: &str, p: Palette) {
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
        assert_full_palette_wcag_aa("obsidian-dark", Palette::dark());
        assert_full_palette_wcag_aa("porcelain-light", Palette::light());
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
}
