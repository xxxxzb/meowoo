//! Runtime install-location evaluation determining whether the current `.app` bundle
//! supports atomic in-place replacement or must degrade safely to manual download.

use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use meowoo_model::{ManualUpdateReason, UpdateCapability};

use super::EMBEDDED_UPDATE_PUBLIC_KEY;
use super::verify::parse_verifying_key_base64;
use crate::util::{has_app_translocation_component, run_command_with_timeout};

static PROBE_COUNTER: AtomicU64 = AtomicU64::new(1);
const PATH_WRITABLE_PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// Detailed evaluation of whether the current process can perform in-place `.app` replacement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallEnvEvaluation {
    Replaceable {
        bundle_path: PathBuf,
        exe_rel: PathBuf,
    },
    ManualOnly(ManualUpdateReason),
}

impl InstallEnvEvaluation {
    #[must_use]
    pub const fn capability(&self) -> UpdateCapability {
        match self {
            Self::Replaceable { .. } => UpdateCapability::Replaceable,
            Self::ManualOnly(reason) => UpdateCapability::ManualOnly(*reason),
        }
    }

    #[must_use]
    pub fn bundle_path(&self) -> Option<&Path> {
        match self {
            Self::Replaceable { bundle_path, .. } => Some(bundle_path.as_path()),
            Self::ManualOnly(_) => None,
        }
    }
}

/// Validates that an optional compile-time embedded public key parses cleanly as an Ed25519 key.
#[must_use]
pub fn has_valid_embedded_public_key(raw: Option<&str>) -> bool {
    raw.is_some_and(|k| parse_verifying_key_base64(k).is_ok())
}

/// Evaluates install capability for the running process using current executable path,
/// build profile, `MEOWOO_DEV`, and compile-time embedded public key.
#[must_use]
pub fn detect_current_install_env() -> InstallEnvEvaluation {
    let Ok(exe) = std::env::current_exe() else {
        return InstallEnvEvaluation::ManualOnly(ManualUpdateReason::DevelopmentBuild);
    };
    let is_dev_env = std::env::var_os("MEOWOO_DEV").is_some();
    let has_public_key = has_valid_embedded_public_key(EMBEDDED_UPDATE_PUBLIC_KEY);
    evaluate_install_capability(&exe, cfg!(debug_assertions), is_dev_env, has_public_key)
}

/// Evaluates whether `exe_path` points to a writable, non-translocated macOS `.app` bundle.
#[must_use]
pub fn evaluate_install_capability(
    exe_path: &Path,
    is_debug_build: bool,
    is_dev_env: bool,
    has_public_key: bool,
) -> InstallEnvEvaluation {
    evaluate_install_capability_for_os(
        cfg!(target_os = "macos"),
        exe_path,
        is_debug_build,
        is_dev_env,
        has_public_key,
    )
}

fn evaluate_install_capability_for_os(
    is_macos: bool,
    exe_path: &Path,
    is_debug_build: bool,
    is_dev_env: bool,
    has_public_key: bool,
) -> InstallEnvEvaluation {
    if !is_macos {
        return InstallEnvEvaluation::ManualOnly(ManualUpdateReason::UnsupportedPlatform);
    }
    if is_debug_build || is_dev_env {
        return InstallEnvEvaluation::ManualOnly(ManualUpdateReason::DevelopmentBuild);
    }

    let Some((bundle_path, exe_rel)) = extract_bundle_from_exe(exe_path) else {
        return InstallEnvEvaluation::ManualOnly(ManualUpdateReason::DevelopmentBuild);
    };

    if has_app_translocation_component(&bundle_path) || has_app_translocation_component(exe_path) {
        return InstallEnvEvaluation::ManualOnly(ManualUpdateReason::AppTranslocation);
    }

    let Ok(bundle_meta) = fs::symlink_metadata(&bundle_path) else {
        return InstallEnvEvaluation::ManualOnly(ManualUpdateReason::ReadOnlyDirectory);
    };
    if bundle_meta.file_type().is_symlink() || !bundle_meta.is_dir() {
        return InstallEnvEvaluation::ManualOnly(ManualUpdateReason::ReadOnlyDirectory);
    }

    let Some(parent) = bundle_path.parent() else {
        return InstallEnvEvaluation::ManualOnly(ManualUpdateReason::ReadOnlyDirectory);
    };
    if !probe_dir_writable(parent) || !is_path_writable(&bundle_path) {
        return InstallEnvEvaluation::ManualOnly(ManualUpdateReason::ReadOnlyDirectory);
    }

    if !has_public_key {
        return InstallEnvEvaluation::ManualOnly(ManualUpdateReason::MissingPublicKey);
    }

    InstallEnvEvaluation::Replaceable {
        bundle_path,
        exe_rel,
    }
}

