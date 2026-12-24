//! Library exports for the `meowoo` desktop runtime infrastructure.
//!
//! Currently exposes the cross-process IPC runtime ([`ipc`]) connecting the resident backend
//! process and on-demand UI window clients over `ui.sock`, plus the `flock` + socket-probe
//! single-instance lock.

pub mod ipc;
pub mod private_file;
