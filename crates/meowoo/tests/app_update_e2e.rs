//! Cross-process E2E verification for the pure-Rust macOS application self-update pipeline:
//! 1. Full normal upgrade via loopback HTTP manifest/zip -> Ed25519+SHA256+Info.plist -> real `meowoo --apply-app-update` helper -> ready handshake -> cleanup.
//! 2. Negative security rejections (tampered zip, wrong public key, valid signed older replay/downgrade).
//! 3. Non-replaceable environment degradation (AppTranslocation, read-only dir, bare dev binary).
//! 4. Destructive rollback (early crashing new `.app` and hanging/non-ready new `.app` both restore old `.app`, write rollback notice, and relaunch old `.app`).
//! 5. Launch Services args, `codesign --verify -R` args, and Python manifest generator <-> Rust verifier compatibility.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use ed25519_dalek::SigningKey;
use meowoo_model::{AppVersion, ManualUpdateReason};
use meowoo_platform::app_update::{
    AppUpdateClient, ArchiveExpectation, BundleCodeSignPolicy, ENV_UPDATE_READY_FILE,
    ENV_UPDATE_READY_TOKEN, ENV_UPDATE_ROLLED_BACK, HELPER_PID_FILENAME, InstallEnvEvaluation,
    LaunchModeArg, PlatformAsset, ProxyRoute, ROLLBACK_NOTICE_FILENAME, UpdateManifest, UrlPolicy,
    VerifyError, acknowledge_update_ready_from_env, build_codesign_verify_args,
    build_launch_services_args, cleanup_stale_update_artifacts, consume_rollback_notice,
    evaluate_install_capability, has_valid_embedded_public_key, prepare_same_volume_handoff,
    sign_canonical_payload, terminate_bundle_processes, unpack_and_verify_app_bundle,
    validate_manifest_for_arch, verify_archive_file, verify_bundle_codesign,
};
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;

const MEOWOO_BIN: &str = env!("CARGO_BIN_EXE_meowoo");

enum FakeBundleBehavior {
    /// Writes `$MEOWOO_UPDATE_READY_TOKEN` to `$MEOWOO_UPDATE_READY_FILE` (and optional version marker).
    Healthy { marker_file: PathBuf },
    /// Invokes real Rust `acknowledge_update_ready_from_env` + `cleanup_stale_update_artifacts`
    /// inside the newly launched process (mimicking a Release build startup).
    HealthyWithStartupCleanup {
        apps_dir: PathBuf,
        updates_dir: PathBuf,
        marker_file: PathBuf,
    },
    /// Crashes immediately with exit code 42 without writing ready file.
    CrashImmediately,
    /// Hangs without writing ready file until killed by helper timeout.
    HangWithoutReady,
    /// Spawns a background `sleep 30` child subprocess, records its PID, and hangs without ready.
    HangWithSubprocess { child_pid_file: PathBuf },
}

fn build_fake_app_bundle(
    parent_dir: &Path,
    version: &str,
    behavior: &FakeBundleBehavior,
) -> PathBuf {
    let app_dir = parent_dir.join("Meowoo.app");
    let macos_dir = app_dir.join("Contents/MacOS");
    fs::create_dir_all(&macos_dir).expect("create fake bundle dirs");

    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleExecutable</key>
  <string>meowoo</string>
  <key>CFBundleIdentifier</key>
  <string>app.meowoo</string>
  <key>CFBundleName</key>
  <string>Meowoo</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>{version}</string>
</dict>
</plist>
"#
    );
    fs::write(app_dir.join("Contents/Info.plist"), plist).expect("write Info.plist");

    let script = match behavior {
        FakeBundleBehavior::Healthy { marker_file } => {
            let marker = marker_file.to_string_lossy();
            format!(
                "#!/bin/sh\nset -eu\nif [ -n \"${{MEOWOO_UPDATE_READY_FILE:-}}\" ]; then\n  printf '%s' \"${{MEOWOO_UPDATE_READY_TOKEN:-ready}}\" > \"${{MEOWOO_UPDATE_READY_FILE}}\"\nfi\nprintf '%s|%s\\n' \"{version}\" \"${{MEOWOO_UPDATE_ROLLED_BACK:-}}\" >> \"{marker}\"\n"
            )
        }
        FakeBundleBehavior::HealthyWithStartupCleanup {
            apps_dir,
            updates_dir,
            marker_file,
        } => {
            let test_exe = std::env::current_exe().expect("current test exe");
            format!(
                "#!/bin/sh\nset -eu\nexport MEOWOO_TEST_APPS_DIR=\"{}\"\nexport MEOWOO_TEST_UPDATES_DIR=\"{}\"\nexport MEOWOO_TEST_MARKER_FILE=\"{}\"\nexport MEOWOO_TEST_VERSION=\"{version}\"\nexec \"{}\" --exact helper_child_simulate_new_app_startup --ignored --nocapture\n",
                apps_dir.display(),
                updates_dir.display(),
                marker_file.display(),
                test_exe.display(),
            )
        }
        FakeBundleBehavior::CrashImmediately => "#!/bin/sh\nexit 42\n".to_string(),
        FakeBundleBehavior::HangWithoutReady => "#!/bin/sh\nsleep 30\n".to_string(),
        FakeBundleBehavior::HangWithSubprocess { child_pid_file } => {
            let pid_file = child_pid_file.to_string_lossy();
            format!(
                "#!/bin/sh\n/bin/sleep 30 &\nchild_pid=$!\nprintf '%s\\n' \"$child_pid\" > \"{pid_file}\"\nwait\n"
            )
        }
    };

    let exe_path = macos_dir.join("meowoo");
    fs::write(&exe_path, script).expect("write fake executable");
    fs::set_permissions(&exe_path, fs::Permissions::from_mode(0o755)).expect("chmod +x");
    app_dir
}

fn zip_app_bundle_with_ditto(app_bundle: &Path, zip_path: &Path) -> Vec<u8> {
    let status = Command::new("/usr/bin/ditto")
        .args(["-c", "-k", "--sequesterRsrc", "--keepParent"])
        .arg(app_bundle)
        .arg(zip_path)
        .status()
        .expect("run ditto -c -k");
    assert!(status.success(), "ditto zip failed: {status}");
    fs::read(zip_path).expect("read created zip")
}

fn read_bundle_short_version(app_bundle: &Path) -> String {
    let out = Command::new("/usr/bin/plutil")
        .args(["-convert", "json", "-o", "-"])
        .arg(app_bundle.join("Contents/Info.plist"))
        .output()
        .expect("run plutil");
    assert!(out.status.success(), "plutil failed");
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).expect("parse plist json");
    json["CFBundleShortVersionString"]
        .as_str()
        .expect("CFBundleShortVersionString")
        .to_string()
}

fn spawn_loopback_file_server(
    listener: TcpListener,
    routes: BTreeMap<String, Vec<u8>>,
) -> tokio::task::JoinHandle<()> {
    let routes = Arc::new(routes);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let routes = Arc::clone(&routes);
            tokio::spawn(async move {
                let mut req_buf = [0u8; 4096];
                let Ok(n) = stream.read(&mut req_buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&req_buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/");
                if let Some(body) = routes.get(path) {
                    let content_type = if path.ends_with(".json") {
                        "application/json"
                    } else {
                        "application/zip"
                    };
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(header.as_bytes()).await;
                    let _ = stream.write_all(body).await;
                } else {
                    let _ = stream
                        .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                }
                let _ = stream.shutdown().await;
            });
        }
    })
}

fn build_signed_manifest_json(
    port: u16,
    version: &str,
    arch: &str,
    zip_bytes: &[u8],
    signing_seed: &[u8; 32],
) -> Vec<u8> {
    let asset_name = format!("Meowoo-{version}-macos-{arch}.zip");
    let sha = hex::encode(Sha256::digest(zip_bytes));
    let signature = sign_canonical_payload(
        signing_seed,
        version,
        arch,
        &asset_name,
        zip_bytes.len() as u64,
        &sha,
    );
    let mut platforms = BTreeMap::new();
    platforms.insert(
        format!("macos-{arch}"),
        PlatformAsset {
            asset_name: asset_name.clone(),
            url: format!("http://127.0.0.1:{port}/{asset_name}"),
            size: zip_bytes.len() as u64,
            sha256: sha,
            signature,
        },
    );
    let manifest = UpdateManifest {
        schema_version: 1,
        version: version.into(),
        published_at: "2026-12-03T00:00:00Z".into(),
        release_url: format!("http://127.0.0.1:{port}/releases/tag/v{version}"),
        notes: Some("E2E test release".into()),
        platforms,
    };
    serde_json::to_vec(&manifest).expect("serialize manifest")
}

fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    pred()
}

fn list_hidden_update_siblings(parent: &Path) -> Vec<String> {
    fs::read_dir(parent)
        .expect("read apps dir")
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| name.contains(".stage-") || name.contains(".old-"))
        .collect()
}

fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let Ok(out) = Command::new("/bin/kill")
        .args(["-0", &pid.to_string()])
        .stdin(Stdio::null())
        .output()
    else {
        return false;
    };
    out.status.success() || String::from_utf8_lossy(&out.stderr).contains("Operation not permitted")
}

