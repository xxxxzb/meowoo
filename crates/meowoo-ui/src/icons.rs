//! Vector icon catalog matching the SVG strokes from `index.html` and `menubar.html`.

use rune::Icon;

const fn stroke(name: &'static str, body: &'static str) -> Icon {
    Icon {
        name,
        view: 24.0,
        body,
    }
}

pub const OVERVIEW: Icon = stroke(
    "overview",
    r#"<path d="M4 15a8 8 0 1 1 16 0" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"/><path d="M12 15l3.5-4.5M4 19h16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"/>"#,
);

pub const PROXIES: Icon = stroke(
    "proxies",
    r#"<circle cx="12" cy="12" r="8.5" fill="none" stroke="currentColor" stroke-width="1.6"/><path d="M3.5 12h17M12 3.5c2.4 2.6 3.5 5.4 3.5 8.5s-1.1 5.9-3.5 8.5c-2.4-2.6-3.5-5.4-3.5-8.5s1.1-5.9 3.5-8.5z" fill="none" stroke="currentColor" stroke-width="1.5"/>"#,
);

pub const PROXIES_LG: Icon = stroke(
    "proxies-lg",
    r#"<circle cx="12" cy="12" r="8.5" fill="none" stroke="currentColor" stroke-width="1.4"/><path d="M3.5 12h17M12 3.5c2.4 2.6 3.5 5.4 3.5 8.5s-1.1 5.9-3.5 8.5c-2.4-2.6-3.5-5.4-3.5-8.5s1.1-5.9 3.5-8.5z" fill="none" stroke="currentColor" stroke-width="1.4"/>"#,
);

pub const LOGS: Icon = stroke(
    "logs",
    r#"<rect x="3.5" y="4.5" width="17" height="15" rx="3" fill="none" stroke="currentColor" stroke-width="1.6"/><path d="M7.5 9.5l3 2.5-3 2.5M12.5 15h4" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"/>"#,
);

pub const SETTINGS: Icon = stroke(
    "settings",
    r#"<path d="M4 7h9M17 7h3M4 17h3M11 17h9" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"/><circle cx="15" cy="7" r="2" fill="none" stroke="currentColor" stroke-width="1.6"/><circle cx="9" cy="17" r="2" fill="none" stroke="currentColor" stroke-width="1.6"/>"#,
);

pub const SUN: Icon = stroke(
    "sun",
    r#"<circle cx="12" cy="12" r="4" fill="none" stroke="currentColor" stroke-width="1.6"/><path d="M12 2.5v2M12 19.5v2M2.5 12h2M19.5 12h2M5.3 5.3l1.4 1.4M17.3 17.3l1.4 1.4M5.3 18.7l1.4-1.4M17.3 6.7l1.4-1.4" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"/>"#,
);

pub const SEARCH: Icon = stroke(
    "search",
    r#"<circle cx="11" cy="11" r="6.5" fill="none" stroke="currentColor" stroke-width="1.7"/><path d="M20 20l-4.2-4.2" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round"/>"#,
);

pub const WINDOW_ICON: Icon = stroke(
    "window",
    r#"<rect x="3.5" y="4.5" width="17" height="15" rx="3" fill="none" stroke="currentColor" stroke-width="1.6"/><path d="M3.5 9h17" fill="none" stroke="currentColor" stroke-width="1.6"/>"#,
);

pub const LINK: Icon = stroke(
    "link",
    r#"<path d="M10 14a4 4 0 0 0 5.7 0l3-3a4 4 0 0 0-5.7-5.7l-1 1M14 10a4 4 0 0 0-5.7 0l-3 3a4 4 0 0 0 5.7 5.7l1-1" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"/>"#,
);

pub const CLIPBOARD: Icon = stroke(
    "clipboard",
    r#"<rect x="6" y="4.5" width="12" height="16" rx="2" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"/><path d="M9.5 4.5V3.5h5v1" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"/>"#,
);

