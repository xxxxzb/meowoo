//! Same-volume `0700` staging, detached `--apply-app-update` helper, startup ready handshake,
//! automatic rollback, and stale-artifact cleanup with zero `unsafe` code.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Read as _};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use meowoo_model::Page;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::verify::{BundleCodeSignPolicy, read_plist_as_json, validate_unpacked_bundle};
#[cfg(unix)]
use crate::util::current_effective_uid;
use crate::util::{atomic_write_no_symlink, run_command_with_timeout, sync_dir};

pub const APPLY_UPDATE_FLAG: &str = "--apply-app-update";
pub const ENV_UPDATE_WINDOW: &str = "MEOWOO_UPDATE_WINDOW";
pub const ENV_UPDATE_READY_FILE: &str = "MEOWOO_UPDATE_READY_FILE";
pub const ENV_UPDATE_READY_TOKEN: &str = "MEOWOO_UPDATE_READY_TOKEN";
pub const ENV_UPDATE_ROLLED_BACK: &str = "MEOWOO_UPDATE_ROLLED_BACK";
pub const ROLLBACK_NOTICE_FILENAME: &str = "update-rollback.json";
pub const HELPER_PID_FILENAME: &str = "helper.pid";

const READY_TOKEN_FILENAME: &str = "ready.token";
const DEFAULT_WAIT_TIMEOUT_MS: u64 = 15_000;
const DEFAULT_READY_TIMEOUT_MS: u64 = 20_000;
const POLL_STEP: Duration = Duration::from_millis(50);
const DITTO_COPY_TIMEOUT: Duration = Duration::from_secs(120);
const KILL_COMMAND_TIMEOUT: Duration = Duration::from_secs(3);
const PS_COMMAND_TIMEOUT: Duration = Duration::from_secs(5);
const LSAPPINFO_TIMEOUT: Duration = Duration::from_secs(3);
const OPEN_BUNDLE_TIMEOUT: Duration = Duration::from_secs(15);

static NONCE_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Error)]
pub enum HelperError {
    #[error("文件系统错误: {0}")]
    Io(#[from] io::Error),
    #[error("参数无效: {0}")]
    InvalidArgs(String),
    #[error("安全校验失败: {0}")]
    SecurityViolation(String),
    #[error("复制更新包失败: {0}")]
    CopyFailed(String),
    #[error("等待旧进程退出超时 (pid={0})")]
    WaitPidTimeout(u32),
    #[error("应用替换失败: {0}")]
    SwapFailed(String),
    #[error("新版本启动失败或未就绪，已回滚: {0}")]
    RolledBack(String),
    #[error("回滚恢复失败: {0}")]
    RollbackFailed(String),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LaunchModeArg {
    #[default]
    LaunchServices,
    DirectExec,
}

impl LaunchModeArg {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LaunchServices => "launch-services",
            Self::DirectExec => "direct-exec",
        }
    }

    fn parse(raw: &str) -> Result<Self, HelperError> {
        match raw {
            "launch-services" => Ok(Self::LaunchServices),
            "direct-exec" => Ok(Self::DirectExec),
            other => Err(HelperError::InvalidArgs(format!(
                "unknown --launch-mode: {other}"
            ))),
        }
    }
}

/// CLI arguments for `--apply-app-update`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApplyUpdateArgs {
    pub wait_pid: u32,
    pub target_app: PathBuf,
    pub staged_app: PathBuf,
    pub stage_dir: PathBuf,
    pub ready_file: PathBuf,
    pub ready_token: String,
    pub expected_version: String,
    pub rollback_notice_file: Option<PathBuf>,
    pub wait_timeout_ms: u64,
    pub ready_timeout_ms: u64,
    pub launch_mode: LaunchModeArg,
    pub reopen_page: Option<Page>,
}

impl ApplyUpdateArgs {
    fn window_target(&self) -> &'static str {
        self.reopen_page.map_or("background", Page::scene_name)
    }

    #[must_use]
    pub fn to_cli_args(&self) -> Vec<OsString> {
        let mut args = vec![
            OsString::from(APPLY_UPDATE_FLAG),
            OsString::from("--wait-pid"),
            OsString::from(self.wait_pid.to_string()),
            OsString::from("--target-app"),
            self.target_app.as_os_str().to_os_string(),
            OsString::from("--staged-app"),
            self.staged_app.as_os_str().to_os_string(),
            OsString::from("--stage-dir"),
            self.stage_dir.as_os_str().to_os_string(),
            OsString::from("--ready-file"),
            self.ready_file.as_os_str().to_os_string(),
            OsString::from("--ready-token"),
            OsString::from(&self.ready_token),
            OsString::from("--expected-version"),
            OsString::from(&self.expected_version),
            OsString::from("--wait-timeout-ms"),
            OsString::from(self.wait_timeout_ms.to_string()),
            OsString::from("--ready-timeout-ms"),
            OsString::from(self.ready_timeout_ms.to_string()),
            OsString::from("--launch-mode"),
            OsString::from(self.launch_mode.as_str()),
            OsString::from("--resume-window"),
            OsString::from(self.window_target()),
        ];
        if let Some(notice) = &self.rollback_notice_file {
            args.push(OsString::from("--rollback-notice-file"));
            args.push(notice.as_os_str().to_os_string());
        }
        args
    }
}

/// Persistent rollback notice written by the helper when a newly launched `.app` fails readiness.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollbackNotice {
    pub failed_version: String,
    pub reason: String,
    pub recorded_at_unix: u64,
}

/// Prepared same-volume `0700` staging bundle and detached helper binary ready to launch.
#[derive(Clone, Debug)]
pub struct PreparedHandoff {
    pub helper_bin: PathBuf,
    pub stage_dir: PathBuf,
    pub args: ApplyUpdateArgs,
}

impl PreparedHandoff {
    /// Spawns the copied updater helper in a detached process group (`process_group(0)`).
    ///
    /// # Errors
    /// Returns [`HelperError::Io`] if spawning the helper fails.
    pub fn spawn_detached(&self) -> Result<(), HelperError> {
        let mut cmd = Command::new(&self.helper_bin);
        cmd.args(self.args.to_cli_args())
            .current_dir(&self.stage_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            cmd.process_group(0);
        }
        cmd.spawn()?;
        Ok(())
    }

    /// Removes the staging directory if handoff is aborted before the helper runs.
    pub fn cleanup(&self) {
        let _ = fs::remove_dir_all(&self.stage_dir);
    }
}

/// Builds `/usr/bin/open` arguments for Launch Services handoff without `-n`/`--new`.
#[must_use]
pub fn build_launch_services_args(target_app: &Path, env_pairs: &[(&str, &str)]) -> Vec<OsString> {
    let mut args = Vec::with_capacity(env_pairs.len() * 2 + 1);
    if env_pairs.contains(&(ENV_UPDATE_WINDOW, "background")) {
        args.push(OsString::from("-g"));
    }
    for (k, v) in env_pairs {
        args.push(OsString::from("--env"));
        args.push(OsString::from(format!("{k}={v}")));
    }
    args.push(target_app.as_os_str().to_os_string());
    args
}