struct PidCleanupGuard(Vec<u32>);

impl Drop for PidCleanupGuard {
    fn drop(&mut self) {
        for &pid in &self.0 {
            if pid > 1 && is_pid_alive(pid) {
                let _ = Command::new("/bin/kill")
                    .args(["-KILL", &pid.to_string()])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
        }
    }
}

/// Child test helper invoked by `e2e_new_app_startup_cleanup_preserves_active_stage_and_ready_token`
/// to mimic a Release build's startup handshake + immediate `cleanup_stale_update_artifacts`.
#[test]
#[ignore = "internal cross-process child helper"]
fn helper_child_simulate_new_app_startup() {
    let apps_dir =
        PathBuf::from(std::env::var("MEOWOO_TEST_APPS_DIR").expect("MEOWOO_TEST_APPS_DIR"));
    let updates_dir =
        PathBuf::from(std::env::var("MEOWOO_TEST_UPDATES_DIR").expect("MEOWOO_TEST_UPDATES_DIR"));
    let marker_file =
        PathBuf::from(std::env::var("MEOWOO_TEST_MARKER_FILE").expect("MEOWOO_TEST_MARKER_FILE"));
    let version = std::env::var("MEOWOO_TEST_VERSION").expect("MEOWOO_TEST_VERSION");

    let ready_file =
        PathBuf::from(std::env::var(ENV_UPDATE_READY_FILE).expect("MEOWOO_UPDATE_READY_FILE"));
    let stage_dir = ready_file
        .parent()
        .expect("ready file parent stage_dir")
        .to_path_buf();

    // 1. Run startup cleanup BEFORE writing ready.token: helper is definitely still waiting,
    //    and active stage_dir + helper.pid must NOT be swept even though old_pid is dead.
    cleanup_stale_update_artifacts(&updates_dir, Some(&apps_dir), Some("Meowoo.app"));
    assert!(
        stage_dir.is_dir(),
        "cleanup_stale_update_artifacts must preserve active stage_dir"
    );
    assert!(
        stage_dir.join(HELPER_PID_FILENAME).is_file(),
        "helper must write live helper.pid into stage_dir before launching new app"
    );

    // 2. Acknowledge readiness and IMMEDIATELY run startup cleanup again (exact Release startup order).
    let acked = acknowledge_update_ready_from_env().expect("acknowledge readiness");
    assert!(
        acked,
        "expected MEOWOO_UPDATE_READY_FILE to be acknowledged"
    );
    cleanup_stale_update_artifacts(&updates_dir, Some(&apps_dir), Some("Meowoo.app"));

    fs::write(&marker_file, format!("{version}|cleanup-safe\n")).expect("write marker");
}

/// Child test helper invoked inside a fake Mach-O `Meowoo.app/Contents/MacOS/meowoo`
/// by `e2e_terminate_bundle_processes_kills_hung_macho_bundle_and_descendants`.
#[test]
#[ignore = "internal cross-process child helper"]
fn helper_child_hang_with_subprocess() {
    let pids_file =
        PathBuf::from(std::env::var("MEOWOO_TEST_PIDS_FILE").expect("MEOWOO_TEST_PIDS_FILE"));
    let mut sub = Command::new("/bin/sleep")
        .arg("30")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn sleep subprocess");
    let content = format!("{}\n{}\n", std::process::id(), sub.id());
    let tmp_path = pids_file.with_extension("tmp");
    fs::write(&tmp_path, content).expect("write pids tmp");
    fs::rename(&tmp_path, &pids_file).expect("rename pids file");
    let _ = sub.wait();
}

#[tokio::test]
async fn e2e_normal_upgrade_fetches_verifies_swaps_handshakes_and_cleans_up() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let apps_dir = tmp.path().join("Applications");
    let build_v2_dir = tmp.path().join("build-v2");
    let updates_dir = tmp.path().join("updates");
    fs::create_dir_all(&apps_dir).unwrap();
    fs::create_dir_all(&build_v2_dir).unwrap();
    fs::create_dir_all(&updates_dir).unwrap();

    let marker_file = tmp.path().join("launch-marker.txt");
    let target_app = build_fake_app_bundle(
        &apps_dir,
        "0.2.0",
        &FakeBundleBehavior::Healthy {
            marker_file: marker_file.clone(),
        },
    );
    let v2_app = build_fake_app_bundle(
        &build_v2_dir,
        "0.3.0",
        &FakeBundleBehavior::Healthy {
            marker_file: marker_file.clone(),
        },
    );
    let zip_path = tmp.path().join("Meowoo-0.3.0-macos-arm64.zip");
    let zip_bytes = zip_app_bundle_with_ditto(&v2_app, &zip_path);

    let seed = [42u8; 32];
    let pk_b64 = BASE64.encode(SigningKey::from_bytes(&seed).verifying_key().to_bytes());

    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind loopback server");
    let port = listener.local_addr().expect("local addr").port();
    let manifest_bytes = build_signed_manifest_json(port, "0.3.0", "arm64", &zip_bytes, &seed);
    let mut routes = BTreeMap::new();
    routes.insert("/manifest.json".into(), manifest_bytes);
    routes.insert("/Meowoo-0.3.0-macos-arm64.zip".into(), zip_bytes.clone());
    let server = spawn_loopback_file_server(listener, routes);

    let client = AppUpdateClient::new(ProxyRoute::Direct, UrlPolicy::AllowLoopbackHttpForTesting)
        .expect("client");
    let rel = client
        .fetch_manifest(&format!("http://127.0.0.1:{port}/manifest.json"), "arm64")
        .await
        .expect("fetch manifest");
    assert_eq!(rel.version_str, "0.3.0");

    let downloaded_zip = updates_dir.join("downloaded.zip");
    let mut progress_seen = false;
    let dl = client
        .download_archive_to_file(&rel.asset.url, rel.asset.size, &downloaded_zip, |r, t| {
            assert!(r <= t);
            progress_seen = true;
        })
        .await
        .expect("download archive");
    assert!(progress_seen);
    assert_eq!(dl.size_bytes, rel.asset.size);

    let current = AppVersion::new(0, 2, 0);
    verify_archive_file(
        &downloaded_zip,
        &ArchiveExpectation {
            current_version: &current,
            expected_version: &rel.version_str,
            expected_arch: "arm64",
            expected_asset_name: &rel.asset.asset_name,
            expected_size: rel.asset.size,
            expected_sha256: &rel.asset.sha256,
            signature_b64: &rel.asset.signature,
            public_key_b64: &pk_b64,
        },
    )
    .expect("verify archive signature");

    let unpacked_app = unpack_and_verify_app_bundle(
        &downloaded_zip,
        &updates_dir,
        "0.3.0",
        &BundleCodeSignPolicy::Skip,
    )
    .expect("unpack and verify Info.plist");

    // Spawn a short-lived dummy parent process so the real `meowoo --apply-app-update` helper
    // exercises real PID exit waiting before performing the atomic `.app` swap.
    let mut parent_proc = Command::new("/bin/sleep")
        .arg("0.2")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn dummy parent");
    let parent_pid = parent_proc.id();

    let notice_path = tmp.path().join(ROLLBACK_NOTICE_FILENAME);
    let mut handoff = prepare_same_volume_handoff(
        &target_app,
        &unpacked_app,
        Path::new(MEOWOO_BIN),
        "0.3.0",
        Some(notice_path.clone()),
        LaunchModeArg::DirectExec,
    )
    .expect("prepare same-volume 0700 handoff");
    handoff.args.wait_pid = parent_pid;
    handoff.args.wait_timeout_ms = 5_000;
    handoff.args.ready_timeout_ms = 5_000;

    // Verify 0700 permissions on private sibling staging dir before handoff runs.
    let stage_mode = fs::symlink_metadata(&handoff.stage_dir)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(stage_mode, 0o700, "stage dir must be 0700");

    // Run real compiled `meowoo` binary as detached helper and wait for completion.
    let mut helper = Command::new(&handoff.helper_bin)
        .args(handoff.args.to_cli_args())
        .current_dir(&handoff.stage_dir)
        .spawn()
        .expect("spawn real meowoo helper");
    let _ = parent_proc.wait();
    let helper_status = helper.wait().expect("wait helper");
    assert!(
        helper_status.success(),
        "real meowoo --apply-app-update helper failed: {helper_status}"
    );

    assert_eq!(read_bundle_short_version(&target_app), "0.3.0");
    let marker = fs::read_to_string(&marker_file).expect("new app wrote launch marker");
    assert!(
        marker.contains("0.3.0|"),
        "expected v0.3.0 launch marker, got: {marker}"
    );
    assert!(
        !notice_path.exists(),
        "successful upgrade must not write rollback notice"
    );
    assert!(
        list_hidden_update_siblings(&apps_dir).is_empty(),
        "all .stage-* and .old-* siblings must be cleaned up after success: {:?}",
        list_hidden_update_siblings(&apps_dir)
    );

    server.abort();
}