pub const INFO: Icon = stroke(
    "info",
    r#"<circle cx="12" cy="12" r="8.5" fill="none" stroke="currentColor" stroke-width="1.6"/><path d="M12 11v5M12 8h.01" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/>"#,
);

macro_rules! line_icons {
    ($($id:ident($key:literal, $width:literal, $path:literal $(, $join:literal)?);)+) => {
        $(
            pub const $id: Icon = stroke($key, concat!(
                "<path d=\"", $path,
                "\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"", $width,
                "\" stroke-linecap=\"round\"",
                $(" stroke-linejoin=\"", $join, "\"",)?
                "/>"
            ));
        )+
    };
}

line_icons! {
    CONNECTIONS("connections", 1.6, "M4 8h14l-3.5-3.5M20 16H6l3.5 3.5", "round");
    STATS("stats", 1.6, "M4 19.5h16M7 16v-5M12 16V6.5M17 16v-8");
    RULES("rules", 1.6, "M4 6h10M4 12h7M4 18h10M17 9l3 3-3 3", "round");
    DNS("dns", 1.5, "M12 3v18M6 5.5h11l2.5 2.5-2.5 2.5H6zM18 13.5H7L4.5 16 7 18.5h11z", "round");
    MOON("moon", 1.6, "M20 14.5A8 8 0 0 1 9.5 4a8 8 0 1 0 10.5 10.5z", "round");
    ARROW_DOWN("arrow-down", 1.8, "M12 5v14M6 13l6 6 6-6", "round");
    ARROW_UP("arrow-up", 1.8, "M12 19V5M6 11l6-6 6 6", "round");
    BOLT("bolt", 1.7, "M13 3L5 13.5h6L10 21l8-10.5h-6z", "round");
    SORT("sort", 1.7, "M4 7h16M7 12h10M10 17h4");
    REFRESH("refresh", 1.7, "M4 12a8 8 0 0 1 14-5.3M20 12a8 8 0 0 1-14 5.3M18 3v4h-4M6 21v-4h4", "round");
    PLUS("plus", 1.8, "M12 5v14M5 12h14");
    CHECK("check", 2.4, "M5 12.5l4.5 4.5L19 7.5", "round");
    CLOSE("close", 1.8, "M6 6l12 12M18 6L6 18");
    PAUSE("pause", 1.8, "M9 6v12M15 6v12");
    PLAY("play", 1.8, "M8 5.5v13l10-6.5z", "round");
    SHIELD("shield", 1.6, "M12 3l8 4v5c0 4.5-3.4 8-8 9-4.6-1-8-4.5-8-9V7zM9 12l2 2 4-4", "round");
    ARROW_RIGHT("arrow-right", 1.7, "M5 12h14M13 6l6 6-6 6", "round");
    CHEVRON_RIGHT("chevron-right", 1.8, "M9 6l6 6-6 6", "round");
    CHEVRON_DOWN("chevron-down", 1.8, "M6 9l6 6 6-6", "round");
    FILE("file", 1.6, "M14 3H7a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h10a2 2 0 0 0 2-2V8zM14 3v5h5", "round");
    COMPUTER("computer", 1.6, "M4 17V5a1 1 0 0 1 1-1h14a1 1 0 0 1 1 1v12M2 17h20l-1 3H3z", "round");
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn line_icons_keep_stroke_width_and_optional_round_join() {
        for (icon, name, body) in [
            (
                STATS,
                "stats",
                r#"<path d="M4 19.5h16M7 16v-5M12 16V6.5M17 16v-8" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"/>"#,
            ),
            (
                CHECK,
                "check",
                r#"<path d="M5 12.5l4.5 4.5L19 7.5" fill="none" stroke="currentColor" stroke-width="2.4" stroke-linecap="round" stroke-linejoin="round"/>"#,
            ),
        ] {
            assert_eq!(icon.name, name);
            assert_eq!(icon.view, 24.0);
            assert_eq!(icon.body, body, "{name}");
        }
    }
}
