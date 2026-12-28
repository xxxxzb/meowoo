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

pub use helper::*;
pub use install_env::*;
pub use manifest::*;
pub use verify::*;

const MACOS_PLATFORM: (Option<&str>, Option<&str>) =
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        (Some("arm64"), Some("macos-arm64"))
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        (Some("x86_64"), Some("macos-x86_64"))
    } else {
        (None, None)
    };

/// Returns the macOS release archive arch suffix (`"arm64"` or `"x86_64"`).
#[must_use]
pub const fn current_macos_arch() -> Option<&'static str> {
    MACOS_PLATFORM.0
}

/// Returns the manifest platform map key (`"macos-arm64"` or `"macos-x86_64"`).
#[must_use]
pub const fn current_platform_key() -> Option<&'static str> {
    MACOS_PLATFORM.1
}

/// Resolves the compile-time code-signing verification policy for unpacked `.app` bundles.
#[must_use]
pub fn default_codesign_policy() -> BundleCodeSignPolicy {
    match EMBEDDED_CODESIGN_REQUIREMENT.map(str::trim) {
        Some(req) if !req.is_empty() => BundleCodeSignPolicy::Requirement(req.to_string()),
        _ => BundleCodeSignPolicy::StrictBundle,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platform_key_tracks_the_archive_architecture() {
        let arch = current_macos_arch();
        assert_eq!(
            arch.is_some(),
            cfg!(all(
                target_os = "macos",
                any(target_arch = "aarch64", target_arch = "x86_64")
            ))
        );
        assert_eq!(
            current_platform_key().map(String::from),
            arch.map(|value| format!("macos-{value}"))
        );
    }
}
