//! Pure-Rust macOS application self-update: signed manifest client, offline Ed25519
//! verification, install environment detection, and detached same-volume swap helper.

pub mod helper;
pub mod install_env;
pub mod manifest;
pub mod verify;

pub const DEFAULT_APP_UPDATE_MANIFEST_URL: &str =
    "https://github.com/xxxxzb/meowoo/releases/latest/download/meowoo-update-manifest.json";
pub const EMBEDDED_UPDATE_PUBLIC_KEY: Option<&str> = option_env!("MEOWOO_APP_UPDATE_PUBLIC_KEY");
pub const EMBEDDED_CODESIGN_REQUIREMENT: Option<&str> = option_env!("MEOWOO_CODESIGN_REQUIREMENT");
pub const EXPECTED_BUNDLE_IDENTIFIER: &str = "app.meowoo";
pub const EXPECTED_BUNDLE_EXECUTABLE: &str = "meowoo";

pub use helper::{
    APPLY_UPDATE_FLAG, ApplyUpdateArgs, ENV_UPDATE_READY_FILE, ENV_UPDATE_READY_TOKEN,
    ENV_UPDATE_ROLLED_BACK, ENV_UPDATE_WINDOW, HELPER_PID_FILENAME, HelperError, LaunchModeArg,
    PreparedHandoff, ROLLBACK_NOTICE_FILENAME, RollbackNotice, acknowledge_update_ready_from_env,
    build_launch_services_args, cleanup_stale_update_artifacts, consume_rollback_notice,
    execute_apply_update, execute_apply_update_with_codesign_policy, prepare_same_volume_handoff,
    run_apply_helper_if_requested, terminate_bundle_processes,
};
pub use install_env::{
    InstallEnvEvaluation, detect_current_install_env, evaluate_install_capability,
    has_valid_embedded_public_key,
};
pub use manifest::{
    AppUpdateClient, DownloadedArchive, MANIFEST_SCHEMA_VERSION, ManifestError, PlatformAsset,
    ProxyRoute, UpdateManifest, UrlPolicy, ValidatedRelease, expected_asset_name,
    validate_manifest_for_arch, validate_manifest_for_arch_verified, validate_update_url,
    verify_manifest_signature,
};
pub use verify::{
    ArchiveExpectation, BundleCodeSignPolicy, VerifiedArchiveDigest, VerifyError,
    build_codesign_verify_args, canonical_signing_payload, inspect_zip_archive_safety,
    parse_verifying_key_base64, sign_canonical_payload, unpack_and_verify_app_bundle,
    verify_and_unpack_app_bundle, verify_archive_bytes, verify_archive_file,
    verify_bundle_codesign,
};

/// Returns the macOS release archive arch suffix (`"arm64"` or `"x86_64"`).
#[must_use]
pub const fn current_macos_arch() -> Option<&'static str> {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Some("arm64")
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        Some("x86_64")
    } else {
        None
    }
}

/// Returns the manifest platform map key (`"macos-arm64"` or `"macos-x86_64"`).
#[must_use]
pub const fn current_platform_key() -> Option<&'static str> {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Some("macos-arm64")
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        Some("macos-x86_64")
    } else {
        None
    }
}

/// Resolves the compile-time code-signing verification policy for unpacked `.app` bundles.
#[must_use]
pub fn default_codesign_policy() -> BundleCodeSignPolicy {
    match EMBEDDED_CODESIGN_REQUIREMENT.map(str::trim) {
        Some(req) if !req.is_empty() => BundleCodeSignPolicy::Requirement(req.to_string()),
        _ => BundleCodeSignPolicy::StrictBundle,
    }
}
