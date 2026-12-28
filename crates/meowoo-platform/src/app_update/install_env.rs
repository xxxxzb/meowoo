//! Runtime install-location evaluation determining whether the current `.app` bundle
//! supports atomic in-place replacement or must degrade safely to manual download.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use std::time::Duration;

use meowoo_model::{ManualUpdateReason, UpdateCapability};

use super::EMBEDDED_UPDATE_PUBLIC_KEY;
use super::verify::parse_verifying_key_base64;
use crate::util::{self, has_app_translocation_component, run_command_with_timeout};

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
        is_debug_build || is_dev_env,
        has_public_key,
    )
}

fn evaluate_install_capability_for_os(
    is_macos: bool,
    exe_path: &Path,
    development: bool,
    has_public_key: bool,
) -> InstallEnvEvaluation {
    if !is_macos {
        return InstallEnvEvaluation::ManualOnly(ManualUpdateReason::UnsupportedPlatform);
    }
    let bundle = exe_path.ancestors().nth(3);
    let (Some(bundle), Some(dir), Some(name)) = (bundle, exe_path.parent(), exe_path.file_name())
    else {
        return InstallEnvEvaluation::ManualOnly(ManualUpdateReason::DevelopmentBuild);
    };
    if development
        || !dir.ends_with("Contents/MacOS")
        || bundle.extension().is_none_or(|ext| ext != "app")
    {
        return InstallEnvEvaluation::ManualOnly(ManualUpdateReason::DevelopmentBuild);
    }
    if has_app_translocation_component(exe_path) {
        return InstallEnvEvaluation::ManualOnly(ManualUpdateReason::AppTranslocation);
    }

    if !fs::symlink_metadata(bundle).is_ok_and(|meta| meta.is_dir())
        || !bundle
            .parent()
            .is_some_and(|dir| probe_replacement(dir, bundle))
    {
        return InstallEnvEvaluation::ManualOnly(ManualUpdateReason::ReadOnlyDirectory);
    }

    if !has_public_key {
        return InstallEnvEvaluation::ManualOnly(ManualUpdateReason::MissingPublicKey);
    }

    InstallEnvEvaluation::Replaceable {
        bundle_path: bundle.to_owned(),
        exe_rel: Path::new("Contents/MacOS").join(name),
    }
}

fn probe_replacement(dir: &Path, bundle: &Path) -> bool {
    let probe = util::temp_path(dir, ".meowoo-update-write-probe");
    if util::exclusive_file_options(0o600).open(&probe).is_err() {
        return false;
    }
    let _ = fs::remove_file(probe);
    let mut test = Command::new("/bin/test");
    test.arg("-w").arg(bundle);
    run_command_with_timeout(&mut test, None, PATH_WRITABLE_PROBE_TIMEOUT)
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
    fn install_location_failures_take_precedence_over_missing_key_and_leave_no_probe() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let exe = create_fake_bundle_exe(tmp.path());
        let alias = tmp.path().join("Linked.app");
        symlink(tmp.path().join("Meowoo.app"), &alias).unwrap();
        let evaluate = |path: &Path| evaluate_install_capability_for_os(true, path, false, false);
        assert_eq!(
            evaluate(&alias.join("Contents/MacOS/meowoo")),
            InstallEnvEvaluation::ManualOnly(ManualUpdateReason::ReadOnlyDirectory)
        );
        assert_eq!(
            evaluate(&exe),
            InstallEnvEvaluation::ManualOnly(ManualUpdateReason::MissingPublicKey)
        );
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 2);
        let moved = tmp
            .path()
            .join("AppTranslocation/Other.app/Contents/MacOS/exe");
        assert_eq!(
            evaluate(&moved),
            InstallEnvEvaluation::ManualOnly(ManualUpdateReason::AppTranslocation)
        );
        assert_eq!(
            evaluate(&moved.with_file_name("..")),
            InstallEnvEvaluation::ManualOnly(ManualUpdateReason::DevelopmentBuild)
        );
    }

    #[test]
    fn evaluates_replaceable_and_all_manual_degradation_reasons() {
        let tmp = tempfile::tempdir().unwrap();
        let exe = create_fake_bundle_exe(tmp.path());

        assert_eq!(
            evaluate_install_capability_for_os(false, &exe, false, true),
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

        let trans_dir = tmp.path().join("AppTranslocation/ABC123/d");
        let trans_exe = create_fake_bundle_exe(&trans_dir);
        assert_eq!(
            evaluate_install_capability(&trans_exe, false, false, true),
            InstallEnvEvaluation::ManualOnly(ManualUpdateReason::AppTranslocation)
        );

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