/// Stages a verified `.app` and helper executable in a private `0700` sibling directory on the
/// exact same filesystem volume as `target_app`.
///
/// # Errors
/// Returns [`HelperError`] if `target_app` is not a real directory, cross-volume, or copy fails.
pub fn prepare_same_volume_handoff(
    target_app: &Path,
    verified_app: &Path,
    current_exe: &Path,
    expected_version: &str,
    rollback_notice_file: Option<PathBuf>,
    launch_mode: LaunchModeArg,
) -> Result<PreparedHandoff, HelperError> {
    let target_meta = fs::symlink_metadata(target_app)?;
    if target_meta.file_type().is_symlink() || !target_meta.is_dir() {
        return Err(HelperError::SecurityViolation(
            "目标 .app 必须为普通目录且不能是符号链接".into(),
        ));
    }
    let verified_meta = fs::symlink_metadata(verified_app)?;
    if verified_meta.file_type().is_symlink() || !verified_meta.is_dir() {
        return Err(HelperError::SecurityViolation(
            "待安装 .app 必须为普通目录".into(),
        ));
    }
    validate_unpacked_bundle(
        verified_app,
        expected_version,
        &preswap_codesign_policy(launch_mode),
    )
    .map_err(|err| HelperError::SecurityViolation(format!("暂存前校验待安装应用失败: {err}")))?;

    let parent = target_app
        .parent()
        .ok_or_else(|| HelperError::SecurityViolation("目标 .app 缺少父目录".into()))?;
    let app_name = target_app
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(|| HelperError::SecurityViolation("目标 .app 名称无效".into()))?;

    let nonce = next_nonce();
    let pid = std::process::id();
    let stage_dir = parent.join(format!(".{app_name}.stage-{pid}-{nonce}"));

    let mut dir_builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        dir_builder.mode(0o700);
    }
    dir_builder.create(&stage_dir)?;

    if let Err(err) = ensure_same_volume(parent, target_app, &stage_dir) {
        let _ = fs::remove_dir_all(&stage_dir);
        return Err(err);
    }

    let staged_app = stage_dir.join(app_name);
    let ditto_res = run_command_with_timeout(
        Command::new("/usr/bin/ditto")
            .arg(verified_app)
            .arg(&staged_app),
        None,
        DITTO_COPY_TIMEOUT,
    );
    match ditto_res {
        Ok(out) if out.status.success() => {}
        Ok(out) => {
            let _ = fs::remove_dir_all(&stage_dir);
            return Err(HelperError::CopyFailed(
                String::from_utf8_lossy(&out.stderr).trim().to_string(),
            ));
        }
        Err(err) => {
            let _ = fs::remove_dir_all(&stage_dir);
            return Err(HelperError::CopyFailed(err.to_string()));
        }
    }

    let helper_bin = stage_dir.join("meowoo-updater-helper");
    if let Err(err) = fs::copy(current_exe, &helper_bin) {
        let _ = fs::remove_dir_all(&stage_dir);
        return Err(HelperError::Io(err));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if let Err(err) = fs::set_permissions(&helper_bin, fs::Permissions::from_mode(0o700)) {
            let _ = fs::remove_dir_all(&stage_dir);
            return Err(HelperError::Io(err));
        }
    }

    let ready_file = stage_dir.join("ready.token");
    let ready_token = generate_ready_token();

    Ok(PreparedHandoff {
        helper_bin,
        stage_dir: stage_dir.clone(),
        args: ApplyUpdateArgs {
            wait_pid: pid,
            target_app: target_app.to_path_buf(),
            staged_app,
            stage_dir,
            ready_file,
            ready_token,
            expected_version: expected_version.to_string(),
            rollback_notice_file,
            wait_timeout_ms: DEFAULT_WAIT_TIMEOUT_MS,
            ready_timeout_ms: DEFAULT_READY_TIMEOUT_MS,
            launch_mode,
            reopen_page: Some(Page::Overview),
        },
    })
}

/// Entrypoint invoked at the very top of `main()` to run detached `--apply-app-update` handoffs.
#[must_use]
pub fn run_apply_helper_if_requested() -> Option<i32> {
    let raw_args: Vec<OsString> = std::env::args_os().collect();
    if raw_args.get(1).and_then(|s| s.to_str()) != Some(APPLY_UPDATE_FLAG) {
        return None;
    }
    let parsed = match parse_apply_args(&raw_args[2..]) {
        Ok(args) => args,
        Err(err) => {
            eprintln!("[meowoo-updater-helper] invalid arguments: {err}");
            return Some(2);
        }
    };
    match execute_apply_update(&parsed) {
        Ok(()) => Some(0),
        Err(err) => {
            eprintln!("[meowoo-updater-helper] update failed: {err}");
            Some(1)
        }
    }
}

fn parse_apply_args(args: &[OsString]) -> Result<ApplyUpdateArgs, HelperError> {
    let mut wait_pid: Option<u32> = None;
    let mut target_app: Option<PathBuf> = None;
    let mut staged_app: Option<PathBuf> = None;
    let mut stage_dir: Option<PathBuf> = None;
    let mut ready_file: Option<PathBuf> = None;
    let mut ready_token: Option<String> = None;
    let mut expected_version: Option<String> = None;
    let mut rollback_notice_file: Option<PathBuf> = None;
    let mut wait_timeout_ms = DEFAULT_WAIT_TIMEOUT_MS;
    let mut ready_timeout_ms = DEFAULT_READY_TIMEOUT_MS;
    let mut launch_mode = LaunchModeArg::LaunchServices;
    let mut reopen_page = Some(Page::Overview);

    let mut i = 0;
    while i < args.len() {
        let flag = args[i]
            .to_str()
            .ok_or_else(|| HelperError::InvalidArgs("non-UTF-8 flag".into()))?;
        let val = args
            .get(i + 1)
            .ok_or_else(|| HelperError::InvalidArgs(format!("missing value for {flag}")))?;
        match flag {
            "--wait-pid" => {
                let s = val
                    .to_str()
                    .ok_or_else(|| HelperError::InvalidArgs("invalid --wait-pid".into()))?;
                wait_pid = Some(
                    s.parse::<u32>()
                        .map_err(|_| HelperError::InvalidArgs(format!("bad --wait-pid: {s}")))?,
                );
            }
            "--target-app" => target_app = Some(PathBuf::from(val)),
            "--staged-app" => staged_app = Some(PathBuf::from(val)),
            "--stage-dir" => stage_dir = Some(PathBuf::from(val)),
            "--ready-file" => ready_file = Some(PathBuf::from(val)),
            "--ready-token" => {
                ready_token = Some(
                    val.to_str()
                        .ok_or_else(|| HelperError::InvalidArgs("invalid --ready-token".into()))?
                        .to_string(),
                );
            }
            "--expected-version" => {
                expected_version = Some(
                    val.to_str()
                        .ok_or_else(|| {
                            HelperError::InvalidArgs("invalid --expected-version".into())
                        })?
                        .to_string(),
                );
            }
            "--rollback-notice-file" => rollback_notice_file = Some(PathBuf::from(val)),
            "--wait-timeout-ms" => {
                let s = val
                    .to_str()
                    .ok_or_else(|| HelperError::InvalidArgs("invalid --wait-timeout-ms".into()))?;
                wait_timeout_ms = s
                    .parse::<u64>()
                    .map_err(|_| HelperError::InvalidArgs(format!("bad --wait-timeout-ms: {s}")))?;
            }
            "--ready-timeout-ms" => {
                let s = val
                    .to_str()
                    .ok_or_else(|| HelperError::InvalidArgs("invalid --ready-timeout-ms".into()))?;
                ready_timeout_ms = s.parse::<u64>().map_err(|_| {
                    HelperError::InvalidArgs(format!("bad --ready-timeout-ms: {s}"))
                })?;
            }
            "--resume-window" => {
                reopen_page = match val.to_str() {
                    Some("background") => None,
                    target => Some(target.and_then(Page::from_scene_name).ok_or_else(|| {
                        HelperError::InvalidArgs("invalid --resume-window".into())
                    })?),
                };
            }
            "--launch-mode" => {
                let s = val
                    .to_str()
                    .ok_or_else(|| HelperError::InvalidArgs("invalid --launch-mode".into()))?;
                launch_mode = LaunchModeArg::parse(s)?;
            }
            other => {
                return Err(HelperError::InvalidArgs(format!("unknown flag: {other}")));
            }
        }
        i += 2;
    }

    Ok(ApplyUpdateArgs {
        wait_pid: wait_pid.ok_or_else(|| HelperError::InvalidArgs("missing --wait-pid".into()))?,
        target_app: target_app
            .ok_or_else(|| HelperError::InvalidArgs("missing --target-app".into()))?,
        staged_app: staged_app
            .ok_or_else(|| HelperError::InvalidArgs("missing --staged-app".into()))?,
        stage_dir: stage_dir
            .ok_or_else(|| HelperError::InvalidArgs("missing --stage-dir".into()))?,
        ready_file: ready_file
            .ok_or_else(|| HelperError::InvalidArgs("missing --ready-file".into()))?,
        ready_token: ready_token
            .filter(|t| !t.is_empty())
            .ok_or_else(|| HelperError::InvalidArgs("missing --ready-token".into()))?,
        expected_version: expected_version
            .filter(|v| !v.is_empty())
            .ok_or_else(|| HelperError::InvalidArgs("missing --expected-version".into()))?,
        rollback_notice_file,
        wait_timeout_ms,
        ready_timeout_ms,
        launch_mode,
        reopen_page,
    })
}

/// Executes the full detached atomic swap, launch, readiness handshake, and rollback-on-failure protocol.
///
/// # Errors
/// Returns [`HelperError`] if validation fails, parent wait times out, swap fails, or new app rolls back.
pub fn execute_apply_update(args: &ApplyUpdateArgs) -> Result<(), HelperError> {
    let policy = preswap_codesign_policy(args.launch_mode);
    execute_apply_update_with_codesign_policy(args, &policy)
}

