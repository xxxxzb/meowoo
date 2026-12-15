//! Core process lifecycle, versioned binary storage, verified upgrades, and config generation.

pub mod config_gen;
pub mod paths;
pub mod process;
pub mod release;
pub mod store;
pub mod system_hosts;
pub mod uri_convert;

pub use config_gen::{
    ConfigGenError, DownloadErrorKind, SubscriptionFetchResult, SubscriptionFetcher,
    build_runtime_config, build_runtime_config_with_overlay,
    build_runtime_config_with_overlay_and_system_hosts, build_runtime_config_with_system_hosts,
    extract_base_rules, normalize_profile_content, parse_subscription_userinfo,
    resolve_runtime_rules, resolve_runtime_rules_with_system_hosts,
};
pub use paths::{AppDirs, atomic_write_private, atomic_write_public};
pub use process::{
    ManagedCore, ProcessError, health_check, reap_stale_pid, validate_config, validate_version,
};
pub use release::{ReleaseAsset, ReleaseClient, ReleaseError};
pub use store::{CoreStore, CurrentCorePointer, StoreError, compute_sha256_hex};
pub use system_hosts::{
    SYSTEM_HOSTS_PATH, SystemHostsFingerprint, load_system_hosts_with_fingerprint,
    read_system_hosts, read_system_hosts_from_path, system_hosts_fingerprint,
};
pub use uri_convert::looks_like_proxy_uri;