#[test]
fn e2e_security_rejections_preserve_original_bundle_untouched() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let apps_dir = tmp.path().join("Applications");
    let build_dir = tmp.path().join("build");
    fs::create_dir_all(&apps_dir).unwrap();
    fs::create_dir_all(&build_dir).unwrap();

    let marker = tmp.path().join("m.txt");
    let orig_app = build_fake_app_bundle(
        &apps_dir,
        "0.2.0",
        &FakeBundleBehavior::Healthy {
            marker_file: marker.clone(),
        },
    );
    let candidate_app = build_fake_app_bundle(
        &build_dir,
        "0.3.0",
        &FakeBundleBehavior::Healthy {
            marker_file: marker,
        },
    );
    let zip_path = tmp.path().join("Meowoo-0.3.0-macos-arm64.zip");
    let zip_bytes = zip_app_bundle_with_ditto(&candidate_app, &zip_path);
    let sha = hex::encode(Sha256::digest(&zip_bytes));

    let good_seed = [11u8; 32];
    let good_pk = BASE64.encode(
        SigningKey::from_bytes(&good_seed)
            .verifying_key()
            .to_bytes(),
    );
    let wrong_pk = BASE64.encode(
        SigningKey::from_bytes(&[22u8; 32])
            .verifying_key()
            .to_bytes(),
    );

    let sig_v3 = sign_canonical_payload(
        &good_seed,
        "0.3.0",
        "arm64",
        "Meowoo-0.3.0-macos-arm64.zip",
        zip_bytes.len() as u64,
        &sha,
    );

    // 1. Tampered zip bytes on disk -> Sha256Mismatch
    let tampered_path = tmp.path().join("tampered.zip");
    let mut tampered = zip_bytes.clone();
    tampered[0] ^= 0x55;
    fs::write(&tampered_path, &tampered).unwrap();
    let cur = AppVersion::new(0, 2, 0);
    assert!(matches!(
        verify_archive_file(
            &tampered_path,
            &ArchiveExpectation {
                current_version: &cur,
                expected_version: "0.3.0",
                expected_arch: "arm64",
                expected_asset_name: "Meowoo-0.3.0-macos-arm64.zip",
                expected_size: zip_bytes.len() as u64,
                expected_sha256: &sha,
                signature_b64: &sig_v3,
                public_key_b64: &good_pk,
            },
        ),
        Err(VerifyError::Sha256Mismatch)
    ));

    // 2. Wrong public key -> SignatureVerificationFailed
    assert!(matches!(
        verify_archive_file(
            &zip_path,
            &ArchiveExpectation {
                current_version: &cur,
                expected_version: "0.3.0",
                expected_arch: "arm64",
                expected_asset_name: "Meowoo-0.3.0-macos-arm64.zip",
                expected_size: zip_bytes.len() as u64,
                expected_sha256: &sha,
                signature_b64: &sig_v3,
                public_key_b64: &wrong_pk,
            },
        ),
        Err(VerifyError::SignatureVerificationFailed)
    ));

    // 3. Valid signed older version replayed as downgrade -> NotNewerVersion
    let sig_v1 = sign_canonical_payload(
        &good_seed,
        "0.1.9",
        "arm64",
        "Meowoo-0.1.9-macos-arm64.zip",
        zip_bytes.len() as u64,
        &sha,
    );
    assert!(matches!(
        verify_archive_file(
            &zip_path,
            &ArchiveExpectation {
                current_version: &cur,
                expected_version: "0.1.9",
                expected_arch: "arm64",
                expected_asset_name: "Meowoo-0.1.9-macos-arm64.zip",
                expected_size: zip_bytes.len() as u64,
                expected_sha256: &sha,
                signature_b64: &sig_v1,
                public_key_b64: &good_pk,
            },
        ),
        Err(VerifyError::NotNewerVersion { .. })
    ));

    // Original bundle must remain completely untouched at 0.2.0.
    assert_eq!(read_bundle_short_version(&orig_app), "0.2.0");
}

#[test]
fn e2e_non_replaceable_environments_degrade_safely_without_mutating_target() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let marker = tmp.path().join("noop.txt");

    // 1. AppTranslocation path
    let trans_root = tmp.path().join("AppTranslocation/F00B4R/d");
    let trans_app = build_fake_app_bundle(
        &trans_root,
        "0.2.0",
        &FakeBundleBehavior::Healthy {
            marker_file: marker.clone(),
        },
    );
    let trans_exe = trans_app.join("Contents/MacOS/meowoo");
    assert_eq!(
        evaluate_install_capability(&trans_exe, false, false, true),
        InstallEnvEvaluation::ManualOnly(ManualUpdateReason::AppTranslocation)
    );
    assert_eq!(read_bundle_short_version(&trans_app), "0.2.0");

    // 2. Read-only directory (0555)
    let ro_dir = tmp.path().join("ReadOnlyApps");
    let ro_app = build_fake_app_bundle(
        &ro_dir,
        "0.2.0",
        &FakeBundleBehavior::Healthy {
            marker_file: marker,
        },
    );
    let ro_exe = ro_app.join("Contents/MacOS/meowoo");
    fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o555)).unwrap();
    let ro_eval = evaluate_install_capability(&ro_exe, false, false, true);
    fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        ro_eval,
        InstallEnvEvaluation::ManualOnly(ManualUpdateReason::ReadOnlyDirectory)
    );
    assert_eq!(read_bundle_short_version(&ro_app), "0.2.0");

    // 3. Bare development binary outside .app
    let dev_bin = tmp.path().join("target/debug/meowoo");
    fs::create_dir_all(dev_bin.parent().unwrap()).unwrap();
    fs::write(&dev_bin, b"dev-binary").unwrap();
    assert_eq!(
        evaluate_install_capability(&dev_bin, false, false, true),
        InstallEnvEvaluation::ManualOnly(ManualUpdateReason::DevelopmentBuild)
    );
}

#[test]
fn e2e_new_app_startup_cleanup_preserves_active_stage_and_ready_token() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let apps_dir = tmp.path().join("Applications");
    let build_v2_dir = tmp.path().join("build-v2");
    let updates_dir = tmp.path().join("updates");
    fs::create_dir_all(&apps_dir).unwrap();
    fs::create_dir_all(&build_v2_dir).unwrap();
    fs::create_dir_all(&updates_dir).unwrap();

    let marker_file = tmp.path().join("startup-cleanup-marker.txt");
    let target_app = build_fake_app_bundle(
        &apps_dir,
        "0.2.0",
        &FakeBundleBehavior::Healthy {
            marker_file: marker_file.clone(),
        },
    );
    let v2_app = build_fake_app_bundle(
        &build_v2_dir,
        "0.3.0",
        &FakeBundleBehavior::HealthyWithStartupCleanup {
            apps_dir: apps_dir.clone(),
            updates_dir,
            marker_file: marker_file.clone(),
        },
    );

    // Obtain a guaranteed-dead old app PID so `.stage-<dead_old_pid>-*` reproduces the exact
    // Release startup condition where the old app has already exited before v0.3.0 launches.
    let mut exited_old_app = Command::new("/usr/bin/true")
        .spawn()
        .expect("spawn exited old app");
    let dead_old_pid = exited_old_app.id();
    let _ = exited_old_app.wait();
    assert!(!is_pid_alive(dead_old_pid), "old app PID must be dead");

    let notice_path = tmp.path().join(ROLLBACK_NOTICE_FILENAME);
    let mut handoff = prepare_same_volume_handoff(
        &target_app,
        &v2_app,
        Path::new(MEOWOO_BIN),
        "0.3.0",
        Some(notice_path.clone()),
        LaunchModeArg::DirectExec,
    )
    .expect("prepare handoff");

    // Rename stage_dir so its encoded PID is `dead_old_pid` (not the live test runner PID).
    let dead_stage_dir = apps_dir.join(format!(".Meowoo.app.stage-{dead_old_pid}-1"));
    fs::rename(&handoff.stage_dir, &dead_stage_dir).expect("rename stage dir to dead old pid");
    handoff.stage_dir = dead_stage_dir.clone();
    handoff.helper_bin = dead_stage_dir.join("meowoo-updater-helper");
    handoff.args.stage_dir = dead_stage_dir.clone();
    handoff.args.staged_app = dead_stage_dir.join("Meowoo.app");
    handoff.args.ready_file = dead_stage_dir.join("ready.token");
    handoff.args.wait_pid = dead_old_pid;
    handoff.args.wait_timeout_ms = 5_000;
    handoff.args.ready_timeout_ms = 10_000;

    // Plant an unrelated stale dead-PID stage dir to verify real stale artifacts ARE still swept.
    let unrelated_stale = apps_dir.join(".Meowoo.app.stage-999999-stale");
    fs::create_dir_all(&unrelated_stale).unwrap();

    let helper_status = Command::new(&handoff.helper_bin)
        .args(handoff.args.to_cli_args())
        .current_dir(&handoff.stage_dir)
        .status()
        .expect("run real meowoo helper");
    assert!(
        helper_status.success(),
        "helper must succeed without self-rollback when new app runs startup cleanup: {helper_status}"
    );

    assert_eq!(read_bundle_short_version(&target_app), "0.3.0");
    let marker = fs::read_to_string(&marker_file).expect("new app wrote startup marker");
    assert!(
        marker.contains("0.3.0|cleanup-safe"),
        "expected startup cleanup marker, got: {marker}"
    );
    assert!(
        !notice_path.exists(),
        "healthy upgrade must not write a rollback notice"
    );
    assert!(
        !unrelated_stale.exists(),
        "unrelated stale .stage-* dir should be swept by new app startup cleanup"
    );
    assert!(
        list_hidden_update_siblings(&apps_dir).is_empty(),
        "helper must clean up all .stage-* and .old-* siblings after success: {:?}",
        list_hidden_update_siblings(&apps_dir)
    );
}

