use crate::theme::{Palette, R_LG, mono, motion, sans};
use rune::{Color, Cursor, El, MotionIntent, Shadow, TextStyle, Transition, col, el, row, text};

pub(crate) fn styled_text(label: impl Into<String>, font: TextStyle, color: Color) -> El {
    text(label).font(font).color(color)
}

pub(crate) fn inline_row(gap: f32) -> El {
    row().items_center().gap(gap)
}

pub(crate) fn bottom_row(gap: f32) -> El {
    row().items_end().gap(gap)
}

pub(crate) fn full_row(gap: f32) -> El {
    inline_row(gap).w_full()
}

pub(crate) fn split_row(gap: f32) -> El {
    full_row(gap).justify_between()
}

pub(crate) fn flex_col(gap: f32) -> El {
    col().flexible().gap(gap)
}

pub(crate) fn row_strip(gap: f32) -> El {
    row().w_full().gap(gap)
}

pub(crate) fn card_row(gap: f32) -> El {
    row_strip(gap).items_stretch()
}

pub(crate) fn stack(gap: f32) -> El {
    col().w_full().gap(gap)
}

pub(crate) fn dot(size: f32, color: Color) -> El {
    el().size(size, size).radius(size * 0.5).fill(color)
}

pub(crate) fn page_stage(key: impl Into<String>) -> El {
    el().full_width(key)
        .transition(Transition::blur_replace().springs(motion::PAGE_SPRINGS))
}

pub(crate) fn slide_in(y: f32) -> Transition {
    overlay_transition(Transition::offset(0.0, y))
}

pub(crate) fn overlay_transition(entrance: Transition) -> Transition {
    entrance
        .combined(Transition::opacity())
        .springs(motion::OVERLAY_SPRINGS)
}

macro_rules! text_styles {
    ($($name:ident: $font:expr, $ink:ident;)+) => {
        $(
            pub(crate) fn $name(&self, label: impl Into<String>) -> El {
                styled_text(label, $font, self.$ink)
            }
        )+
    };
}

impl Palette {
    pub(crate) fn appearance_key(&self) -> (bool, bool, bool) {
        (self.dark, self.translucent, self.appearance_matched)
    }

    pub(crate) fn selection_icon(
        &self,
        glyph: &'static rune::Icon,
        active: bool,
        size: f32,
        glyph_size: f32,
    ) -> El {
        let (bg, fg) = if active {
            (self.accent_soft, self.accent)
        } else {
            (self.tag_bg, self.ink2)
        };
        el().size(size, size)
            .rounded(size * 0.25)
            .fill(bg)
            .center()
            .child(rune::icon(glyph, glyph_size).color(fg))
    }

    text_styles! {
        subheading: sans(14.0, 600.0), ink;
        strong: sans(13.0, 600.0), ink;
        emphasis: sans(12.5, 500.0), ink;
        metric: mono(15.0, 600.0), ink;
        accent_label: sans(12.0, 500.0), accent_text;
        mono_body: mono(13.0, 400.0), ink;
        headline: sans(16.0, 600.0), ink;
        caption: sans(11.0, 400.0), ink3;
        note: sans(12.0, 400.0), ink3;
        label: sans(12.0, 500.0), ink2;
        title: sans(13.0, 500.0), ink;
        mono_caption: mono(11.0, 400.0), ink3;
        detail: sans(12.0, 400.0), ink2;
        hint: sans(11.5, 400.0), ink3;
        small_detail: sans(11.5, 400.0), ink2;
        mono_detail: mono(11.0, 400.0), ink2;
        mono_value: mono(12.0, 500.0), ink;
        fine_print: sans(10.5, 400.0), ink3;
        data_text: mono(12.0, 400.0), ink2;
        section_title: sans(12.5, 500.0), ink2;
        heading: sans(15.0, 600.0), ink;
        small: sans(11.0, 400.0), ink2;
    }
}

#[must_use]
pub(crate) fn card_highlight(p: &Palette) -> Shadow {
    Shadow {
        x: 0.0,
        y: 1.0,
        blur: 0.0,
        spread: 0.0,
        color: p.card_top_highlight(),
        inset: true,
    }
}