fn extract_bundle_from_exe(exe_path: &Path) -> Option<(PathBuf, PathBuf)> {
    let exe_name = exe_path.file_name()?;
    let macos_dir = exe_path.parent()?;
    if macos_dir.file_name() != Some(OsStr::new("MacOS")) {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.file_name() != Some(OsStr::new("Contents")) {
        return None;
    }
    let bundle_path = contents_dir.parent()?;
    if bundle_path.extension() != Some(OsStr::new("app")) {
        return None;
    }
    Some((
        bundle_path.to_path_buf(),
        PathBuf::from("Contents").join("MacOS").join(exe_name),
    ))
}

fn probe_dir_writable(dir: &Path) -> bool {
    let nonce = PROBE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let probe = dir.join(format!(
        ".meowoo-update-write-probe-{}-{nonce}",
        std::process::id()
    ));
    let mut open = OpenOptions::new();
    open.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        open.mode(0o600);
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        open.custom_flags(crate::util::O_NOFOLLOW);
    }
    match open.open(&probe) {
        Ok(file) => {
            drop(file);
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

fn is_path_writable(path: &Path) -> bool {
    run_command_with_timeout(
        Command::new("/bin/test").arg("-w").arg(path),
        None,
        PATH_WRITABLE_PROBE_TIMEOUT,
    )
    .is_ok_and(|out| out.status.success())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    fn create_fake_bundle_exe(parent: &Path) -> PathBuf {
        let exe = parent.join("Meowoo.app/Contents/MacOS/meowoo");
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(&exe, b"#!/bin/sh\n").unwrap();
        exe
    }

    #[test]
    fn evaluates_replaceable_and_all_manual_degradation_reasons() {
        let tmp = tempfile::tempdir().unwrap();
        let exe = create_fake_bundle_exe(tmp.path());

        assert_eq!(
            evaluate_install_capability_for_os(false, &exe, false, false, true),
            InstallEnvEvaluation::ManualOnly(ManualUpdateReason::UnsupportedPlatform)
        );
        assert_eq!(
            evaluate_install_capability(&exe, true, false, true),
            InstallEnvEvaluation::ManualOnly(ManualUpdateReason::DevelopmentBuild)
        );
        assert_eq!(
            evaluate_install_capability(&exe, false, true, true),
            InstallEnvEvaluation::ManualOnly(ManualUpdateReason::DevelopmentBuild)
        );
        assert_eq!(
            evaluate_install_capability(&tmp.path().join("meowoo"), false, false, true),
            InstallEnvEvaluation::ManualOnly(ManualUpdateReason::DevelopmentBuild)
        );
        assert_eq!(
            evaluate_install_capability(&exe, false, false, false),
            InstallEnvEvaluation::ManualOnly(ManualUpdateReason::MissingPublicKey)
        );

        let eval = evaluate_install_capability(&exe, false, false, true);
        assert_eq!(
            eval,
            InstallEnvEvaluation::Replaceable {
                bundle_path: tmp.path().join("Meowoo.app"),
                exe_rel: PathBuf::from("Contents/MacOS/meowoo"),
            }
        );

        // AppTranslocation path degrades cleanly.
        let trans_dir = tmp.path().join("AppTranslocation/ABC123/d");
        let trans_exe = create_fake_bundle_exe(&trans_dir);
        assert_eq!(
            evaluate_install_capability(&trans_exe, false, false, true),
            InstallEnvEvaluation::ManualOnly(ManualUpdateReason::AppTranslocation)
        );

        // Read-only parent directory degrades cleanly.
        let ro_dir = tmp.path().join("readonly-apps");
        let ro_exe = create_fake_bundle_exe(&ro_dir);
        fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o555)).unwrap();
        let ro_eval = evaluate_install_capability(&ro_exe, false, false, true);
        fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            ro_eval,
            InstallEnvEvaluation::ManualOnly(ManualUpdateReason::ReadOnlyDirectory)
        );

        let ro_bundle_parent = tmp.path().join("writable-apps");
        let ro_bundle_exe = create_fake_bundle_exe(&ro_bundle_parent);
        let ro_bundle = ro_bundle_parent.join("Meowoo.app");
        fs::set_permissions(&ro_bundle, fs::Permissions::from_mode(0o555)).unwrap();
        let ro_bundle_eval = evaluate_install_capability(&ro_bundle_exe, false, false, true);
        fs::set_permissions(&ro_bundle, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            ro_bundle_eval,
            InstallEnvEvaluation::ManualOnly(ManualUpdateReason::ReadOnlyDirectory)
        );
    }

    #[test]
    fn embedded_public_key_validation_accepts_all_three_formats_and_degrades_malformed() {
        use base64::Engine as _;
        use base64::engine::general_purpose::STANDARD as BASE64;
        use ed25519_dalek::SigningKey;

        let vk_bytes = SigningKey::from_bytes(&[3u8; 32])
            .verifying_key()
            .to_bytes();
        let raw_b64 = BASE64.encode(vk_bytes);
        let mut spki = vec![
            0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
        ];
        spki.extend_from_slice(&vk_bytes);
        let spki_b64 = BASE64.encode(&spki);
        let pem = format!("-----BEGIN PUBLIC KEY-----\n{spki_b64}\n-----END PUBLIC KEY-----\n");

        assert!(has_valid_embedded_public_key(Some(&raw_b64)));
        assert!(has_valid_embedded_public_key(Some(&spki_b64)));
        assert!(has_valid_embedded_public_key(Some(&pem)));
        assert!(!has_valid_embedded_public_key(None));
        assert!(!has_valid_embedded_public_key(Some("")));
        assert!(!has_valid_embedded_public_key(Some("malformed-not-a-key")));

        let tmp = tempfile::tempdir().unwrap();
        let exe = create_fake_bundle_exe(tmp.path());
        assert_eq!(
            evaluate_install_capability(
                &exe,
                false,
                false,
                has_valid_embedded_public_key(Some("malformed-not-a-key"))
            ),
            InstallEnvEvaluation::ManualOnly(ManualUpdateReason::MissingPublicKey)
        );
    }
}