/// Executes [`execute_apply_update`] while enforcing an explicit pre-swap [`BundleCodeSignPolicy`].
///
/// # Errors
/// Returns [`HelperError`] if validation, pre-swap re-verification, parent wait, swap, or launch fails.
pub fn execute_apply_update_with_codesign_policy(
    args: &ApplyUpdateArgs,
    codesign_policy: &BundleCodeSignPolicy,
) -> Result<(), HelperError> {
    validate_apply_paths(args)?;

    // Record the live helper PID inside `stage_dir` before waiting, swapping, or launching
    // so the newly launched app's startup cleanup never sweeps the active handoff directory.
    atomic_write_no_symlink(
        &args.stage_dir.join(HELPER_PID_FILENAME),
        std::process::id().to_string().as_bytes(),
        0o600,
    )?;

    // 1. Wait for parent app process to exit cleanly before modifying the `.app` bundle.
    wait_for_pid_exit(
        args.wait_pid,
        Duration::from_millis(args.wait_timeout_ms),
        args.launch_mode,
    )?;

    let parent = validate_apply_paths(args)?;
    validate_unpacked_bundle(&args.staged_app, &args.expected_version, codesign_policy).map_err(
        |err| HelperError::SecurityViolation(format!("替换前二次校验暂存包失败: {err}")),
    )?;

    // Remove any pre-existing non-symlink ready file before launching the updated app.
    if let Ok(meta) = fs::symlink_metadata(&args.ready_file) {
        if meta.file_type().is_symlink() {
            return Err(HelperError::SecurityViolation(
                "ready_file 不能为符号链接".into(),
            ));
        }
        fs::remove_file(&args.ready_file)?;
    }

    // 2. Allocate unique non-existent `.old` backup sibling on the same volume.
    let app_name = args
        .target_app
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(|| HelperError::SecurityViolation("target_app 名称无效".into()))?;
    let backup_app = parent.join(format!(
        ".{app_name}.old-{}-{}",
        std::process::id(),
        next_nonce()
    ));
    if fs::symlink_metadata(&backup_app).is_ok() {
        return Err(HelperError::SecurityViolation(
            "备份路径已存在，拒绝覆盖".into(),
        ));
    }

    // 3. Atomic swap: target -> backup, staged -> target, fsync parent.
    fs::rename(&args.target_app, &backup_app)
        .map_err(|e| HelperError::SwapFailed(format!("备份旧版失败: {e}")))?;
    if let Err(err) = fs::rename(&args.staged_app, &args.target_app) {
        return Err(recover_after_swap_step2_failure(
            args,
            &parent,
            &backup_app,
            &err,
        ));
    }
    let _ = sync_dir(&parent);

    // 4. Launch updated bundle with readiness handshake environment variables.
    let launch_result = launch_bundle(
        &args.target_app,
        args.launch_mode,
        &[
            (
                ENV_UPDATE_READY_FILE,
                args.ready_file.to_string_lossy().as_ref(),
            ),
            (ENV_UPDATE_READY_TOKEN, args.ready_token.as_str()),
            (ENV_UPDATE_WINDOW, args.window_target()),
        ],
    );

    let failure_reason = match launch_result {
        Err(reason) => Some(reason),
        Ok(mut maybe_child) => {
            let wait_res = wait_for_ready_handshake(
                &args.ready_file,
                &args.ready_token,
                Duration::from_millis(args.ready_timeout_ms),
                maybe_child.as_mut(),
            );
            match wait_res {
                Ok(()) => None,
                Err(reason) => {
                    if let Some(child) = maybe_child.as_mut() {
                        terminate_direct_child_group(child);
                    }
                    Some(reason)
                }
            }
        }
    };

    if let Some(reason) = failure_reason {
        // Under Launch Services, kill any hung bundle executable + descendants and wait for
        // Launch Services registration to clear BEFORE swapping back and relaunching without `-n`.
        if args.launch_mode == LaunchModeArg::LaunchServices {
            let _ = terminate_bundle_processes(&args.target_app, &[args.wait_pid]);
        }

        let quarantine_path = quarantine_failed_and_restore_backup(
            &args.target_app,
            &backup_app,
            &args.stage_dir,
            &parent,
        )?;
        let _ = sync_dir(&parent);

        write_rollback_notice_if_configured(args, &reason);

        let _ = launch_bundle_detached(
            &args.target_app,
            args.launch_mode,
            &[
                (ENV_UPDATE_ROLLED_BACK, args.expected_version.as_str()),
                (ENV_UPDATE_WINDOW, args.window_target()),
            ],
        );

        if !quarantine_path.starts_with(&args.stage_dir) {
            let _ = fs::remove_dir_all(&quarantine_path);
        }
        let _ = fs::remove_dir_all(&args.stage_dir);
        let _ = sync_dir(&parent);
        return Err(HelperError::RolledBack(reason));
    }

    // 5a. Success: remove `.old` backup, ready file, and staging directory.
    let _ = fs::remove_dir_all(&backup_app);
    let _ = fs::remove_file(&args.ready_file);
    let _ = fs::remove_dir_all(&args.stage_dir);
    let _ = sync_dir(&parent);
    Ok(())
}

fn preswap_codesign_policy(launch_mode: LaunchModeArg) -> BundleCodeSignPolicy {
    match launch_mode {
        LaunchModeArg::LaunchServices => super::default_codesign_policy(),
        LaunchModeArg::DirectExec => {
            if cfg!(debug_assertions) && super::EMBEDDED_CODESIGN_REQUIREMENT.is_none() {
                BundleCodeSignPolicy::Skip
            } else {
                super::default_codesign_policy()
            }
        }
    }
}

fn recover_after_swap_step2_failure(
    args: &ApplyUpdateArgs,
    parent: &Path,
    backup_app: &Path,
    swap_err: &io::Error,
) -> HelperError {
    let reason = format!("原子替换新版失败: {swap_err}");
    if let Err(restore_err) = fs::rename(backup_app, &args.target_app) {
        let _ = sync_dir(parent);
        let combined = format!("{reason}；恢复旧版目录失败: {restore_err}");
        write_rollback_notice_if_configured(args, &combined);
        return HelperError::RollbackFailed(combined);
    }
    let _ = sync_dir(parent);
    write_rollback_notice_if_configured(args, &reason);
    let _ = launch_bundle_detached(
        &args.target_app,
        args.launch_mode,
        &[
            (ENV_UPDATE_ROLLED_BACK, args.expected_version.as_str()),
            (ENV_UPDATE_WINDOW, args.window_target()),
        ],
    );
    let _ = fs::remove_dir_all(&args.stage_dir);
    let _ = sync_dir(parent);
    HelperError::SwapFailed(reason)
}

fn quarantine_failed_and_restore_backup(
    target_app: &Path,
    backup_app: &Path,
    stage_dir: &Path,
    parent: &Path,
) -> Result<PathBuf, HelperError> {
    let pid = std::process::id();
    let app_name = target_app
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or("Meowoo.app");

    let stage_slot = stage_dir.join(format!("failed-new-{pid}-{}.app", next_nonce()));
    let quarantined = match fs::rename(target_app, &stage_slot) {
        Ok(()) => stage_slot,
        Err(first_err) => {
            let mut last_err = first_err;
            let mut moved = None;
            for attempt in 0..3 {
                if attempt > 0 {
                    std::thread::sleep(POLL_STEP);
                }
                let sibling_slot =
                    parent.join(format!(".{app_name}.failed-{pid}-{}", next_nonce()));
                if fs::symlink_metadata(&sibling_slot).is_ok() {
                    continue;
                }
                match fs::rename(target_app, &sibling_slot) {
                    Ok(()) => {
                        moved = Some(sibling_slot);
                        break;
                    }
                    Err(err) => last_err = err,
                }
            }
            let Some(path) = moved else {
                return Err(HelperError::RollbackFailed(format!(
                    "无法隔离失败的新版目录，已保留原目录与旧版备份: {last_err}"
                )));
            };
            path
        }
    };

    if let Err(restore_err) = fs::rename(backup_app, target_app) {
        let _ = fs::rename(&quarantined, target_app);
        let _ = sync_dir(parent);
        return Err(HelperError::RollbackFailed(format!(
            "恢复旧版目录失败: {restore_err}"
        )));
    }
    let _ = sync_dir(parent);
    Ok(quarantined)
}

