//! Privileged macOS helper (`meowoo-helper`) installer, LaunchDaemon plist builder,
//! strict dev/test endpoint isolation, and Unix domain socket IPC client.

pub mod client;
pub mod install;

pub use client::{HelperClient, HelperClientError};
pub use install::{
    ALLOWED_SEED_GEODATA_FILES, DEFAULT_HELPER_BIN_PATH, DEFAULT_HELPER_BUNDLED_CORE_PATH,
    DEFAULT_HELPER_PLIST_PATH, DEFAULT_HELPER_ROOT_DIR, DEFAULT_HELPER_SOCKET_PATH,
    ENV_HELPER_BINARY, ENV_HELPER_SOCKET, HELPER_LABEL, HelperEndpointPolicy, HelperInstallError,
    HelperInstallRequest, HelperInstallSpec, HelperLaunchdSpec, HelperServiceInstaller,
    HelperUninstallSpec, MacHelperInstaller, StagedInstallFile, applescript_quote,
    build_install_script, build_osascript_admin_source, build_uninstall_script,
    collect_seed_geodata_files, current_effective_uid, locate_helper_binary, prepare_install_spec,
    render_launchd_plist, resolve_helper_endpoint, resolve_helper_endpoint_from_env,
    shell_single_quote, xml_escape,
};
