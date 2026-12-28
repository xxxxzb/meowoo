//! Native macOS menu bar (`NSStatusItem`) adapter, AppKit `Accessory` main-thread runner,
//! and pure tray presentation/menu logic.
//!
//! This crate has zero `rune` or `meowoo-ui` dependencies so it can be hosted directly by the
//! resident `meowoo` daemon process without pulling in the GPU UI stack.

pub mod app_loop;
pub mod native_tray;
mod quick_actions;
pub mod tray_logic;

pub use app_loop::*;
pub use native_tray::*;
pub use quick_actions::*;
pub use tray_logic::*;