fn verify_private_stage_dir(stage_dir: &Path) -> Result<(), HelperError> {
    let stage_meta = fs::symlink_metadata(stage_dir)?;
    if stage_meta.file_type().is_symlink() || !stage_meta.is_dir() {
        return Err(HelperError::SecurityViolation(
            "stage_dir 必须为非符号链接目录".into(),
        ));
    }
    let stage_name = stage_dir
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or_default();
    if !stage_name.starts_with('.')
        || !(stage_name.starts_with(".stage-") || stage_name.contains(".stage-"))
    {
        return Err(HelperError::SecurityViolation(
            "stage_dir 命名不符合私有暂存约定".into(),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        let mode = stage_meta.permissions().mode() & 0o777;
        if mode != 0o700 {
            return Err(HelperError::SecurityViolation(format!(
                "stage_dir 权限必须为 0700，实际为 {mode:04o}"
            )));
        }
        let expected_uid = current_effective_uid().map_err(|err| {
            HelperError::SecurityViolation(format!("无法获取当前用户 UID: {err}"))
        })?;
        if stage_meta.uid() != expected_uid {
            return Err(HelperError::SecurityViolation(
                "stage_dir 必须归属当前用户".into(),
            ));
        }
    }
    Ok(())
}

fn validate_apply_paths(args: &ApplyUpdateArgs) -> Result<PathBuf, HelperError> {
    let target_meta = fs::symlink_metadata(&args.target_app)?;
    if target_meta.file_type().is_symlink() || !target_meta.is_dir() {
        return Err(HelperError::SecurityViolation(
            "target_app 必须为非符号链接目录".into(),
        ));
    }
    verify_private_stage_dir(&args.stage_dir)?;
    let staged_meta = fs::symlink_metadata(&args.staged_app)?;
    if staged_meta.file_type().is_symlink() || !staged_meta.is_dir() {
        return Err(HelperError::SecurityViolation(
            "staged_app 必须为非符号链接目录".into(),
        ));
    }

    let parent = args
        .target_app
        .parent()
        .ok_or_else(|| HelperError::SecurityViolation("target_app 缺少父目录".into()))?
        .to_path_buf();
    if args.stage_dir.parent() != Some(parent.as_path()) {
        return Err(HelperError::SecurityViolation(
            "stage_dir 必须是 target_app 的同级兄弟目录".into(),
        ));
    }
    if args.staged_app.parent() != Some(args.stage_dir.as_path()) {
        return Err(HelperError::SecurityViolation(
            "staged_app 必须位于 stage_dir 内".into(),
        ));
    }
    if args.ready_file.parent() != Some(args.stage_dir.as_path()) {
        return Err(HelperError::SecurityViolation(
            "ready_file 必须位于 stage_dir 内".into(),
        ));
    }
    if args.ready_file.file_name() != Some(OsStr::new(READY_TOKEN_FILENAME)) {
        return Err(HelperError::SecurityViolation(
            "ready_file 文件名必须为 ready.token".into(),
        ));
    }

    ensure_same_volume(&parent, &args.target_app, &args.stage_dir)?;
    ensure_same_volume(&parent, &args.target_app, &args.staged_app)?;
    Ok(parent)
}

fn ensure_same_volume(parent: &Path, target_app: &Path, other: &Path) -> Result<(), HelperError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let p_dev = fs::symlink_metadata(parent)?.dev();
        let t_dev = fs::symlink_metadata(target_app)?.dev();
        let o_dev = fs::symlink_metadata(other)?.dev();
        if p_dev != t_dev || p_dev != o_dev {
            return Err(HelperError::SecurityViolation(
                "更新暂存目录与目标应用不在同一卷上，无法执行原子 rename".into(),
            ));
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (parent, target_app, other);
    }
    Ok(())
}

fn wait_for_pid_exit(
    pid: u32,
    timeout: Duration,
    launch_mode: LaunchModeArg,
) -> Result<(), HelperError> {
    let deadline = Instant::now() + timeout;
    while is_pid_alive(pid) {
        if Instant::now() >= deadline {
            return Err(HelperError::WaitPidTimeout(pid));
        }
        std::thread::sleep(POLL_STEP);
    }

    if launch_mode == LaunchModeArg::LaunchServices {
        let ls_deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < ls_deadline && is_lsappinfo_registered(pid) {
            std::thread::sleep(POLL_STEP);
        }
    }
    Ok(())
}

fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let Ok(out) = run_command_with_timeout(
        Command::new("/bin/kill").args(["-0", &pid.to_string()]),
        None,
        KILL_COMMAND_TIMEOUT,
    ) else {
        return false;
    };
    if out.status.success() {
        return true;
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    stderr.contains("Operation not permitted")
}

fn is_pgid_alive(pgid: u32) -> bool {
    if pgid <= 1 {
        return false;
    }
    let Ok(out) = run_command_with_timeout(
        Command::new("/bin/kill").args(["-0", "--", &format!("-{pgid}")]),
        None,
        KILL_COMMAND_TIMEOUT,
    ) else {
        return false;
    };
    if out.status.success() {
        return true;
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    stderr.contains("Operation not permitted")
}

fn send_signal_to_pid(sig: &str, pid: u32) {
    if pid <= 1 {
        return;
    }
    let _ = run_command_with_timeout(
        Command::new("/bin/kill").args([&format!("-{sig}"), &pid.to_string()]),
        None,
        KILL_COMMAND_TIMEOUT,
    );
}

fn send_signal_to_pgid(sig: &str, pgid: u32) {
    if pgid <= 1 {
        return;
    }
    let _ = run_command_with_timeout(
        Command::new("/bin/kill").args([&format!("-{sig}"), "--", &format!("-{pgid}")]),
        None,
        KILL_COMMAND_TIMEOUT,
    );
}

fn terminate_direct_child_group(child: &mut Child) {
    let pgid = child.id();
    if pgid > 1 {
        send_signal_to_pgid("TERM", pgid);
        let deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < deadline {
            let child_exited = matches!(child.try_wait(), Ok(Some(_)));
            if child_exited && !is_pgid_alive(pgid) {
                return;
            }
            std::thread::sleep(POLL_STEP);
        }
        send_signal_to_pgid("KILL", pgid);
    }
    let _ = child.kill();
    let _ = child.wait();
    if pgid > 1 {
        let kill_deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < kill_deadline && is_pgid_alive(pgid) {
            std::thread::sleep(POLL_STEP);
        }
    }
}

/// Discovers and terminates all running processes whose executable lives inside
/// `<target_app>/Contents/MacOS/` (both the resident `meowoo` daemon and on-demand `meowoo-window`
/// UI binary), plus their direct and transitive descendant processes, and waits for Launch
/// Services registration to clear.
///
/// Never signals PID `0`/`1`, the current process, its ancestors, or `exclude_pids`.
/// Returns the PIDs that were targeted for termination.
#[must_use]
pub fn terminate_bundle_processes(target_app: &Path, exclude_pids: &[u32]) -> Vec<u32> {
    let Ok(exe) = resolve_bundle_executable(target_app) else {
        return Vec::new();
    };
    let target_exe = fs::canonicalize(&exe).unwrap_or(exe);
    let macos_dir = target_app.join("Contents").join("MacOS");
    let target_macos_dir = fs::canonicalize(&macos_dir).unwrap_or(macos_dir);

    let my_pid = std::process::id();
    let initial_table = read_ps_table();
    let mut excluded: BTreeSet<u32> = BTreeSet::from([0, 1, my_pid]);
    excluded.extend(exclude_pids.iter().copied());
    excluded.extend(collect_ancestors(my_pid, &initial_table));

    let matched_roots = discover_bundle_pids(&target_exe, &target_macos_dir, &excluded);
    if matched_roots.is_empty() {
        return Vec::new();
    }

    let table = read_ps_table();
    excluded.extend(collect_ancestors(my_pid, &table));
    let mut targets = collect_descendants_bottom_up(&matched_roots, &table, &excluded);
    for &root in &matched_roots {
        if !excluded.contains(&root) {
            targets.push(root);
        }
    }
    if targets.is_empty() {
        return Vec::new();
    }

    for &pid in &targets {
        send_signal_to_pid("TERM", pid);
    }

    let term_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < term_deadline && targets.iter().any(|&pid| is_pid_alive(pid)) {
        std::thread::sleep(POLL_STEP);
    }

    // Re-scan descendants once in case a hung process forked during the SIGTERM window.
    let latest_table = read_ps_table();
    let mut all_targets = targets.clone();
    for desc in collect_descendants_bottom_up(&matched_roots, &latest_table, &excluded) {
        if !all_targets.contains(&desc) {
            all_targets.push(desc);
        }
    }

    let survivors: Vec<u32> = all_targets
        .iter()
        .copied()
        .filter(|&pid| !excluded.contains(&pid) && is_pid_alive(pid))
        .collect();
    if !survivors.is_empty() {
        for &pid in &survivors {
            send_signal_to_pid("KILL", pid);
        }
        let kill_deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < kill_deadline && survivors.iter().any(|&pid| is_pid_alive(pid)) {
            std::thread::sleep(POLL_STEP);
        }
    }

    let ls_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < ls_deadline
        && matched_roots
            .iter()
            .any(|&pid| is_lsappinfo_registered(pid))
    {
        std::thread::sleep(POLL_STEP);
    }

    all_targets
}

#[cfg(target_os = "macos")]
fn discover_bundle_pids(
    target_exe: &Path,
    target_macos_dir: &Path,
    excluded: &BTreeSet<u32>,
) -> BTreeSet<u32> {
    let mut matched = BTreeSet::new();
    let Ok(pids) = libproc::processes::pids_by_type(libproc::processes::ProcFilter::All) else {
        return matched;
    };
    for pid in pids {
        if excluded.contains(&pid) {
            continue;
        }
        let Ok(pid_i32) = i32::try_from(pid) else {
            continue;
        };
        let Ok(path_str) = libproc::proc_pid::pidpath(pid_i32) else {
            continue;
        };
        let proc_path = Path::new(&path_str);
        let canon = fs::canonicalize(proc_path).ok();
        let is_match = proc_path == target_exe
            || proc_path.starts_with(target_macos_dir)
            || canon
                .as_deref()
                .is_some_and(|c| c == target_exe || c.starts_with(target_macos_dir));
        if is_match {
            matched.insert(pid);
        }
    }
    matched
}

#[cfg(not(target_os = "macos"))]
fn discover_bundle_pids(
    _target_exe: &Path,
    _target_macos_dir: &Path,
    _excluded: &BTreeSet<u32>,
) -> BTreeSet<u32> {
    BTreeSet::new()
}

fn read_ps_table() -> Vec<(u32, u32, u32)> {
    let Ok(out) = run_command_with_timeout(
        Command::new("/bin/ps").args(["-axo", "pid=,ppid=,pgid="]),
        None,
        PS_COMMAND_TIMEOUT,
    ) else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    parse_ps_table(&String::from_utf8_lossy(&out.stdout))
}

fn parse_ps_table(raw: &str) -> Vec<(u32, u32, u32)> {
    let mut rows = Vec::new();
    for line in raw.lines() {
        let mut cols = line.split_whitespace();
        let (Some(p), Some(pp), Some(pg)) = (cols.next(), cols.next(), cols.next()) else {
            continue;
        };
        if let (Ok(pid), Ok(ppid), Ok(pgid)) =
            (p.parse::<u32>(), pp.parse::<u32>(), pg.parse::<u32>())
        {
            rows.push((pid, ppid, pgid));
        }
    }
    rows
}

fn collect_ancestors(start_pid: u32, table: &[(u32, u32, u32)]) -> BTreeSet<u32> {
    let ppid_by_pid: BTreeMap<u32, u32> = table.iter().map(|&(p, pp, _)| (p, pp)).collect();
    let mut ancestors = BTreeSet::new();
    let mut cur = start_pid;
    for _ in 0..=table.len() {
        let Some(&ppid) = ppid_by_pid.get(&cur) else {
            break;
        };
        if ppid == 0 || ppid == cur || !ancestors.insert(ppid) {
            break;
        }
        cur = ppid;
    }
    ancestors
}

fn collect_descendants_bottom_up(
    roots: &BTreeSet<u32>,
    table: &[(u32, u32, u32)],
    excluded: &BTreeSet<u32>,
) -> Vec<u32> {
    let mut children_by_ppid: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    for &(pid, ppid, _) in table {
        if pid > 1 {
            children_by_ppid.entry(ppid).or_default().push(pid);
        }
    }

    let mut seen: BTreeSet<u32> = roots.clone();
    let mut queue: VecDeque<u32> = roots.iter().copied().collect();
    let mut bfs_descendants = Vec::new();
    while let Some(parent) = queue.pop_front() {
        if let Some(children) = children_by_ppid.get(&parent) {
            for &child in children {
                if seen.insert(child) {
                    if !excluded.contains(&child) {
                        bfs_descendants.push(child);
                    }
                    queue.push_back(child);
                }
            }
        }
    }
    bfs_descendants.reverse();
    bfs_descendants
}

fn is_lsappinfo_registered(pid: u32) -> bool {
    let Ok(out) = run_command_with_timeout(
        Command::new("/usr/bin/lsappinfo").args(["find", &format!("pid={pid}")]),
        None,
        LSAPPINFO_TIMEOUT,
    ) else {
        return false;
    };
    out.status.success() && !String::from_utf8_lossy(&out.stdout).trim().is_empty()
}

fn launch_bundle(
    target_app: &Path,
    launch_mode: LaunchModeArg,
    env_pairs: &[(&str, &str)],
) -> Result<Option<Child>, String> {
    match launch_mode {
        LaunchModeArg::LaunchServices => {
            let args = build_launch_services_args(target_app, env_pairs);
            let out = run_command_with_timeout(
                Command::new("/usr/bin/open").args(&args),
                None,
                OPEN_BUNDLE_TIMEOUT,
            )
            .map_err(|e| format!("执行 /usr/bin/open 失败: {e}"))?;
            if out.status.success() {
                Ok(None)
            } else {
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                Err(if stderr.is_empty() {
                    format!("open 返回非零状态 {}", out.status)
                } else {
                    format!("open 启动失败: {stderr}")
                })
            }
        }
        LaunchModeArg::DirectExec => {
            let exe = resolve_bundle_executable(target_app)?;
            let mut cmd = Command::new(&exe);
            cmd.stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            for (k, v) in env_pairs {
                cmd.env(k, v);
            }
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt as _;
                cmd.process_group(0);
            }
            let child = cmd
                .spawn()
                .map_err(|e| format!("启动新版本进程失败: {e}"))?;
            Ok(Some(child))
        }
    }
}

fn launch_bundle_detached(
    target_app: &Path,
    launch_mode: LaunchModeArg,
    env_pairs: &[(&str, &str)],
) -> Result<(), String> {
    match launch_mode {
        LaunchModeArg::LaunchServices => {
            let _ = launch_bundle(target_app, launch_mode, env_pairs)?;
            Ok(())
        }
        LaunchModeArg::DirectExec => {
            let exe = resolve_bundle_executable(target_app)?;
            let mut cmd = Command::new(&exe);
            cmd.stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            for (k, v) in env_pairs {
                cmd.env(k, v);
            }
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt as _;
                cmd.process_group(0);
            }
            cmd.spawn()
                .map(|_| ())
                .map_err(|e| format!("重新拉起旧版失败: {e}"))
        }
    }
}