#[test]
fn e2e_destructive_rollback_on_early_crash_and_hang_timeout_restores_and_relaunches_old_app() {
    for (case_name, ready_timeout_ms) in [
        ("early-crash", 4_000u64),
        ("hang-timeout", 600u64),
        ("hang-with-subprocess", 800u64),
    ] {
        let tmp = tempfile::tempdir().expect("tempdir");
        let apps_dir = tmp.path().join("Applications");
        let build_bad_dir = tmp.path().join("build-bad");
        fs::create_dir_all(&apps_dir).unwrap();
        fs::create_dir_all(&build_bad_dir).unwrap();

        let child_pid_file = tmp.path().join("hung-child.pid");
        let bad_behavior = match case_name {
            "early-crash" => FakeBundleBehavior::CrashImmediately,
            "hang-timeout" => FakeBundleBehavior::HangWithoutReady,
            "hang-with-subprocess" => FakeBundleBehavior::HangWithSubprocess {
                child_pid_file: child_pid_file.clone(),
            },
            _ => unreachable!(),
        };

        let relaunch_marker = tmp.path().join("relaunch-marker.txt");
        let target_app = build_fake_app_bundle(
            &apps_dir,
            "0.2.0",
            &FakeBundleBehavior::Healthy {
                marker_file: relaunch_marker.clone(),
            },
        );
        let bad_new_app = build_fake_app_bundle(&build_bad_dir, "0.3.0", &bad_behavior);

        let mut dummy_parent = Command::new("/usr/bin/true")
            .spawn()
            .expect("spawn exited parent");
        let parent_pid = dummy_parent.id();
        let _ = dummy_parent.wait();

        let notice_path = tmp.path().join(ROLLBACK_NOTICE_FILENAME);
        let mut handoff = prepare_same_volume_handoff(
            &target_app,
            &bad_new_app,
            Path::new(MEOWOO_BIN),
            "0.3.0",
            Some(notice_path.clone()),
            LaunchModeArg::DirectExec,
        )
        .expect("prepare rollback test handoff");
        handoff.args.wait_pid = parent_pid;
        handoff.args.wait_timeout_ms = 3_000;
        handoff.args.ready_timeout_ms = ready_timeout_ms;

        let status = Command::new(&handoff.helper_bin)
            .args(handoff.args.to_cli_args())
            .current_dir(&handoff.stage_dir)
            .status()
            .expect("run real meowoo helper");
        assert!(
            !status.success(),
            "{case_name}: helper must exit non-zero when rolling back"
        );

        // 0. For hang-with-subprocess, verify the spawned child subprocess was killed too.
        if case_name == "hang-with-subprocess" {
            let raw_pid = fs::read_to_string(&child_pid_file)
                .expect("hung bundle must have recorded its child subprocess PID");
            let child_pid: u32 = raw_pid.trim().parse().expect("valid child pid");
            let _guard = PidCleanupGuard(vec![child_pid]);
            let child_dead = wait_until(Duration::from_secs(2), || !is_pid_alive(child_pid));
            assert!(
                child_dead,
                "rollback under DirectExec left spawned subprocess pid={child_pid} alive"
            );
        }

        // 1. Original 0.2.0 app bundle is atomically restored.
        assert_eq!(
            read_bundle_short_version(&target_app),
            "0.2.0",
            "{case_name}: original bundle version must be restored"
        );

        // 2. Rollback notice is written and consumable.
        let notice = consume_rollback_notice(&notice_path)
            .unwrap_or_else(|| panic!("{case_name}: missing rollback notice"));
        assert_eq!(notice.failed_version, "0.3.0");
        assert!(!notice.reason.is_empty());

        // 3. Restored 0.2.0 app was relaunched with MEOWOO_UPDATE_ROLLED_BACK=0.3.0.
        let saw_relaunch = wait_until(Duration::from_secs(3), || {
            fs::read_to_string(&relaunch_marker)
                .map(|s| s.contains("0.2.0|0.3.0"))
                .unwrap_or(false)
        });
        assert!(
            saw_relaunch,
            "{case_name}: restored 0.2.0 app was not relaunched with MEOWOO_UPDATE_ROLLED_BACK=0.3.0"
        );

        // 4. No leftover .stage-* or .old-* directories remain.
        assert!(
            list_hidden_update_siblings(&apps_dir).is_empty(),
            "{case_name}: leftover hidden siblings: {:?}",
            list_hidden_update_siblings(&apps_dir)
        );
    }
}

#[test]
fn e2e_terminate_bundle_processes_kills_hung_macho_bundle_and_descendants() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let fake_app = tmp.path().join("Meowoo.app");
    let macos_dir = fake_app.join("Contents/MacOS");
    fs::create_dir_all(&macos_dir).unwrap();

    let plist = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleExecutable</key>
  <string>meowoo</string>
  <key>CFBundleIdentifier</key>
  <string>app.meowoo</string>
  <key>CFBundleShortVersionString</key>
  <string>0.3.0</string>
</dict>
</plist>
"#;
    fs::write(fake_app.join("Contents/Info.plist"), plist).unwrap();

    // Copy our real compiled Mach-O test binary into BOTH `<fake_app>/Contents/MacOS/meowoo`
    // and sibling `<fake_app>/Contents/MacOS/meowoo-window` so macOS `libproc::proc_pid::pidpath`
    // resolves both executables inside the dual-binary bundle.
    let fake_exe = macos_dir.join("meowoo");
    let fake_window_exe = macos_dir.join("meowoo-window");
    let current_exe = std::env::current_exe().expect("current test exe");
    fs::copy(&current_exe, &fake_exe).expect("copy Mach-O test executable into fake .app");
    fs::set_permissions(&fake_exe, fs::Permissions::from_mode(0o755)).unwrap();
    fs::copy(&current_exe, &fake_window_exe)
        .expect("copy sibling meowoo-window executable into fake .app");
    fs::set_permissions(&fake_window_exe, fs::Permissions::from_mode(0o755)).unwrap();

    let pids_file = tmp.path().join("macho-bundle.pids");
    let window_pids_file = tmp.path().join("macho-window.pids");
    // Double-fork via `/bin/sh` so launchd (PID 1) adopts and immediately reaps the detached
    // process on termination (identical to Launch Services), avoiding zombie artifacts in the test runner.
    let spawn_status = Command::new("/bin/sh")
        .args([
            "-c",
            "\"$1\" --exact helper_child_hang_with_subprocess --ignored --nocapture >/dev/null 2>&1 &",
            "sh",
        ])
        .arg(&fake_exe)
        .env("MEOWOO_TEST_PIDS_FILE", &pids_file)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("spawn detached fake Mach-O bundle process");
    assert!(spawn_status.success());

    let spawn_window_status = Command::new("/bin/sh")
        .args([
            "-c",
            "\"$1\" --exact helper_child_hang_with_subprocess --ignored --nocapture >/dev/null 2>&1 &",
            "sh",
        ])
        .arg(&fake_window_exe)
        .env("MEOWOO_TEST_PIDS_FILE", &window_pids_file)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("spawn detached fake Mach-O meowoo-window process");
    assert!(spawn_window_status.success());

    assert!(
        wait_until(Duration::from_secs(5), || pids_file.is_file()
            && window_pids_file.is_file()),
        "hung Mach-O bundle children did not record PIDs"
    );

    let lines: Vec<u32> = fs::read_to_string(&pids_file)
        .expect("read pids file")
        .lines()
        .map(|l| l.trim().parse::<u32>().expect("parse pid"))
        .collect();
    assert_eq!(lines.len(), 2, "expected parent + child pids: {lines:?}");
    let (parent_pid, child_pid) = (lines[0], lines[1]);

    let window_lines: Vec<u32> = fs::read_to_string(&window_pids_file)
        .expect("read window pids file")
        .lines()
        .map(|l| l.trim().parse::<u32>().expect("parse window pid"))
        .collect();
    assert_eq!(
        window_lines.len(),
        2,
        "expected window parent + child pids: {window_lines:?}"
    );
    let (window_pid, window_child_pid) = (window_lines[0], window_lines[1]);
    let _guard = PidCleanupGuard(vec![child_pid, parent_pid, window_child_pid, window_pid]);

    assert!(is_pid_alive(parent_pid), "bundle parent should be alive");
    assert!(is_pid_alive(child_pid), "bundle child should be alive");
    assert!(
        is_pid_alive(window_pid),
        "sibling meowoo-window should be alive"
    );

    // Excluded PIDs are never touched.
    assert!(terminate_bundle_processes(&fake_app, &[parent_pid, window_pid]).is_empty());
    assert!(is_pid_alive(parent_pid));
    assert!(is_pid_alive(window_pid));

    // Zero-unsafe bundle process termination kills BOTH `meowoo` + descendant AND sibling `meowoo-window` + descendant.
    let killed = terminate_bundle_processes(&fake_app, &[]);
    assert!(
        killed.contains(&parent_pid)
            && killed.contains(&child_pid)
            && killed.contains(&window_pid)
            && killed.contains(&window_child_pid),
        "expected meowoo ({parent_pid}/{child_pid}) and meowoo-window ({window_pid}/{window_child_pid}) in killed={killed:?}"
    );
    assert!(
        wait_until(Duration::from_secs(2), || !is_pid_alive(parent_pid)
            && !is_pid_alive(child_pid)
            && !is_pid_alive(window_pid)
            && !is_pid_alive(window_child_pid)),
        "bundle processes still alive after terminate_bundle_processes"
    );
}

