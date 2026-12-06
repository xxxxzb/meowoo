//! Native macOS menu bar (`NSStatusItem`) adapter and pure tray presentation/positioning logic.
//!
//! This crate has zero `rune` dependencies so it can be hosted directly by either the single-process
//! app or a future resident backend process without pulling in the GPU UI stack.

pub mod native_tray;
pub mod tray_logic;

pub use native_tray::{NativeTrayEvent, current_displays, install, sync, teardown};
pub use tray_logic::{
    AnchorPoint, AppKitScreenFrame, BLUR_SUPPRESS_WINDOW, DEFAULT_POPOVER_WIDTH_PT, DisplayBounds,
    PopoverAction, PopoverPhase, PopoverToggleGate, RawTrayRect, STATUS_ICON_SCALE,
    StatusBarBitmap, StatusBarPresentation, TrayAppUpdateItem, TrayMenuChecks, TrayTunItem,
    compute_popover_anchor, display_bounds_from_appkit_screens, rasterize_status_bar_icon,
};
