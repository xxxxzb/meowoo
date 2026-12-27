//! Cross-process IPC infrastructure between the resident Meowoo backend and on-demand UI windows.
//!
//! - [`server`]: Local Unix domain socket (`ui.sock`) server enforcing `0600` permissions and
//!   same-UID peer verification, maintaining an authoritative [`meowoo_model::AppState`] snapshot,
//!   broadcasting [`meowoo_model::BackendEvent`]s, forwarding [`meowoo_model::UiCommand`]s,
//!   auto-downgrading high-frequency streams on window disconnect, and deduplicating
//!   `OpenMainWindow` bursts.
//! - [`meowoo_ipc::client`]: Pure synchronous Unix-socket IPC client re-exported here with zero
//!   `rune` or `meowoo-ui` dependencies.
//! - [`single_instance`]: `flock` + `ui.sock` liveness-probe single-instance lock independent of
//!   `rune::single_instance`.

pub mod events;
pub mod server;
pub mod single_instance;

fn remove_same_socket(path: &std::path::Path, identity: (u64, u64)) -> std::io::Result<()> {
    use std::fs;
    use std::io;
    use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};

    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    if !meta.file_type().is_socket()
        || meta.uid() != rustix::process::geteuid().as_raw()
        || (meta.dev(), meta.ino()) != identity
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refused to remove a changed socket",
        ));
    }
    fs::remove_file(path)
}

pub use meowoo_ipc::client::{
    IpcClientError, IpcClientHandle, IpcSessionThreads, IpcUiSession, WindowControlMessage,
    connect_ui_session, connect_ui_session_with_timeout, send_open_main_window,
};
pub use server::{
    GenerationalOpenMainWindowHandler, IpcServerConfig, IpcServerError, IpcServerHandle,
    OpenMainWindowDecision, OpenMainWindowHandler, spawn_ipc_server,
    spawn_ipc_server_with_open_generation, spawn_std_event_pump,
};
pub use single_instance::{
    LOCK_FILENAME, SingleInstanceError, SingleInstanceGuard, SingleInstanceOutcome,
    acquire_single_instance, acquire_single_instance_with_socket,
};