#[test]
fn e2e_real_codesign_verify_accepts_inline_requirement_and_rejects_mismatch() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let app_dir = tmp.path().join("Meowoo.app");
    let macos_dir = app_dir.join("Contents/MacOS");
    fs::create_dir_all(&macos_dir).unwrap();

    let plist = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleExecutable</key>
  <string>meowoo</string>
  <key>CFBundleIdentifier</key>
  <string>app.meowoo</string>
  <key>CFBundleName</key>
  <string>Meowoo</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>0.3.0</string>
</dict>
</plist>
"#;
    fs::write(app_dir.join("Contents/Info.plist"), plist).unwrap();
    let exe_path = macos_dir.join("meowoo");
    fs::copy(
        std::env::current_exe().expect("current test exe"),
        &exe_path,
    )
    .expect("copy Mach-O executable for real codesign");
    fs::set_permissions(&exe_path, fs::Permissions::from_mode(0o755)).unwrap();

    let sign_out = Command::new("/usr/bin/codesign")
        .args(["--force", "--sign", "-", "--identifier", "app.meowoo"])
        .arg(&app_dir)
        .output()
        .expect("run /usr/bin/codesign");
    assert!(
        sign_out.status.success(),
        "ad-hoc codesign failed: {}",
        String::from_utf8_lossy(&sign_out.stderr)
    );

    verify_bundle_codesign(
        &app_dir,
        &BundleCodeSignPolicy::Requirement("identifier \"app.meowoo\"".into()),
    )
    .expect("bare requirement must get inline '=' prefix and succeed");

    verify_bundle_codesign(
        &app_dir,
        &BundleCodeSignPolicy::Requirement("=identifier \"app.meowoo\"".into()),
    )
    .expect("already '='-prefixed requirement must succeed without doubling '=='");

    assert!(matches!(
        verify_bundle_codesign(
            &app_dir,
            &BundleCodeSignPolicy::Requirement("identifier \"com.example.wrong\"".into()),
        ),
        Err(VerifyError::CodeSignFailed(_))
    ));
}

