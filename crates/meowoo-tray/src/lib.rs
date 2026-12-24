//! Native macOS menu bar (`NSStatusItem`) adapter, AppKit `Accessory` main-thread runner,
//! and pure tray presentation/menu logic.
//!
//! This crate has zero `rune` or `meowoo-ui` dependencies so it can be hosted directly by the
//! resident `meowoo` daemon process without pulling in the GPU UI stack.

pub mod app_loop;
mod bridge;
pub mod native_tray;
mod quick_actions;
pub mod tray_logic;

pub use app_loop::{dispatch_to_main, run_accessory_app_loop, stop_accessory_app_loop};
pub use bridge::refresh_exit_command;
pub use native_tray::{
    NativeTrayEvent, copy_proxy, current_displays, install, sync, sync_snapshot, teardown,
};
pub use quick_actions::{TrayChoice, TrayChoiceMenu, TrayCopy, TrayQuickActions, TraySelection};
pub use tray_logic::{
    AnchorPoint, AppKitScreenFrame, BLUR_SUPPRESS_WINDOW, DEFAULT_POPOVER_WIDTH_PT, DisplayBounds,
    PopoverAction, PopoverPhase, PopoverToggleGate, ProxyMenuSyncAction, RawTrayRect,
    STATUS_ICON_SCALE, StatusBarBitmap, StatusBarPresentation, StatusBarRateSmoother,
    TrayAppUpdateItem, TrayMenuChecks, TrayMenuSnapshot, TrayProxyGroupItem,
    TrayProxyGroupsSnapshot, TrayProxyNodeItem, TrayStatusLine, TrayTunItem,
    compute_popover_anchor, display_bounds_from_appkit_screens, rasterize_status_bar_icon,
};