fn resolve_bundle_executable(target_app: &Path) -> Result<PathBuf, String> {
    let plist_path = target_app.join("Contents/Info.plist");
    let plist = read_plist_as_json(&plist_path).map_err(|e| e.to_string())?;
    let exe_name = plist
        .get("CFBundleExecutable")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty() && !s.contains('/') && !s.contains(".."))
        .ok_or_else(|| "Info.plist 缺少合法的 CFBundleExecutable".to_string())?;
    let exe = target_app.join("Contents/MacOS").join(exe_name);
    let meta = fs::symlink_metadata(&exe).map_err(|e| format!("找不到可执行文件: {e}"))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err("主可执行文件不是普通文件".into());
    }
    Ok(exe)
}

fn wait_for_ready_handshake(
    ready_file: &Path,
    expected_token: &str,
    timeout: Duration,
    mut direct_child: Option<&mut Child>,
) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    loop {
        if is_ready_file_valid(ready_file, expected_token) {
            return Ok(());
        }
        if let Some(child) = direct_child.as_deref_mut()
            && let Ok(Some(status)) = child.try_wait()
        {
            // Re-check ready file once in case the launched process wrote it just before exiting.
            if is_ready_file_valid(ready_file, expected_token) {
                return Ok(());
            }
            return Err(format!("新版本在完成启动握手前提前退出 ({status})"));
        }
        if Instant::now() >= deadline {
            return Err("等待新版本启动就绪超时".into());
        }
        std::thread::sleep(POLL_STEP);
    }
}