pub(crate) trait ElementExt {
    /// Two-layer rounded card container that separates outer surface decoration from inner clipping.
    ///
    /// In Rune, `clip_rounded` intersects the active clip rectangle with the element's own bounds
    /// before outer `box_shadow`s are emitted, and `border` draws under children without taking layout
    /// space unless `border_layout` is enabled. Splitting the outer shell (`radius`, `gradient`,
    /// `border` + `border_layout`, inset highlight, and outer drop shadow) from the inner rounded
    /// clip container (`clip_rounded(R_LG - 1.0)`) guarantees that filled table headers, hovered or
    /// selected rows, and row dividers never bleed past the rounded corners or overwrite the 1px frame.
    fn in_card(self, p: &Palette) -> El;
    fn in_page_card(self, key: &str, p: &Palette) -> El;
    fn in_flex_card(self, key: impl Into<String>, p: &Palette) -> El;
    fn ambient_glow(self, center: [f32; 2], radius: [f32; 2], color: Color) -> El;

    fn section_break(self, padding: f32, p: &Palette) -> Self;
    fn bottom_divider(self, p: &Palette) -> Self;
    fn hover_row(self, p: &Palette) -> Self;
    fn pressable(self, scale: f32) -> Self;
    fn rounded(self, radius: f32) -> Self;
    fn insets(self, x: f32, y: f32) -> Self;
    fn flexible(self) -> Self;
    fn weighted(self, share: f32) -> Self;
    fn full_width(self, key: impl Into<String>) -> Self;
    fn framed(self, radius: f32, fill: Color, border: Color) -> Self;
    fn rounded_frame(self, radius: f32, fill: Color, border: Color) -> Self;
    fn truncate_to_fit(self) -> Self;
    fn live_value(self) -> Self;
    fn paragraph(self) -> Self;
}

impl ElementExt for El {
    fn section_break(self, padding: f32, p: &Palette) -> Self {
        self.pt(padding).border_sides([1.0, 0.0, 0.0, 0.0], p.line)
    }
    fn hover_row(self, p: &Palette) -> Self {
        self.hover_group()
            .hover(p.row_hover)
            .hover_motion(motion::HOVER_IN, motion::HOVER_OUT)
    }

    fn bottom_divider(self, p: &Palette) -> Self {
        self.border_sides([0.0, 0.0, 1.0, 0.0], p.line)
    }

    fn pressable(self, scale: f32) -> Self {
        self.hover_motion(motion::HOVER_IN, motion::HOVER_OUT)
            .press_scale(scale)
            .cursor(Cursor::Pointer)
    }

    fn rounded(self, radius: f32) -> Self {
        self.radius(radius).continuous_corners()
    }

    fn insets(self, x: f32, y: f32) -> Self {
        self.px(x).py(y)
    }

    fn flexible(self) -> Self {
        self.weighted(1.0)
    }

    fn weighted(self, share: f32) -> Self {
        self.grow(share).min_w(0.0)
    }

    fn full_width(self, key: impl Into<String>) -> Self {
        self.key(key).w_full()
    }

    fn framed(self, radius: f32, fill: Color, border: Color) -> Self {
        self.radius(radius).fill(fill).border(1.0, border)
    }

    fn rounded_frame(self, radius: f32, fill: Color, border: Color) -> Self {
        self.framed(radius, fill, border).continuous_corners()
    }

    fn truncate_to_fit(self) -> Self {
        self.min_w(0.0).truncate()
    }

    fn live_value(self) -> Self {
        self.instant_changes().motion_intent(MotionIntent::STEP)
    }

    fn paragraph(self) -> Self {
        self.w_full().min_w(0.0).wrap()
    }

    fn in_page_card(self, key: &str, p: &Palette) -> El {
        self.in_card(p).full_width(key)
    }

    fn in_flex_card(self, key: impl Into<String>, p: &Palette) -> El {
        self.in_card(p).key(key).flexible()
    }

    fn ambient_glow(self, center: [f32; 2], radius: [f32; 2], color: Color) -> El {
        self.radial_gradient(center, radius, [(0.0, color), (1.0, color.alpha(0.0))])
    }

    fn in_card(self, p: &Palette) -> El {
        let (card_top, card_bot) = p.card_surface_colors();
        let mut outer = col()
            .rounded(R_LG)
            .gradient(card_top, card_bot)
            .border_gradient(1.0, p.card_top_border(), p.line)
            .border_layout()
            .box_shadow(card_highlight(p));
        if let Some(sh) = p.card_shadow {
            outer = outer.box_shadow(sh);
        }
        let inner_radius = (R_LG - 1.0).max(0.0);
        // Use `h_full()` instead of `grow(1.0)` so auto-height cards (e.g. inside `row().items_start()`)
        // size to their content instead of collapsing to `flex-basis: 0`, while stretched/bounded cards
        // still fill the outer shell's height.
        let inner = self
            .w_full()
            .h_full()
            .min_w(0.0)
            .clip_rounded(inner_radius)
            .continuous_corners();
        outer.child(inner)
    }
}
