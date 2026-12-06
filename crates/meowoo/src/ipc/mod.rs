//! Cross-process IPC infrastructure between the resident Meowoo backend and on-demand UI windows.
//!
//! - [`server`]: Local Unix domain socket (`ui.sock`) server enforcing `0600` permissions and
//!   same-UID peer verification, maintaining an authoritative [`meowoo_model::AppState`] snapshot,
//!   broadcasting [`meowoo_model::BackendEvent`]s, forwarding [`meowoo_model::UiCommand`]s,
//!   auto-downgrading high-frequency streams on window disconnect, and deduplicating
//!   `OpenMainWindow` bursts.
//! - [`client`]: Synchronous Unix-socket IPC client and [`meowoo_ui::UiBridge`] adapter requiring
//!   zero changes to Rune page components.
//! - [`single_instance`]: `flock` + `ui.sock` liveness-probe single-instance lock independent of
//!   `rune::single_instance`.

pub mod client;
pub mod server;
pub mod single_instance;

pub use client::{
    IpcClientError, IpcClientHandle, IpcUiConnection, WindowControlMessage, connect_ui_bridge,
    connect_ui_bridge_with_timeout, send_open_main_window,
};
pub use server::{
    IpcServerConfig, IpcServerError, IpcServerHandle, OpenMainWindowDecision,
    OpenMainWindowHandler, spawn_ipc_server, spawn_std_event_pump,
};
pub use single_instance::{
    LOCK_FILENAME, SingleInstanceError, SingleInstanceGuard, SingleInstanceOutcome,
    acquire_single_instance, acquire_single_instance_with_socket,
};