fn is_ready_file_valid(ready_file: &Path, expected_token: &str) -> bool {
    let Ok(meta) = fs::symlink_metadata(ready_file) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return false;
    }
    fs::read_to_string(ready_file)
        .map(|raw| raw.trim() == expected_token)
        .unwrap_or(false)
}

fn write_rollback_notice_if_configured(args: &ApplyUpdateArgs, reason: &str) {
    let Some(path) = &args.rollback_notice_file else {
        return;
    };
    let notice = RollbackNotice {
        failed_version: args.expected_version.clone(),
        reason: reason.to_string(),
        recorded_at_unix: unix_now(),
    };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(bytes) = serde_json::to_vec_pretty(&notice) {
        let _ = atomic_write_no_symlink(path, &bytes, 0o600);
    }
}

/// Signals startup readiness back to the detached updater helper once the new app UI is alive.
///
/// Strictly requires `MEOWOO_UPDATE_READY_FILE` to point to `ready.token` inside an existing
/// `0700` `.stage-*` directory owned by the current user, refusing arbitrary paths, symlinks,
/// and parent directory creation.
///
/// # Errors
/// Returns [`HelperError`] if `MEOWOO_UPDATE_READY_FILE` is set and violates path/permission checks
/// or cannot be written safely.
pub fn acknowledge_update_ready_from_env() -> Result<bool, HelperError> {
    let Some(ready_path_os) = std::env::var_os(ENV_UPDATE_READY_FILE) else {
        return Ok(false);
    };
    if ready_path_os.is_empty() {
        return Ok(false);
    }
    let ready_path = PathBuf::from(ready_path_os);
    let token = std::env::var(ENV_UPDATE_READY_TOKEN)
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "ready".into());

    acknowledge_update_ready_at(&ready_path, &token)?;
    Ok(true)
}

fn acknowledge_update_ready_at(ready_path: &Path, token: &str) -> Result<(), HelperError> {
    if !ready_path.is_absolute()
        || ready_path
            .components()
            .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(HelperError::SecurityViolation(
            "ready_file 必须是无上级遍历的绝对路径".into(),
        ));
    }
    if ready_path.file_name() != Some(OsStr::new(READY_TOKEN_FILENAME)) {
        return Err(HelperError::SecurityViolation(
            "ready_file 文件名必须为 ready.token".into(),
        ));
    }
    let stage_dir = ready_path
        .parent()
        .ok_or_else(|| HelperError::SecurityViolation("ready_file 缺少父暂存目录".into()))?;
    verify_private_stage_dir(stage_dir)?;

    if let Ok(meta) = fs::symlink_metadata(ready_path)
        && (meta.file_type().is_symlink() || !meta.is_file())
    {
        return Err(HelperError::SecurityViolation(
            "ready_file 不能为符号链接或目录".into(),
        ));
    }

    atomic_write_no_symlink(ready_path, token.as_bytes(), 0o600)?;
    Ok(())
}

/// Reads and deletes a persisted rollback notice file if one exists (never follows symlinks).
#[must_use]
pub fn consume_rollback_notice(path: &Path) -> Option<RollbackNotice> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    let raw = fs::read(path).ok()?;
    let _ = fs::remove_file(path);
    serde_json::from_slice(&raw).ok()
}

/// Sweeps dead-PID `.stage-*` / `.old-*` siblings and stale update cache directories safely.
///
/// Any `.stage-*` directory is preserved if its encoded PID is alive, its `helper.pid` contains a
/// live PID, or the current process's `MEOWOO_UPDATE_READY_FILE` resolves inside that directory.
pub fn cleanup_stale_update_artifacts(
    updates_dir: &Path,
    bundle_parent: Option<&Path>,
    app_name: Option<&str>,
) {
    let env_ready_file = std::env::var_os(ENV_UPDATE_READY_FILE)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    cleanup_stale_update_artifacts_with_ready_file(
        updates_dir,
        bundle_parent,
        app_name,
        env_ready_file.as_deref(),
    );
}

fn cleanup_stale_update_artifacts_with_ready_file(
    updates_dir: &Path,
    bundle_parent: Option<&Path>,
    app_name: Option<&str>,
    active_ready_file: Option<&Path>,
) {
    if let (Some(parent), Some(name)) = (bundle_parent, app_name) {
        let stage_prefix = format!(".{name}.stage-");
        let old_prefix = format!(".{name}.old-");
        let failed_prefix = format!(".{name}.failed-");
        if let Ok(entries) = fs::read_dir(parent) {
            for entry in entries.flatten() {
                let file_name = entry.file_name();
                let Some(s) = file_name.to_str() else {
                    continue;
                };
                let entry_path = entry.path();
                if let Some(rest) = s.strip_prefix(&stage_prefix) {
                    if is_stage_dir_active(&entry_path, rest, active_ready_file) {
                        continue;
                    }
                    if parse_leading_pid(rest).is_some() {
                        let _ = remove_entry_no_follow(&entry_path);
                    }
                } else if let Some(rest) = s
                    .strip_prefix(&old_prefix)
                    .or_else(|| s.strip_prefix(&failed_prefix))
                    && let Some(pid) = parse_leading_pid(rest)
                    && !is_pid_alive(pid)
                {
                    let _ = remove_entry_no_follow(&entry_path);
                }
            }
        }
    }

    if let Ok(entries) = fs::read_dir(updates_dir) {
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let Some(s) = file_name.to_str() else {
                continue;
            };
            let rest = s
                .strip_prefix("unpacked-")
                .or_else(|| s.strip_prefix("download-"));
            let Some(rest) = rest else {
                continue;
            };
            if let Some(pid) = parse_leading_pid(rest)
                && !is_pid_alive(pid)
            {
                let _ = remove_entry_no_follow(&entry.path());
            }
        }
    }
}

fn is_stage_dir_active(stage_dir: &Path, rest: &str, active_ready_file: Option<&Path>) -> bool {
    if parse_leading_pid(rest).is_some_and(is_pid_alive) {
        return true;
    }
    if is_stage_helper_alive(stage_dir) {
        return true;
    }
    if let Some(ready_file) = active_ready_file
        && is_ready_file_inside_stage_dir(stage_dir, ready_file)
    {
        return true;
    }
    false
}

fn is_stage_helper_alive(stage_dir: &Path) -> bool {
    let Ok(stage_meta) = fs::symlink_metadata(stage_dir) else {
        return false;
    };
    if stage_meta.file_type().is_symlink() || !stage_meta.is_dir() {
        return false;
    }
    let helper_pid_path = stage_dir.join(HELPER_PID_FILENAME);
    let Ok(meta) = fs::symlink_metadata(&helper_pid_path) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return false;
    }
    fs::read_to_string(&helper_pid_path)
        .ok()
        .and_then(|raw| raw.trim().parse::<u32>().ok())
        .is_some_and(is_pid_alive)
}

fn is_ready_file_inside_stage_dir(stage_dir: &Path, ready_file: &Path) -> bool {
    if ready_file.starts_with(stage_dir) {
        return true;
    }
    let Ok(stage_meta) = fs::symlink_metadata(stage_dir) else {
        return false;
    };
    if stage_meta.file_type().is_symlink() || !stage_meta.is_dir() {
        return false;
    }
    let Ok(canon_stage) = fs::canonicalize(stage_dir) else {
        return false;
    };
    if let Some(ready_parent) = ready_file.parent()
        && let Ok(parent_meta) = fs::symlink_metadata(ready_parent)
        && !parent_meta.file_type().is_symlink()
        && let Ok(canon_parent) = fs::canonicalize(ready_parent)
    {
        return canon_parent == canon_stage || canon_parent.starts_with(&canon_stage);
    }
    false
}

fn parse_leading_pid(rest: &str) -> Option<u32> {
    rest.split('-').next()?.parse::<u32>().ok()
}

fn remove_entry_no_follow(path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || meta.is_file() {
        fs::remove_file(path)
    } else if meta.is_dir() {
        fs::remove_dir_all(path)
    } else {
        Ok(())
    }
}

fn generate_ready_token() -> String {
    let mut bytes = [0u8; 16];
    if let Ok(mut f) = File::open("/dev/urandom")
        && f.read_exact(&mut bytes).is_ok()
    {
        return hex::encode(bytes);
    }
    format!(
        "{:08x}{:016x}{:08x}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0),
        next_nonce()
    )
}

