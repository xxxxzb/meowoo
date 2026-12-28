//! Platform integrations: safe macOS system proxy, OS keychain credentials, login item,
//! Finder reveal/open helpers, process memory sampling, privacy-safe exit IP lookup,
//! and pure-Rust macOS application self-update verification and handoff.

pub mod app_update;
pub mod exit_ip;
pub mod finder;
pub mod helper;
pub mod keychain;
pub mod login_item;
pub mod memory;
pub mod sysproxy;
pub(crate) mod util;

pub use exit_ip::{ExitIpLookup, lookup_exit_ip};
pub use finder::{open_directory, open_external_url, reveal_in_file_manager};
pub use keychain::{CredentialStore, InMemoryCredentialStore, KeychainError, PlatformKeychain};
pub use login_item::{LoginItemError, set_launch_at_login};
pub use memory::{
    ProcessMemorySample, current_process_memory_bytes, process_memory_bytes, sample_process_memory,
};
pub use sysproxy::{
    ENV_NO_SYSPROXY, EnableSystemProxyOutcome, InMemorySystemProxy, OsProxySnapshot,
    PolicySystemProxy, ProxyEndpoint, SystemProxyBackend, SystemProxyError, SystemProxyPolicy,
    SystemProxyService, ToggleSystemProxyOutcome, is_loopback_host, parse_scutil_proxy,
    probe_loopback_endpoint_alive, resolve_system_proxy_policy,
    resolve_system_proxy_policy_from_env,
};
pub use util::{command_diagnostic, open_regular_file, validate_absolute_path};