#[test]
fn e2e_launch_services_codesign_args_and_python_manifest_generator_match_rust_verifier() {
    // 1. Launch Services args never include -n or --new.
    let ls_args = build_launch_services_args(
        Path::new("/Applications/Meowoo.app"),
        &[
            (ENV_UPDATE_READY_FILE, "/Applications/.stage/ready.token"),
            (ENV_UPDATE_READY_TOKEN, "tok123"),
            (ENV_UPDATE_ROLLED_BACK, "0.3.0"),
        ],
    );
    assert!(!ls_args.iter().any(|a| a == "-n" || a == "--new"));
    assert_eq!(
        ls_args.last(),
        Some(&OsString::from("/Applications/Meowoo.app"))
    );

    // 2. codesign --verify -R args normalize inline '=' prefix without doubling.
    let req = "anchor apple generic and identifier \"app.meowoo\"";
    let expected_inline = format!("={req}");
    let cs_args = build_codesign_verify_args(
        Path::new("/Applications/Meowoo.app"),
        &BundleCodeSignPolicy::Requirement(req.into()),
    )
    .expect("codesign args");
    assert_eq!(
        cs_args,
        vec![
            OsString::from("--verify"),
            OsString::from("--deep"),
            OsString::from("--strict"),
            OsString::from("-R"),
            OsString::from(&expected_inline),
            OsString::from("/Applications/Meowoo.app"),
        ]
    );

    // 3. Generate Ed25519 keypair purely in Rust (zero `openssl` CLI dependency!) and format
    //    all 3 private key formats + all 3 public key formats.
    let seed = [0x5Au8; 32];
    let sk = SigningKey::from_bytes(&seed);
    let pk_raw = sk.verifying_key().to_bytes();

    const PKCS8_PREFIX: [u8; 16] = [
        0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04,
        0x20,
    ];
    const SPKI_PREFIX: [u8; 12] = [
        0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
    ];

    let mut pkcs8_der = Vec::with_capacity(48);
    pkcs8_der.extend_from_slice(&PKCS8_PREFIX);
    pkcs8_der.extend_from_slice(&seed);
    let pkcs8_pem = format!(
        "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
        BASE64.encode(&pkcs8_der)
    );
    let pem_b64_single = BASE64.encode(pkcs8_pem.as_bytes());
    let pem_b64_wrapped = pem_b64_single
        .as_bytes()
        .chunks(40)
        .map(|chunk| std::str::from_utf8(chunk).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    let raw_seed_b64 = BASE64.encode(seed);

    let pub_raw_b64 = BASE64.encode(pk_raw);
    let mut spki_der = Vec::with_capacity(44);
    spki_der.extend_from_slice(&SPKI_PREFIX);
    spki_der.extend_from_slice(&pk_raw);
    let pub_spki_b64 = BASE64.encode(&spki_der);
    let pub_pem = format!("-----BEGIN PUBLIC KEY-----\n{pub_spki_b64}\n-----END PUBLIC KEY-----\n");

    assert!(has_valid_embedded_public_key(Some(&pub_raw_b64)));
    assert!(has_valid_embedded_public_key(Some(&pub_spki_b64)));
    assert!(has_valid_embedded_public_key(Some(&pub_pem)));
    assert!(!has_valid_embedded_public_key(Some("not-valid-base64!")));

    let tmp = tempfile::tempdir().expect("tempdir");
    let assets_dir = tmp.path().join("assets");
    fs::create_dir_all(&assets_dir).unwrap();
    let zip_arm64 = assets_dir.join("Meowoo-0.3.0-macos-arm64.zip");
    fs::write(&zip_arm64, b"release-zip-arm64-bytes").unwrap();

    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    let script = repo_root.join("scripts/generate-app-update-manifest.py");

    // 4. Test all 3 private key encodings x all 3 public key encodings under minimal system PATH
    //    (`/usr/bin:/bin`) proving zero OpenSSL 3 / Homebrew dependency.
    for (case_name, priv_material, pub_material) in [
        (
            "raw-seed+raw-pub",
            raw_seed_b64.as_str(),
            pub_raw_b64.as_str(),
        ),
        (
            "pkcs8-pem+spki-pub",
            pkcs8_pem.as_str(),
            pub_spki_b64.as_str(),
        ),
        (
            "wrapped-b64-pem+pem-pub",
            pem_b64_wrapped.as_str(),
            pub_pem.as_str(),
        ),
    ] {
        let manifest_out = tmp.path().join(format!("manifest-{case_name}.json"));
        let py_out = Command::new("/usr/bin/python3")
            .arg(&script)
            .args([
                "--version",
                "v0.3.0",
                "--assets-dir",
                assets_dir.to_str().unwrap(),
                "--arches",
                "arm64",
                "--require-all-arches",
                "--output",
                manifest_out.to_str().unwrap(),
            ])
            .env("PATH", "/usr/bin:/bin")
            .env("MEOWOO_APP_UPDATE_PRIVATE_KEY", priv_material)
            .env("MEOWOO_APP_UPDATE_PUBLIC_KEY", pub_material)
            .output()
            .expect("run generate-app-update-manifest.py");
        assert!(
            py_out.status.success(),
            "{case_name}: manifest generator failed: {}",
            String::from_utf8_lossy(&py_out.stderr)
        );

        let manifest: UpdateManifest =
            serde_json::from_slice(&fs::read(&manifest_out).unwrap()).expect("parse manifest json");
        assert_eq!(
            manifest.platforms.keys().cloned().collect::<Vec<_>>(),
            vec!["macos-arm64".to_string()],
            "{case_name}: arm64-only release manifest must contain only macos-arm64"
        );
        let validated =
            validate_manifest_for_arch(&manifest, "arm64", UrlPolicy::ProductionGithubOnly)
                .expect("Rust manifest validation accepts Python generator output");

        // Verify the generated signature against ALL 3 public key encodings in Rust!
        let cur = AppVersion::new(0, 2, 0);
        for (pk_label, pk_str) in [
            ("raw32", pub_raw_b64.as_str()),
            ("spki44", pub_spki_b64.as_str()),
            ("pem", pub_pem.as_str()),
        ] {
            let digest = verify_archive_file(
                &zip_arm64,
                &ArchiveExpectation {
                    current_version: &cur,
                    expected_version: &validated.version_str,
                    expected_arch: "arm64",
                    expected_asset_name: &validated.asset.asset_name,
                    expected_size: validated.asset.size,
                    expected_sha256: &validated.asset.sha256,
                    signature_b64: &validated.asset.signature,
                    public_key_b64: pk_str,
                },
            )
            .unwrap_or_else(|e| panic!("{case_name}/{pk_label}: Rust verifier rejected: {e}"));
            assert_eq!(digest.version, AppVersion::new(0, 3, 0));
        }
    }

    // 5. Default `--arches` matches arm64-only `--require-all-arches`; missing required `arm64`
    //    archive, missing multi-arch archive, and invalid `--arches` MUST fail cleanly without writing output.
    let default_arch_out = tmp.path().join("manifest-default-arches.json");
    let default_arch_out_res = Command::new("/usr/bin/python3")
        .arg(&script)
        .args([
            "--version",
            "v0.3.0",
            "--assets-dir",
            assets_dir.to_str().unwrap(),
            "--require-all-arches",
            "--output",
            default_arch_out.to_str().unwrap(),
        ])
        .env("PATH", "/usr/bin:/bin")
        .env("MEOWOO_APP_UPDATE_PRIVATE_KEY", &raw_seed_b64)
        .env("MEOWOO_APP_UPDATE_PUBLIC_KEY", &pub_raw_b64)
        .output()
        .expect("run manifest generator with default arches");
    assert!(
        default_arch_out_res.status.success(),
        "default --arches with --require-all-arches must succeed for arm64-only assets: {}",
        String::from_utf8_lossy(&default_arch_out_res.stderr)
    );
    assert!(default_arch_out.is_file());

    let empty_assets_dir = tmp.path().join("empty-assets");
    fs::create_dir_all(&empty_assets_dir).unwrap();
    let missing_arm64_out = tmp.path().join("missing-arm64-manifest.json");
    let missing_arm64 = Command::new("/usr/bin/python3")
        .arg(&script)
        .args([
            "--version",
            "v0.3.0",
            "--assets-dir",
            empty_assets_dir.to_str().unwrap(),
            "--arches",
            "arm64",
            "--require-all-arches",
            "--output",
            missing_arm64_out.to_str().unwrap(),
        ])
        .env("PATH", "/usr/bin:/bin")
        .env("MEOWOO_APP_UPDATE_PRIVATE_KEY", &raw_seed_b64)
        .env("MEOWOO_APP_UPDATE_PUBLIC_KEY", &pub_raw_b64)
        .output()
        .expect("run manifest generator with missing arm64 zip");
    assert!(
        !missing_arm64.status.success(),
        "--arches arm64 --require-all-arches must fail when arm64 zip is missing"
    );
    assert!(
        String::from_utf8_lossy(&missing_arm64.stderr).contains("Meowoo-0.3.0-macos-arm64.zip"),
        "missing arm64 stderr should name the missing asset: {}",
        String::from_utf8_lossy(&missing_arm64.stderr)
    );
    assert!(
        !missing_arm64_out.exists(),
        "manifest must not be written when required arm64 zip is missing"
    );

    let missing_x86_out = tmp.path().join("missing-x86-manifest.json");
    let missing_x86 = Command::new("/usr/bin/python3")
        .arg(&script)
        .args([
            "--version",
            "v0.3.0",
            "--assets-dir",
            assets_dir.to_str().unwrap(),
            "--arches",
            "arm64,x86_64",
            "--require-all-arches",
            "--output",
            missing_x86_out.to_str().unwrap(),
        ])
        .env("PATH", "/usr/bin:/bin")
        .env("MEOWOO_APP_UPDATE_PRIVATE_KEY", &raw_seed_b64)
        .env("MEOWOO_APP_UPDATE_PUBLIC_KEY", &pub_raw_b64)
        .output()
        .expect("run manifest generator with multi-arch missing x86_64 zip");
    assert!(
        !missing_x86.status.success(),
        "--arches arm64,x86_64 --require-all-arches must fail when x86_64 zip is missing"
    );
    assert!(!missing_x86_out.exists());

    let bad_arch_out = tmp.path().join("bad-arch-manifest.json");
    let bad_arch = Command::new("/usr/bin/python3")
        .arg(&script)
        .args([
            "--version",
            "v0.3.0",
            "--assets-dir",
            assets_dir.to_str().unwrap(),
            "--arches",
            "arm64,mips",
            "--output",
            bad_arch_out.to_str().unwrap(),
        ])
        .env("PATH", "/usr/bin:/bin")
        .env("MEOWOO_APP_UPDATE_PRIVATE_KEY", &raw_seed_b64)
        .env("MEOWOO_APP_UPDATE_PUBLIC_KEY", &pub_raw_b64)
        .output()
        .expect("run manifest generator with unsupported arch");
    assert!(
        !bad_arch.status.success(),
        "manifest generator must reject unsupported --arches value"
    );
    assert!(!bad_arch_out.exists());

    // 6. Invalid prerelease semver (`v0.3.0-rc..1`) MUST be rejected with non-zero exit & no output file.
    let bad_manifest_out = tmp.path().join("bad-semver-manifest.json");
    let bad_status = Command::new("/usr/bin/python3")
        .arg(&script)
        .args([
            "--version",
            "v0.3.0-rc..1",
            "--assets-dir",
            assets_dir.to_str().unwrap(),
            "--output",
            bad_manifest_out.to_str().unwrap(),
        ])
        .env("PATH", "/usr/bin:/bin")
        .env("MEOWOO_APP_UPDATE_PRIVATE_KEY", &raw_seed_b64)
        .env("MEOWOO_APP_UPDATE_PUBLIC_KEY", &pub_raw_b64)
        .status()
        .expect("run manifest generator with bad semver");
    assert!(
        !bad_status.success(),
        "manifest generator must reject invalid prerelease semver v0.3.0-rc..1"
    );
    assert!(
        !bad_manifest_out.exists(),
        "manifest must not be written when semver validation fails"
    );
}

#[test]
fn e2e_release_workflow_and_public_key_validation_gates() {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates dir")
        .parent()
        .expect("repo root")
        .to_path_buf();
    let script = repo_root.join("scripts/generate-app-update-manifest.py");
    let workflow_path = repo_root.join(".github/workflows/release.yml");
    let tmp = tempfile::tempdir().expect("tempdir");

    const SPKI_PREFIX: [u8; 12] = [
        0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
    ];

    let seed = [0x6Bu8; 32];
    let pk_raw = SigningKey::from_bytes(&seed).verifying_key().to_bytes();
    let raw_seed_b64 = BASE64.encode(seed);
    let pub_raw_b64 = BASE64.encode(pk_raw);
    let mut spki_der = Vec::with_capacity(44);
    spki_der.extend_from_slice(&SPKI_PREFIX);
    spki_der.extend_from_slice(&pk_raw);
    let pub_spki_b64 = BASE64.encode(&spki_der);
    let pub_pem = format!("-----BEGIN PUBLIC KEY-----\n{pub_spki_b64}\n-----END PUBLIC KEY-----\n");

    let run_validate = |key_env: Option<&str>, extra_args: &[&str]| {
        let mut cmd = Command::new("/usr/bin/python3");
        cmd.arg(&script)
            .arg("--validate-public-key")
            .args(extra_args)
            .env("PATH", "/usr/bin:/bin")
            .env_remove("MEOWOO_APP_UPDATE_PUBLIC_KEY");
        if let Some(val) = key_env {
            cmd.env("MEOWOO_APP_UPDATE_PUBLIC_KEY", val);
        }
        cmd.output()
            .expect("run generate-app-update-manifest.py --validate-public-key")
    };

    // 1. `--validate-public-key` accepts raw 32B base64, 44B SPKI base64, Ed25519 PEM, and file input.
    let expected_summary = format!("Valid Ed25519 public key (pubkey={pub_raw_b64})");
    for (label, pub_material) in [
        ("raw32", pub_raw_b64.as_str()),
        ("spki44", pub_spki_b64.as_str()),
        ("pem", pub_pem.as_str()),
    ] {
        let out = run_validate(Some(pub_material), &[]);
        assert!(
            out.status.success(),
            "{label}: --validate-public-key failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            expected_summary,
            "{label}: unexpected stdout summary"
        );
    }

    let pub_file = tmp.path().join("pub.pem");
    fs::write(&pub_file, &pub_pem).expect("write pub.pem");
    let file_out = run_validate(
        None,
        &[
            "--public-key-file",
            pub_file.to_str().expect("pub file path"),
        ],
    );
    assert!(
        file_out.status.success(),
        "--public-key-file validation failed: {}",
        String::from_utf8_lossy(&file_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&file_out.stdout).trim(),
        expected_summary
    );

    // 2. `--validate-public-key` rejects empty, malformed, wrong-length, non-canonical, and off-curve keys.
    let non_canonical_y = BASE64.encode([0xffu8; 32]);
    let mut off_curve_bytes = [0u8; 32];
    off_curve_bytes[0] = 2; // canonical y=2 < p with no x solution on Ed25519
    let off_curve_raw_b64 = BASE64.encode(off_curve_bytes);
    let mut off_curve_spki = Vec::with_capacity(44);
    off_curve_spki.extend_from_slice(&SPKI_PREFIX);
    off_curve_spki.extend_from_slice(&off_curve_bytes);
    let off_curve_pem = format!(
        "-----BEGIN PUBLIC KEY-----\n{}\n-----END PUBLIC KEY-----\n",
        BASE64.encode(&off_curve_spki)
    );
    let mut bad_sign_x0 = [0u8; 32];
    bad_sign_x0[0] = 1;
    bad_sign_x0[31] = 0x80; // y=1 (x==0) with forbidden sign bit 1
    let bad_sign_x0_b64 = BASE64.encode(bad_sign_x0);
    let wrong_len_16 = BASE64.encode([0x11u8; 16]);
    let wrong_len_31 = BASE64.encode([0x22u8; 31]);
    let wrong_spki_44 = BASE64.encode([0x33u8; 44]);

    assert!(
        !has_valid_embedded_public_key(Some(&off_curve_raw_b64)),
        "Rust VerifyingKey must also reject off-curve y=2"
    );

    for (label, bad_env) in [
        ("unset", None),
        ("empty", Some("")),
        ("whitespace-only", Some("   \n\t  ")),
        ("malformed-base64", Some("not-valid-base64!")),
        ("wrong-len-16", Some(wrong_len_16.as_str())),
        ("wrong-len-31", Some(wrong_len_31.as_str())),
        ("wrong-spki-prefix-44", Some(wrong_spki_44.as_str())),
        ("non-canonical-y-ge-p", Some(non_canonical_y.as_str())),
        ("off-curve-raw32", Some(off_curve_raw_b64.as_str())),
        ("off-curve-pem", Some(off_curve_pem.as_str())),
        ("invalid-sign-for-x0", Some(bad_sign_x0_b64.as_str())),
    ] {
        let out = run_validate(bad_env, &[]);
        assert!(
            !out.status.success(),
            "{label}: --validate-public-key must reject invalid key"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("error:"),
            "{label}: expected clear 'error:' on stderr, got: {stderr}"
        );
    }

    // 3. Omitting required flags without `--validate-public-key` still fails argparse validation,
    //    and normal manifest generation rejects off-curve / non-canonical public keys uniformly.
    let missing_required_args = Command::new("/usr/bin/python3")
        .arg(&script)
        .env("PATH", "/usr/bin:/bin")
        .output()
        .expect("run manifest generator without required flags");
    assert_eq!(
        missing_required_args.status.code(),
        Some(2),
        "omitting --version/--assets-dir/--output without --validate-public-key must exit 2"
    );

    let assets_dir = tmp.path().join("assets");
    fs::create_dir_all(&assets_dir).expect("create assets dir");
    fs::write(
        assets_dir.join("Meowoo-0.3.0-macos-arm64.zip"),
        b"zip-bytes",
    )
    .expect("write zip");
    for (label, bad_pub) in [
        ("non-canonical-y", non_canonical_y.as_str()),
        ("off-curve-y2", off_curve_raw_b64.as_str()),
        ("whitespace-only-pub", "   "),
    ] {
        let out_json = tmp.path().join(format!("rejected-{label}.json"));
        let out = Command::new("/usr/bin/python3")
            .arg(&script)
            .args([
                "--version",
                "v0.3.0",
                "--assets-dir",
                assets_dir.to_str().expect("assets dir"),
                "--arches",
                "arm64",
                "--require-all-arches",
                "--output",
                out_json.to_str().expect("out json"),
            ])
            .env("PATH", "/usr/bin:/bin")
            .env("MEOWOO_APP_UPDATE_PRIVATE_KEY", &raw_seed_b64)
            .env("MEOWOO_APP_UPDATE_PUBLIC_KEY", bad_pub)
            .output()
            .expect("run manifest generator with invalid public key");
        assert!(
            !out.status.success(),
            "{label}: manifest generator must reject invalid public key"
        );
        assert!(
            !out_json.exists(),
            "{label}: manifest file must not be written when public key is invalid"
        );
    }

    // 4. `.github/workflows/release.yml` parses cleanly as YAML and runs both fail-fast gates
    //    before Rust setup / core download / packaging, plus requires public key in publish job.
    let workflow_raw = fs::read_to_string(&workflow_path).expect("read release.yml");
    let workflow: serde_json::Value = serde_saphyr::from_str(&workflow_raw)
        .expect("release.yml must parse cleanly as valid YAML");

    let build_steps = workflow["jobs"]["build"]["steps"]
        .as_array()
        .expect("jobs.build.steps array");
    let step_idx = |name: &str| {
        build_steps
            .iter()
            .position(|step| step["name"].as_str() == Some(name))
            .unwrap_or_else(|| panic!("missing build step '{name}' in release.yml"))
    };

    let checkout_idx = step_idx("Checkout");
    let ver_idx = step_idx("Resolve and validate release version");
    let pubkey_idx = step_idx("Validate app update public key");
    let rust_idx = step_idx("Setup Rust toolchain");
    let core_idx = step_idx("Download and verify meow core binary");
    let pkg_idx = step_idx("Build and package DMG + ZIP");

    assert!(
        checkout_idx < ver_idx && ver_idx < pubkey_idx && pubkey_idx < rust_idx,
        "fail-fast gates must run after Checkout and before Setup Rust toolchain"
    );
    assert!(
        pubkey_idx < core_idx && pubkey_idx < pkg_idx,
        "fail-fast gates must run before downloading core or compiling/packaging"
    );

    let ver_step = &build_steps[ver_idx];
    assert_eq!(ver_step["id"].as_str(), Some("ver"));
    assert_eq!(
        ver_step["env"]["INPUT_RELEASE_VERSION"].as_str(),
        Some("${{ inputs.release_version }}")
    );
    let ver_run = ver_step["run"]
        .as_str()
        .expect("version validation step run script");
    assert!(
        ver_run.contains("Cargo.toml") && ver_run.contains("CARGO_VER"),
        "version validation step must compare against Cargo.toml"
    );

    // Execute the real version gate script against repo Cargo.toml for match and mismatch cases.
    let workspace_ver = env!("CARGO_PKG_VERSION");
    let gh_output = tmp.path().join("github_output.txt");
    let ver_ok = Command::new("/bin/bash")
        .args(["-c", ver_run])
        .current_dir(&repo_root)
        .env("PATH", "/usr/bin:/bin")
        .env("GITHUB_REF_TYPE", "tag")
        .env("GITHUB_REF_NAME", format!("v{workspace_ver}"))
        .env("INPUT_RELEASE_VERSION", "")
        .env("GITHUB_OUTPUT", &gh_output)
        .output()
        .expect("execute version gate script (matching tag)");
    assert!(
        ver_ok.status.success(),
        "matching tag v{workspace_ver} must pass version gate: stdout={} stderr={}",
        String::from_utf8_lossy(&ver_ok.stdout),
        String::from_utf8_lossy(&ver_ok.stderr)
    );
    assert!(
        fs::read_to_string(&gh_output)
            .expect("read GITHUB_OUTPUT")
            .contains(&format!("version={workspace_ver}")),
        "version gate must emit version={workspace_ver} to GITHUB_OUTPUT"
    );

    let ver_bad = Command::new("/bin/bash")
        .args(["-c", ver_run])
        .current_dir(&repo_root)
        .env("PATH", "/usr/bin:/bin")
        .env("GITHUB_REF_TYPE", "tag")
        .env("GITHUB_REF_NAME", "v99.99.99")
        .env("INPUT_RELEASE_VERSION", "")
        .env("GITHUB_OUTPUT", &gh_output)
        .output()
        .expect("execute version gate script (mismatched tag)");
    assert!(
        !ver_bad.status.success(),
        "mismatched tag v99.99.99 must fail version gate before compilation"
    );
    assert!(
        String::from_utf8_lossy(&ver_bad.stdout).contains("::error::"),
        "mismatched tag must emit ::error:: annotation"
    );

    let dispatch_mismatch = Command::new("/bin/bash")
        .args(["-c", ver_run])
        .current_dir(&repo_root)
        .env("PATH", "/usr/bin:/bin")
        .env("GITHUB_REF_TYPE", "branch")
        .env("GITHUB_REF_NAME", "main")
        .env("INPUT_RELEASE_VERSION", "v99.99.99")
        .env("GITHUB_OUTPUT", &gh_output)
        .output()
        .expect("execute version gate script (dispatch mismatch)");
    assert!(
        !dispatch_mismatch.status.success(),
        "workflow_dispatch with mismatched release_version must fail version gate"
    );

    let gh_output_default = tmp.path().join("github_output_default.txt");
    let dispatch_default = Command::new("/bin/bash")
        .args(["-c", ver_run])
        .current_dir(&repo_root)
        .env("PATH", "/usr/bin:/bin")
        .env("GITHUB_REF_TYPE", "branch")
        .env("GITHUB_REF_NAME", "main")
        .env("INPUT_RELEASE_VERSION", "")
        .env("GITHUB_OUTPUT", &gh_output_default)
        .output()
        .expect("execute version gate script (dispatch default)");
    assert!(
        dispatch_default.status.success()
            && fs::read_to_string(&gh_output_default)
                .expect("read default GITHUB_OUTPUT")
                .contains(&format!("version={workspace_ver}")),
        "workflow_dispatch with empty release_version must fall back to Cargo.toml"
    );

    // Execute the real public-key gate script for valid, missing, skip-allowed, and malformed+skip cases.
    let pubkey_step = &build_steps[pubkey_idx];
    assert_eq!(
        pubkey_step["env"]["MEOWOO_APP_UPDATE_PUBLIC_KEY"].as_str(),
        Some("${{ secrets.MEOWOO_APP_UPDATE_PUBLIC_KEY || secrets.MEOW_APP_UPDATE_PUBLIC_KEY }}")
    );
    assert_eq!(
        pubkey_step["env"]["ALLOW_SKIP_UPDATE_SIGNING"].as_str(),
        Some("${{ inputs.allow_skip_update_signing || 'false' }}")
    );
    let pubkey_run = pubkey_step["run"]
        .as_str()
        .expect("public key validation step run script");
    assert!(
        pubkey_run.contains("--validate-public-key"),
        "public key gate must call --validate-public-key"
    );

    let run_pubkey_gate = |pub_key: &str, allow_skip: &str| {
        Command::new("/bin/bash")
            .args(["-c", pubkey_run])
            .current_dir(&repo_root)
            .env("PATH", "/usr/bin:/bin")
            .env("MEOWOO_APP_UPDATE_PUBLIC_KEY", pub_key)
            .env("ALLOW_SKIP_UPDATE_SIGNING", allow_skip)
            .output()
            .expect("execute public key gate script")
    };

    let pk_valid = run_pubkey_gate(&pub_raw_b64, "false");
    assert!(
        pk_valid.status.success(),
        "valid public key must pass gate: {}",
        String::from_utf8_lossy(&pk_valid.stderr)
    );
    let pk_missing = run_pubkey_gate("", "false");
    assert!(
        !pk_missing.status.success()
            && String::from_utf8_lossy(&pk_missing.stdout).contains("::error::"),
        "empty public key without opt-in must fail with ::error::"
    );
    let pk_skip = run_pubkey_gate("", "true");
    assert!(
        pk_skip.status.success()
            && String::from_utf8_lossy(&pk_skip.stdout).contains("::warning::"),
        "empty public key with allow_skip_update_signing=true must warn and continue"
    );
    let pk_malformed_even_with_skip = run_pubkey_gate(&off_curve_raw_b64, "true");
    assert!(
        !pk_malformed_even_with_skip.status.success(),
        "malformed public key must still fail even when allow_skip_update_signing=true"
    );

    // Confirm publish job requires MEOWOO_APP_UPDATE_PUBLIC_KEY whenever private key is set.
    let publish_steps = workflow["jobs"]["publish"]["steps"]
        .as_array()
        .expect("jobs.publish.steps array");
    let manifest_step = publish_steps
        .iter()
        .find(|step| step["name"].as_str() == Some("Generate and verify signed update manifest"))
        .expect("missing publish manifest step");
    assert_eq!(
        manifest_step["env"]["MEOWOO_APP_UPDATE_PRIVATE_KEY"].as_str(),
        Some("${{ secrets.MEOWOO_APP_UPDATE_PRIVATE_KEY || secrets.MEOW_APP_UPDATE_PRIVATE_KEY }}")
    );
    assert_eq!(
        manifest_step["env"]["MEOWOO_APP_UPDATE_PUBLIC_KEY"].as_str(),
        Some("${{ secrets.MEOWOO_APP_UPDATE_PUBLIC_KEY || secrets.MEOW_APP_UPDATE_PUBLIC_KEY }}")
    );
    let manifest_run = manifest_step["run"]
        .as_str()
        .expect("publish manifest step run script");
    assert!(
        manifest_run.contains("meowoo-update-manifest.json"),
        "publish manifest step must output meowoo-update-manifest.json"
    );
    for (label, missing_pub) in [("empty-pub", ""), ("whitespace-pub", "   ")] {
        let publish_missing_pub = Command::new("/bin/bash")
            .args(["-c", manifest_run])
            .current_dir(&repo_root)
            .env("PATH", "/usr/bin:/bin")
            .env("GITHUB_REF_NAME", format!("v{workspace_ver}"))
            .env("GITHUB_REPOSITORY", "xxxxzb/meowoo")
            .env("MEOWOO_APP_UPDATE_PRIVATE_KEY", &raw_seed_b64)
            .env("MEOWOO_APP_UPDATE_PUBLIC_KEY", missing_pub)
            .env("ALLOW_SKIP_UPDATE_SIGNING", "false")
            .output()
            .expect("execute publish manifest gate without public key");
        assert!(
            !publish_missing_pub.status.success()
                && String::from_utf8_lossy(&publish_missing_pub.stdout).contains("::error::"),
            "{label}: publish job must fail with ::error:: when private key is set without public key"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_app_update_sends_ipc_shutdown_to_active_window_before_bundle_swap() {
    use meowoo::ipc::{
        IpcServerConfig, WindowControlMessage, connect_ui_session, spawn_ipc_server,
    };
    use meowoo_model::{AppState, UiCommand};
    use std::sync::mpsc;

    let tmp = tempfile::tempdir().expect("tempdir");
    let apps_dir = tmp.path().join("Applications");
    let build_dir = tmp.path().join("build");
    fs::create_dir_all(&apps_dir).unwrap();
    fs::create_dir_all(&build_dir).unwrap();

    let marker_file = tmp.path().join("launch-marker.txt");
    let target_app = build_fake_app_bundle(
        &apps_dir,
        "0.2.0",
        &FakeBundleBehavior::Healthy {
            marker_file: marker_file.clone(),
        },
    );
    let unpacked_app = build_fake_app_bundle(
        &build_dir,
        "0.3.0",
        &FakeBundleBehavior::Healthy {
            marker_file: marker_file.clone(),
        },
    );

    // Start a live `ui.sock` IPC server and attach an active UI window client simulating `meowoo-window`.
    let sock_path = tmp.path().join("ui.sock");
    let (cmd_tx, _cmd_rx) = mpsc::sync_channel::<UiCommand>(16);
    let ipc_server = spawn_ipc_server(
        IpcServerConfig::new(sock_path.clone()),
        AppState::default(),
        cmd_tx,
        None,
    )
    .expect("spawn ui.sock server");

    let window_conn = connect_ui_session(&sock_path).expect("connect simulated meowoo-window");
    assert_eq!(ipc_server.connected_ui_count(), 1);

    // Spawn a thread simulating `meowoo-window` exiting immediately on receiving `Shutdown`.
    let window_handle = window_conn.handle.clone();
    let window_ctrl = window_conn.control_rx;
    let window_watcher = std::thread::spawn(move || {
        let msg = window_ctrl.recv_timeout(Duration::from_secs(3)).ok();
        window_handle.disconnect();
        msg
    });

    // Step 1: Pre-handoff sends `IpcMessage::Shutdown` over `ui.sock` and waits until active window disconnects.
    let notified = ipc_server
        .shutdown_ui_clients("applying app update", Duration::from_secs(2))
        .await;
    assert_eq!(notified, 1, "active window client must be notified");
    assert_eq!(
        ipc_server.connected_ui_count(),
        0,
        "active window client must disconnect before bundle swap"
    );
    assert_eq!(
        window_watcher.join().expect("join window watcher"),
        Some(WindowControlMessage::Shutdown {
            reason: Some("applying app update".to_string()),
        })
    );
    ipc_server.shutdown().await;

    // Step 2: Now run the real `meowoo --apply-app-update` helper and verify atomic bundle swap succeeds.
    let mut parent_proc = Command::new("/bin/sleep")
        .arg("0.1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn dummy parent");
    let parent_pid = parent_proc.id();

    let notice_path = tmp.path().join(ROLLBACK_NOTICE_FILENAME);
    let mut handoff = prepare_same_volume_handoff(
        &target_app,
        &unpacked_app,
        Path::new(MEOWOO_BIN),
        "0.3.0",
        Some(notice_path.clone()),
        LaunchModeArg::DirectExec,
    )
    .expect("prepare same-volume handoff");
    handoff.args.wait_pid = parent_pid;
    handoff.args.wait_timeout_ms = 5_000;
    handoff.args.ready_timeout_ms = 5_000;

    let mut helper = Command::new(&handoff.helper_bin)
        .args(handoff.args.to_cli_args())
        .current_dir(&handoff.stage_dir)
        .spawn()
        .expect("spawn meowoo --apply-app-update");
    let _ = parent_proc.wait();
    let status = helper.wait().expect("wait helper");
    assert!(status.success(), "helper swap must succeed: {status}");
    assert_eq!(read_bundle_short_version(&target_app), "0.3.0");
    assert!(!notice_path.exists());
}