fn next_nonce() -> u64 {
    let counter = NONCE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    (nanos << 16) ^ counter
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;

    #[test]
    fn launch_services_args_pass_env_and_never_pass_new_instance_flags() {
        let bundle = Path::new("/Applications/Meowoo.app");
        let args = build_launch_services_args(
            bundle,
            &[
                (ENV_UPDATE_READY_FILE, "/tmp/stage/ready.token"),
                (ENV_UPDATE_READY_TOKEN, "abc123"),
            ],
        );
        assert_eq!(
            args,
            vec![
                OsString::from("--env"),
                OsString::from("MEOWOO_UPDATE_READY_FILE=/tmp/stage/ready.token"),
                OsString::from("--env"),
                OsString::from("MEOWOO_UPDATE_READY_TOKEN=abc123"),
                OsString::from("/Applications/Meowoo.app"),
            ]
        );
        assert!(!args.iter().any(|a| a == "-n" || a == "--new"));
    }

    #[test]
    fn apply_args_roundtrip_cli_serialization() {
        let orig = ApplyUpdateArgs {
            wait_pid: 4242,
            target_app: PathBuf::from("/Applications/Meowoo.app"),
            staged_app: PathBuf::from("/Applications/.Meowoo.app.stage-1-2/Meowoo.app"),
            stage_dir: PathBuf::from("/Applications/.Meowoo.app.stage-1-2"),
            ready_file: PathBuf::from("/Applications/.Meowoo.app.stage-1-2/ready.token"),
            ready_token: "deadbeef".into(),
            expected_version: "0.3.0".into(),
            rollback_notice_file: Some(PathBuf::from("/tmp/update-rollback.json")),
            wait_timeout_ms: 5_000,
            ready_timeout_ms: 8_000,
            launch_mode: LaunchModeArg::DirectExec,
            reopen_page: Some(Page::Settings),
        };
        let cli = orig.to_cli_args();
        assert_eq!(cli[0], APPLY_UPDATE_FLAG);
        let parsed = parse_apply_args(&cli[1..]).expect("roundtrip parse");
        assert_eq!(parsed, orig);
        for page in Page::ALL.into_iter().map(Some).chain([None]) {
            let mut args = orig.clone();
            args.reopen_page = page;
            let parsed = parse_apply_args(&args.to_cli_args()[1..]).unwrap();
            assert_eq!(parsed.reopen_page, page);
            let launch = build_launch_services_args(
                &args.target_app,
                &[(ENV_UPDATE_WINDOW, parsed.window_target())],
            );
            assert_eq!(launch.iter().any(|a| a == "-g"), page.is_none());
        }
    }

    #[test]
    fn rollback_notice_atomic_write_and_consume_removes_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(ROLLBACK_NOTICE_FILENAME);
        let notice = RollbackNotice {
            failed_version: "0.3.0".into(),
            reason: "early exit".into(),
            recorded_at_unix: 1_764_640_000,
        };
        let bytes = serde_json::to_vec_pretty(&notice).unwrap();
        atomic_write_no_symlink(&path, &bytes, 0o600).unwrap();
        let consumed = consume_rollback_notice(&path).expect("notice consumed");
        assert_eq!(consumed, notice);
        assert!(!path.exists(), "notice file must be removed after consume");
    }

    #[test]
    fn cleanup_stale_update_artifacts_removes_dead_pid_and_preserves_live_pid() {
        let tmp = tempfile::tempdir().unwrap();
        let apps = tmp.path().join("apps");
        let updates = tmp.path().join("updates");
        fs::create_dir_all(&apps).unwrap();
        fs::create_dir_all(&updates).unwrap();

        let live_pid = std::process::id();
        let dead_pid = 999_999u32;

        let live_stage = apps.join(format!(".Meowoo.app.stage-{live_pid}-1"));
        let helper_protected_stage = apps.join(format!(".Meowoo.app.stage-{dead_pid}-helper"));
        let ready_protected_stage = apps.join(format!(".Meowoo.app.stage-{dead_pid}-ready"));
        let dead_stage = apps.join(format!(".Meowoo.app.stage-{dead_pid}-2"));
        let live_old = apps.join(format!(".Meowoo.app.old-{live_pid}-live"));
        let dead_old = apps.join(format!(".Meowoo.app.old-{dead_pid}-3"));
        let dead_unpacked = updates.join(format!("unpacked-{dead_pid}-4"));
        let live_unpacked = updates.join(format!("unpacked-{live_pid}-5"));
        for d in [
            &live_stage,
            &helper_protected_stage,
            &ready_protected_stage,
            &dead_stage,
            &live_old,
            &dead_old,
            &dead_unpacked,
            &live_unpacked,
        ] {
            fs::create_dir_all(d).unwrap();
        }

        fs::write(
            helper_protected_stage.join(HELPER_PID_FILENAME),
            live_pid.to_string(),
        )
        .unwrap();
        fs::write(dead_stage.join(HELPER_PID_FILENAME), dead_pid.to_string()).unwrap();
        let active_ready_file = ready_protected_stage.join("ready.token");
        fs::write(&active_ready_file, "token").unwrap();

        cleanup_stale_update_artifacts_with_ready_file(
            &updates,
            Some(&apps),
            Some("Meowoo.app"),
            Some(&active_ready_file),
        );

        assert!(live_stage.exists());
        assert!(
            helper_protected_stage.exists(),
            "stage dir with live helper.pid must be preserved"
        );
        assert!(
            ready_protected_stage.exists() && active_ready_file.exists(),
            "stage dir containing MEOWOO_UPDATE_READY_FILE must be preserved"
        );
        assert!(
            live_old.exists(),
            "live .old-<helper_pid> must be preserved"
        );
        assert!(live_unpacked.exists());
        assert!(
            !dead_stage.exists(),
            "stage dir with dead old & helper PID must be removed"
        );
        assert!(!dead_old.exists());
        assert!(!dead_unpacked.exists());
    }

    #[test]
    fn ps_table_collects_transitive_descendants_bottom_up_and_protects_ancestors() {
        let raw = "\
    1     0     1
   50     1    50
  100    50   100
  200   100   200
  201   200   200
  202   201   200
  300     1   300
";
        let table = parse_ps_table(raw);
        let ancestors = collect_ancestors(100, &table);
        assert_eq!(ancestors, BTreeSet::from([1, 50]));

        let roots = BTreeSet::from([200]);
        let excluded = BTreeSet::from([0, 1, 50, 100]);
        let descendants = collect_descendants_bottom_up(&roots, &table, &excluded);
        assert_eq!(descendants, vec![202, 201]);
    }

    fn build_test_app_bundle(parent: &Path, version: &str, marker_file: Option<&Path>) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;

        let app = parent.join("Meowoo.app");
        let macos = app.join("Contents/MacOS");
        fs::create_dir_all(&macos).unwrap();
        let plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleExecutable</key>
  <string>meowoo</string>
  <key>CFBundleIdentifier</key>
  <string>app.meowoo</string>
  <key>CFBundleShortVersionString</key>
  <string>{version}</string>
</dict>
</plist>
"#
        );
        fs::write(app.join("Contents/Info.plist"), plist).unwrap();
        let exe = macos.join("meowoo");
        let script = match marker_file {
            Some(marker) => format!(
                "#!/bin/sh\nprintf '%s|%s\\n' \"{version}\" \"${{MEOWOO_UPDATE_ROLLED_BACK:-}}\" >> \"{}\"\n",
                marker.display()
            ),
            None => "#!/bin/sh\nexit 0\n".to_string(),
        };
        fs::write(&exe, script).unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
        app
    }

    #[test]
    fn acknowledge_update_ready_enforces_stage_dir_mode_filename_and_no_parent_creation() {
        use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _, symlink};

        let tmp = tempfile::tempdir().unwrap();

        let valid_stage = tmp.path().join(".Meowoo.app.stage-123-1");
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&valid_stage)
            .unwrap();
        let valid_ready = valid_stage.join("ready.token");
        acknowledge_update_ready_at(&valid_ready, "tok-abc").expect("valid ready write");
        assert_eq!(fs::read_to_string(&valid_ready).unwrap(), "tok-abc");

        let wrong_name = valid_stage.join("evil.sh");
        assert!(acknowledge_update_ready_at(&wrong_name, "tok").is_err());
        assert!(!wrong_name.exists());

        let non_stage = tmp.path().join("normal-dir");
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&non_stage)
            .unwrap();
        assert!(acknowledge_update_ready_at(&non_stage.join("ready.token"), "tok").is_err());

        let loose_stage = tmp.path().join(".Meowoo.app.stage-123-2");
        fs::DirBuilder::new()
            .mode(0o755)
            .create(&loose_stage)
            .unwrap();
        fs::set_permissions(&loose_stage, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(acknowledge_update_ready_at(&loose_stage.join("ready.token"), "tok").is_err());

        let missing_stage = tmp.path().join(".Meowoo.app.stage-123-missing");
        assert!(acknowledge_update_ready_at(&missing_stage.join("ready.token"), "tok").is_err());
        assert!(!missing_stage.exists());

        let link_stage = tmp.path().join(".Meowoo.app.stage-123-link");
        symlink(&valid_stage, &link_stage).unwrap();
        assert!(acknowledge_update_ready_at(&link_stage.join("ready.token"), "tok").is_err());

        let victim = tmp.path().join("victim.txt");
        fs::write(&victim, b"safe").unwrap();
        fs::remove_file(&valid_ready).unwrap();
        symlink(&victim, &valid_ready).unwrap();
        assert!(acknowledge_update_ready_at(&valid_ready, "overwrite").is_err());
        assert_eq!(fs::read(&victim).unwrap(), b"safe");

        assert!(
            acknowledge_update_ready_at(Path::new(".Meowoo.app.stage-1-1/ready.token"), "t")
                .is_err()
        );
        assert!(
            acknowledge_update_ready_at(
                &valid_stage.join("../.Meowoo.app.stage-123-1/ready.token"),
                "t"
            )
            .is_err()
        );
    }

    #[test]
    fn quarantine_failed_and_restore_backup_uses_sibling_quarantine_and_never_deletes_target_on_error()
     {
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = tempfile::tempdir().unwrap();
        let apps = tmp.path().join("apps");
        fs::create_dir_all(&apps).unwrap();

        let target = apps.join("Meowoo.app");
        let backup = apps.join(".Meowoo.app.old-1-1");
        fs::create_dir_all(&target).unwrap();
        fs::create_dir_all(&backup).unwrap();
        fs::write(target.join("version.txt"), b"new-failed").unwrap();
        fs::write(backup.join("version.txt"), b"old-good").unwrap();

        let missing_stage = apps.join(".Meowoo.app.stage-missing");
        let quarantined =
            quarantine_failed_and_restore_backup(&target, &backup, &missing_stage, &apps)
                .expect("sibling quarantine fallback must succeed");
        assert_eq!(quarantined.parent(), Some(apps.as_path()));
        assert_eq!(fs::read(target.join("version.txt")).unwrap(), b"old-good");
        assert_eq!(
            fs::read(quarantined.join("version.txt")).unwrap(),
            b"new-failed"
        );
        assert!(!backup.exists());

        let ro_apps = tmp.path().join("ro-apps");
        fs::create_dir_all(&ro_apps).unwrap();
        let ro_target = ro_apps.join("Meowoo.app");
        let ro_backup = ro_apps.join(".Meowoo.app.old-1-2");
        let ro_stage = ro_apps.join(".Meowoo.app.stage-missing");
        fs::create_dir_all(&ro_target).unwrap();
        fs::create_dir_all(&ro_backup).unwrap();
        fs::write(ro_target.join("marker.txt"), b"still-here").unwrap();
        fs::write(ro_backup.join("marker.txt"), b"backup-still-here").unwrap();
        fs::set_permissions(&ro_apps, fs::Permissions::from_mode(0o555)).unwrap();

        let err = quarantine_failed_and_restore_backup(&ro_target, &ro_backup, &ro_stage, &ro_apps)
            .expect_err("must propagate RollbackFailed when quarantine rename fails");
        fs::set_permissions(&ro_apps, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(err, HelperError::RollbackFailed(_)));
        assert_eq!(
            fs::read(ro_target.join("marker.txt")).unwrap(),
            b"still-here",
            "target_app must never be removed in-place when quarantine rename fails"
        );
        assert_eq!(
            fs::read(ro_backup.join("marker.txt")).unwrap(),
            b"backup-still-here"
        );
    }

    #[test]
    fn swap_step2_failure_restores_backup_writes_notice_and_relaunches_old_app() {
        use std::os::unix::fs::DirBuilderExt as _;

        let tmp = tempfile::tempdir().unwrap();
        let apps = tmp.path().join("apps");
        fs::create_dir_all(&apps).unwrap();
        let marker = tmp.path().join("relaunch.txt");
        let notice_path = tmp.path().join(ROLLBACK_NOTICE_FILENAME);

        let old_app = build_test_app_bundle(&apps, "0.2.0", Some(&marker));
        let backup_app = apps.join(".Meowoo.app.old-99-1");
        fs::rename(&old_app, &backup_app).unwrap();

        let stage_dir = apps.join(".Meowoo.app.stage-99-1");
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&stage_dir)
            .unwrap();

        let args = ApplyUpdateArgs {
            wait_pid: 0,
            target_app: old_app.clone(),
            staged_app: stage_dir.join("Meowoo.app"),
            stage_dir: stage_dir.clone(),
            ready_file: stage_dir.join(READY_TOKEN_FILENAME),
            ready_token: "tok".into(),
            expected_version: "0.3.0".into(),
            rollback_notice_file: Some(notice_path.clone()),
            wait_timeout_ms: 1_000,
            ready_timeout_ms: 1_000,
            launch_mode: LaunchModeArg::DirectExec,
            reopen_page: Some(Page::Settings),
        };

        let err = recover_after_swap_step2_failure(
            &args,
            &apps,
            &backup_app,
            &io::Error::new(io::ErrorKind::PermissionDenied, "simulated rename failure"),
        );
        assert!(matches!(err, HelperError::SwapFailed(_)));
        assert!(
            old_app.is_dir(),
            "backup_app must be restored to target_app"
        );
        assert!(!backup_app.exists());
        assert!(!stage_dir.exists());

        let notice = consume_rollback_notice(&notice_path).expect("rollback notice written");
        assert_eq!(notice.failed_version, "0.3.0");

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if fs::read_to_string(&marker)
                .map(|s| s.contains("0.2.0|0.3.0"))
                .unwrap_or(false)
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(
            fs::read_to_string(&marker)
                .unwrap_or_default()
                .contains("0.2.0|0.3.0"),
            "restored old app must be relaunched after swap step 2 failure"
        );
    }

    #[test]
    fn execute_apply_update_rejects_toctou_tampered_staged_bundle_before_touching_target() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let apps = tmp.path().join("apps");
        let build = tmp.path().join("build");
        fs::create_dir_all(&apps).unwrap();
        fs::create_dir_all(&build).unwrap();

        let target_app = build_test_app_bundle(&apps, "0.2.0", None);
        let verified_app = build_test_app_bundle(&build, "0.3.0", None);
        let fake_helper = tmp.path().join("helper-bin");
        fs::write(&fake_helper, b"#!/bin/sh\n").unwrap();

        let mut handoff = prepare_same_volume_handoff(
            &target_app,
            &verified_app,
            &fake_helper,
            "0.3.0",
            None,
            LaunchModeArg::DirectExec,
        )
        .expect("prepare handoff");
        handoff.args.wait_pid = 0;

        let res_dir = handoff.args.staged_app.join("Contents/Resources");
        fs::create_dir_all(&res_dir).unwrap();
        symlink("../../../../etc/hosts", res_dir.join("escape")).unwrap();

        let err = execute_apply_update(&handoff.args)
            .expect_err("tampered staged_app must be rejected pre-swap");
        assert!(matches!(err, HelperError::SecurityViolation(_)));
        let plist = read_plist_as_json(&target_app.join("Contents/Info.plist")).unwrap();
        assert_eq!(plist["CFBundleShortVersionString"].as_str(), Some("0.2.0"));

        fs::remove_file(res_dir.join("escape")).unwrap();
        let cs_err = execute_apply_update_with_codesign_policy(
            &handoff.args,
            &BundleCodeSignPolicy::StrictBundle,
        )
        .expect_err("unsigned staged_app must fail strict pre-swap codesign");
        assert!(matches!(cs_err, HelperError::SecurityViolation(_)));
        let plist = read_plist_as_json(&target_app.join("Contents/Info.plist")).unwrap();
        assert_eq!(plist["CFBundleShortVersionString"].as_str(), Some("0.2.0"));
        handoff.cleanup();
    }
}
