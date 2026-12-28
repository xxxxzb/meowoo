//! Same-volume `0700` staging, detached `--apply-app-update` helper, startup ready handshake,
//! automatic rollback, and stale-artifact cleanup with zero `unsafe` code.

use std::collections::{BTreeSet, HashSet};
use std::ffi::OsString;
use std::fs::{self, File, Metadata};
use std::io::{self, Read as _};
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use meowoo_model::Page;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::verify::{BundleCodeSignPolicy, read_plist_as_json, validate_unpacked_bundle};
use crate::util::{
    atomic_write_no_symlink, command_stdout, current_effective_uid, failure_stderr, file_name,
    next_temp_nonce as next_nonce, open_regular_file, regular_file_id, run_command_with_timeout,
    sync_dir, temp_path, unix_time, with_private_dir,
};
use HelperError::{InvalidArgs, RollbackFailed, SecurityViolation};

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

type UpdateResult<T> = Result<T, HelperError>;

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

    fn parse(raw: &str) -> UpdateResult<Self> {
        [Self::LaunchServices, Self::DirectExec]
            .into_iter()
            .find(|mode| mode.as_str() == raw)
            .ok_or_else(|| InvalidArgs(format!("unknown --launch-mode: {raw}")))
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
        let mut args = Vec::with_capacity(25);
        args.push(APPLY_UPDATE_FLAG.into());
        let mut add = |flag: &str, value: OsString| args.extend([flag.into(), value]);
        add("--wait-pid", self.wait_pid.to_string().into());
        add("--target-app", (&self.target_app).into());
        add("--staged-app", (&self.staged_app).into());
        add("--stage-dir", (&self.stage_dir).into());
        add("--ready-file", (&self.ready_file).into());
        add("--ready-token", (&self.ready_token).into());
        add("--expected-version", (&self.expected_version).into());
        add("--wait-timeout-ms", self.wait_timeout_ms.to_string().into());
        add(
            "--ready-timeout-ms",
            self.ready_timeout_ms.to_string().into(),
        );
        add("--launch-mode", self.launch_mode.as_str().into());
        add("--resume-window", self.window_target().into());
        if let Some(notice) = &self.rollback_notice_file {
            add("--rollback-notice-file", notice.into());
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
    pub fn spawn_detached(&self) -> UpdateResult<()> {
        spawn_detached(
            Command::new(&self.helper_bin)
                .args(self.args.to_cli_args())
                .current_dir(&self.stage_dir),
        )?;
        Ok(())
    }

    /// Removes the staging directory if handoff is aborted before the helper runs.
    pub fn cleanup(&self) {
        let _ = fs::remove_dir_all(&self.stage_dir);
    }
}

fn spawn_detached(cmd: &mut Command) -> io::Result<Child> {
    cmd.process_group(0);
    crate::util::spawn_silent(cmd)
}

/// Builds `/usr/bin/open` arguments for Launch Services handoff without `-n`/`--new`.
#[must_use]
pub fn build_launch_services_args(target_app: &Path, env_pairs: &[(&str, &str)]) -> Vec<OsString> {
    let background = env_pairs.contains(&(ENV_UPDATE_WINDOW, "background"));
    let mut args = Vec::with_capacity(env_pairs.len() * 2 + 1 + usize::from(background));
    if background {
        args.push(OsString::from("-g"));
    }
    for (k, v) in env_pairs {
        args.extend(["--env".into(), format!("{k}={v}").into()]);
    }
    args.push(target_app.into());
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
) -> UpdateResult<PreparedHandoff> {
    require_directory(target_app, "目标 .app 必须为普通目录且不能是符号链接")?;
    require_directory(verified_app, "待安装 .app 必须为普通目录")?;
    validate_unpacked_bundle(
        verified_app,
        expected_version,
        &preswap_codesign_policy(launch_mode),
    )
    .map_err(|err| SecurityViolation(format!("暂存前校验待安装应用失败: {err}")))?;

    let (parent, app_name) = bundle_location(target_app, "目标 .app")?;
    let stage_dir = temp_path(parent, format_args!(".{app_name}.stage"));
    let staged_app = stage_dir.join(app_name);
    let helper_bin = stage_dir.join("meowoo-updater-helper");
    with_private_dir(&stage_dir, || -> UpdateResult<()> {
        let target = fs::symlink_metadata(target_app)?;
        let stage = fs::symlink_metadata(&stage_dir)?;
        ensure_same_volume(parent, &[target.dev(), stage.dev()])?;
        let mut copy = Command::new("/usr/bin/ditto");
        command_stdout(copy.arg(verified_app).arg(&staged_app), DITTO_COPY_TIMEOUT)
            .map_err(|err| HelperError::CopyFailed(err.to_string()))?;
        fs::copy(current_exe, &helper_bin)?;
        fs::set_permissions(&helper_bin, fs::Permissions::from_mode(0o700))?;
        Ok(())
    })?;

    Ok(PreparedHandoff {
        helper_bin,
        stage_dir: stage_dir.clone(),
        args: ApplyUpdateArgs {
            wait_pid: std::process::id(),
            target_app: target_app.to_path_buf(),
            staged_app,
            ready_file: stage_dir.join(READY_TOKEN_FILENAME),
            stage_dir,
            ready_token: generate_ready_token(),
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
    let mut args = std::env::args_os();
    if args.nth(1)? != APPLY_UPDATE_FLAG {
        return None;
    }
    let (code, context, error) = match parse_apply_args(args) {
        Err(error) => (2, "invalid arguments", error),
        Ok(args) => match execute_apply_update(&args) {
            Ok(()) => return Some(0),
            Err(error) => (1, "update failed", error),
        },
    };
    eprintln!("[meowoo-updater-helper] {context}: {error}");
    Some(code)
}

fn parse_apply_args(mut args: impl Iterator<Item = OsString>) -> UpdateResult<ApplyUpdateArgs> {
    let mut wait_pid = None;
    let mut target_app = None;
    let mut staged_app = None;
    let mut stage_dir = None;
    let mut ready_file = None;
    let mut rollback_notice_file = None;
    let mut ready_token = None;
    let mut expected_version = None;
    let mut wait_timeout_ms = DEFAULT_WAIT_TIMEOUT_MS;
    let mut ready_timeout_ms = DEFAULT_READY_TIMEOUT_MS;
    let mut launch_mode = LaunchModeArg::default();
    let mut reopen_page = Some(Page::Overview);

    while let Some(raw) = args.next() {
        let flag = raw
            .to_str()
            .ok_or_else(|| InvalidArgs("non-UTF-8 flag".into()))?;
        let val = args
            .next()
            .ok_or_else(|| InvalidArgs(format!("missing value for {flag}")))?;
        let invalid = || InvalidArgs(format!("invalid {flag}"));
        let text = || val.to_str().ok_or_else(invalid);
        let required_text = |value: OsString| {
            let text = value.into_string().map_err(|_| invalid())?;
            Ok::<_, HelperError>((!text.is_empty()).then_some(text))
        };
        let bad_number = |_| InvalidArgs(format!("bad {flag}: {}", val.to_string_lossy()));
        match flag {
            "--target-app" => target_app = Some(val.into()),
            "--staged-app" => staged_app = Some(val.into()),
            "--stage-dir" => stage_dir = Some(val.into()),
            "--ready-file" => ready_file = Some(val.into()),
            "--rollback-notice-file" => rollback_notice_file = Some(val.into()),
            "--wait-pid" => wait_pid = Some(text()?.parse().map_err(bad_number)?),
            "--ready-token" => ready_token = required_text(val)?,
            "--expected-version" => expected_version = required_text(val)?,
            "--wait-timeout-ms" => wait_timeout_ms = text()?.parse().map_err(bad_number)?,
            "--ready-timeout-ms" => ready_timeout_ms = text()?.parse().map_err(bad_number)?,
            "--resume-window" => {
                reopen_page = match text()? {
                    "background" => None,
                    name => Some(Page::from_scene_name(name).ok_or_else(invalid)?),
                };
            }
            "--launch-mode" => launch_mode = LaunchModeArg::parse(text()?)?,
            _ => return Err(InvalidArgs(format!("unknown flag: {flag}"))),
        }
    }

    let missing = |flag: &str| InvalidArgs(format!("missing {flag}"));
    Ok(ApplyUpdateArgs {
        wait_pid: wait_pid.ok_or_else(|| missing("--wait-pid"))?,
        target_app: target_app.ok_or_else(|| missing("--target-app"))?,
        staged_app: staged_app.ok_or_else(|| missing("--staged-app"))?,
        stage_dir: stage_dir.ok_or_else(|| missing("--stage-dir"))?,
        ready_file: ready_file.ok_or_else(|| missing("--ready-file"))?,
        ready_token: ready_token.ok_or_else(|| missing("--ready-token"))?,
        expected_version: expected_version.ok_or_else(|| missing("--expected-version"))?,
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
pub fn execute_apply_update(args: &ApplyUpdateArgs) -> UpdateResult<()> {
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
) -> UpdateResult<()> {
    validate_apply_paths(args)?;

    // Record the live helper PID inside `stage_dir` before waiting, swapping, or launching
    // so the newly launched app's startup cleanup never sweeps the active handoff directory.
    atomic_write_no_symlink(
        &args.stage_dir.join(HELPER_PID_FILENAME),
        std::process::id().to_string().as_bytes(),
        0o600,
    )?;

    args.wait_for_pid_exit()?;

    let (parent, app_name) = validate_apply_paths(args)?;
    validate_unpacked_bundle(&args.staged_app, &args.expected_version, codesign_policy)
        .map_err(|err| SecurityViolation(format!("替换前二次校验暂存包失败: {err}")))?;

    if let Ok(meta) = fs::symlink_metadata(&args.ready_file) {
        require_safe(!meta.is_symlink(), "ready_file 不能为符号链接")?;
        fs::remove_file(&args.ready_file)?;
    }

    // Allocate unique non-existent `.old` backup sibling on the same volume.
    let backup_app = temp_path(parent, format_args!(".{app_name}.old"));
    let target = &args.target_app;
    require_safe(
        fs::symlink_metadata(&backup_app).is_err(),
        "备份路径已存在，拒绝覆盖",
    )?;

    fs::rename(target, &backup_app)
        .map_err(|e| HelperError::SwapFailed(format!("备份旧版失败: {e}")))?;
    fs::rename(&args.staged_app, target)
        .map_err(|err| recover_after_swap_step2_failure(args, parent, &backup_app, &err))?;
    let _ = sync_dir(parent);

    if let Err(reason) = args.launch_and_wait() {
        // Under Launch Services, kill any hung bundle executable + descendants and wait for
        // Launch Services registration to clear BEFORE swapping back and relaunching without `-n`.
        if args.launch_mode == LaunchModeArg::LaunchServices {
            let _ = terminate_bundle_processes(&args.target_app, &[args.wait_pid]);
        }

        let quarantine_path =
            quarantine_failed_and_restore_backup(target, &backup_app, &args.stage_dir, parent)?;
        args.finish_rollback(parent, &reason, Some(quarantine_path));
        return Err(HelperError::RolledBack(reason));
    }

    let _ = fs::remove_dir_all(&backup_app);
    let _ = fs::remove_file(&args.ready_file);
    args.cleanup_stage(parent);
    Ok(())
}

fn preswap_codesign_policy(launch_mode: LaunchModeArg) -> BundleCodeSignPolicy {
    if launch_mode == LaunchModeArg::DirectExec
        && cfg!(debug_assertions)
        && super::EMBEDDED_CODESIGN_REQUIREMENT.is_none()
    {
        BundleCodeSignPolicy::Skip
    } else {
        super::default_codesign_policy()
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
        let combined = format!("{reason}；恢复旧版目录失败: {restore_err}");
        args.record_rollback(parent, &combined);
        return RollbackFailed(combined);
    }
    args.finish_rollback(parent, &reason, None);
    HelperError::SwapFailed(reason)
}

impl ApplyUpdateArgs {
    fn record_rollback(&self, parent: &Path, reason: &str) {
        let _ = sync_dir(parent);
        let Some(path) = &self.rollback_notice_file else {
            return;
        };
        let notice = RollbackNotice {
            failed_version: self.expected_version.clone(),
            reason: reason.to_string(),
            recorded_at_unix: unix_time().as_secs(),
        };
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(bytes) = serde_json::to_vec_pretty(&notice) {
            let _ = atomic_write_no_symlink(path, &bytes, 0o600);
        }
    }

    fn finish_rollback(&self, parent: &Path, reason: &str, quarantine: Option<PathBuf>) {
        self.record_rollback(parent, reason);
        let _ = self.launch(&[
            (ENV_UPDATE_ROLLED_BACK, self.expected_version.as_str()),
            (ENV_UPDATE_WINDOW, self.window_target()),
        ]);
        if let Some(path) = quarantine.filter(|p| !p.starts_with(&self.stage_dir)) {
            let _ = fs::remove_dir_all(path);
        }
        self.cleanup_stage(parent);
    }

    fn cleanup_stage(&self, parent: &Path) {
        let _ = fs::remove_dir_all(&self.stage_dir);
        let _ = sync_dir(parent);
    }
}

fn quarantine_failed_and_restore_backup(
    target_app: &Path,
    backup_app: &Path,
    stage_dir: &Path,
    parent: &Path,
) -> UpdateResult<PathBuf> {
    let pid = std::process::id();
    let app_name = file_name(target_app).unwrap_or("Meowoo.app");
    let mut quarantined = stage_dir.join(format!("failed-new-{pid}-{}.app", next_nonce()));
    let mut alternatives = (0..3).map(|index| {
        if index > 0 {
            std::thread::sleep(POLL_STEP);
        }
        temp_path(parent, format_args!(".{app_name}.failed"))
    });
    while let Err(last_err) = fs::rename(target_app, &quarantined) {
        quarantined = alternatives
            .find(|path| fs::symlink_metadata(path).is_err())
            .ok_or_else(|| {
                RollbackFailed(format!(
                    "无法隔离失败的新版目录，已保留原目录与旧版备份: {last_err}"
                ))
            })?;
    }

    if let Err(restore_err) = fs::rename(backup_app, target_app) {
        let _ = fs::rename(&quarantined, target_app);
        let _ = sync_dir(parent);
        return Err(RollbackFailed(format!("恢复旧版目录失败: {restore_err}")));
    }
    let _ = sync_dir(parent);
    Ok(quarantined)
}

fn bundle_location<'a>(path: &'a Path, label: &str) -> UpdateResult<(&'a Path, &'a str)> {
    let parent = path
        .parent()
        .ok_or_else(|| SecurityViolation(format!("{label} 缺少父目录")))?;
    let name = file_name(path).ok_or_else(|| SecurityViolation(format!("{label} 名称无效")))?;
    Ok((parent, name))
}

fn require_safe(valid: bool, message: &str) -> UpdateResult<()> {
    valid
        .then_some(())
        .ok_or_else(|| SecurityViolation(message.into()))
}

fn require_directory(path: &Path, message: &str) -> UpdateResult<Metadata> {
    let meta = fs::symlink_metadata(path)?;
    require_safe(meta.is_dir(), message)?;
    Ok(meta)
}

fn verify_private_stage_dir(stage_dir: &Path) -> UpdateResult<Metadata> {
    let stage_meta = require_directory(stage_dir, "stage_dir 必须为非符号链接目录")?;
    let stage_name = file_name(stage_dir).unwrap_or_default();
    require_safe(
        stage_name.starts_with('.') && stage_name.contains(".stage-"),
        "stage_dir 命名不符合私有暂存约定",
    )?;
    let mode = stage_meta.mode() & 0o777;
    if mode != 0o700 {
        return Err(SecurityViolation(format!(
            "stage_dir 权限必须为 0700，实际为 {mode:04o}"
        )));
    }
    let expected_uid = current_effective_uid(Duration::from_secs(5))
        .map_err(|err| SecurityViolation(format!("无法获取当前用户 UID: {err}")))?;
    require_safe(
        stage_meta.uid() == expected_uid,
        "stage_dir 必须归属当前用户",
    )?;
    Ok(stage_meta)
}

fn validate_apply_paths(args: &ApplyUpdateArgs) -> UpdateResult<(&Path, &str)> {
    let target = require_directory(&args.target_app, "target_app 必须为非符号链接目录")?;
    let stage = verify_private_stage_dir(&args.stage_dir)?;
    let staged = require_directory(&args.staged_app, "staged_app 必须为非符号链接目录")?;
    let (parent, name) = bundle_location(&args.target_app, "target_app")?;
    require_safe(
        args.stage_dir.parent() == Some(parent),
        "stage_dir 必须是 target_app 的同级兄弟目录",
    )?;
    for (path, field) in [
        (&args.staged_app, "staged_app"),
        (&args.ready_file, "ready_file"),
    ] {
        if path.parent() != Some(&args.stage_dir) {
            return Err(SecurityViolation(format!("{field} 必须位于 stage_dir 内")));
        }
    }
    check_ready_filename(&args.ready_file)?;

    ensure_same_volume(parent, &[target.dev(), stage.dev(), staged.dev()])?;
    Ok((parent, name))
}

fn ensure_same_volume(parent: &Path, devices: &[u64]) -> UpdateResult<()> {
    let device = fs::symlink_metadata(parent)?.dev();
    require_safe(
        devices.iter().all(|&id| id == device),
        "更新暂存目录与目标应用不在同一卷上，无法执行原子 rename",
    )
}

fn timed_out_while(seconds: u64, mut pending: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    while Instant::now() < deadline {
        if !pending() {
            return false;
        }
        std::thread::sleep(POLL_STEP);
    }
    true
}

#[derive(Clone, Copy)]
enum ProcessTarget {
    Pid(u32),
    Group(u32),
}

impl ProcessTarget {
    fn signal(self, signal: &str) -> bool {
        let mut cmd = Command::new("/bin/kill");
        cmd.arg(signal);
        match self {
            Self::Pid(pid) if pid > 1 || (signal == "-0" && pid == 1) => cmd.arg(pid.to_string()),
            Self::Group(id) if id > 1 => cmd.args(["--", &format!("-{id}")]),
            _ => return false,
        };
        run_command_with_timeout(&mut cmd, None, KILL_COMMAND_TIMEOUT).is_ok_and(|out| {
            out.status.success()
                || String::from_utf8_lossy(&out.stderr).contains("Operation not permitted")
        })
    }
}

fn is_pid_alive(pid: u32) -> bool {
    ProcessTarget::Pid(pid).signal("-0")
}

fn signal_and_wait(pids: &[u32], signal: &str, seconds: u64) {
    for &pid in pids {
        ProcessTarget::Pid(pid).signal(signal);
    }
    timed_out_while(seconds, || pids.iter().copied().any(is_pid_alive));
}

fn terminate_direct_child_group(child: &mut Child) {
    let group = ProcessTarget::Group(child.id());
    if child.id() > 1 {
        group.signal("-TERM");
        if !timed_out_while(1, || {
            !matches!(child.try_wait(), Ok(Some(_))) || group.signal("-0")
        }) {
            return;
        }
        group.signal("-KILL");
    }
    let _ = child.kill();
    let _ = child.wait();
    timed_out_while(1, || group.signal("-0"));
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
    let resolve = |path: PathBuf| fs::canonicalize(&path).unwrap_or(path);
    let target_exe = resolve(exe);
    let target_macos_dir = resolve(target_app.join("Contents/MacOS"));

    let my_pid = std::process::id();
    let mut excluded: BTreeSet<u32> = BTreeSet::from([0, 1, my_pid]);
    excluded.extend(exclude_pids.iter().copied());
    excluded.extend(collect_ancestors(my_pid, &read_ps_table()));

    let matched_roots = discover_bundle_pids(&target_exe, &target_macos_dir, &excluded);
    if matched_roots.is_empty() {
        return Vec::new();
    }

    let table = read_ps_table();
    excluded.extend(collect_ancestors(my_pid, &table));
    let mut targets = collect_descendants_bottom_up(&matched_roots, table, &excluded);
    targets.extend(matched_roots.difference(&excluded).copied());
    if targets.is_empty() {
        return targets;
    }
    signal_and_wait(&targets, "-TERM", 2);

    // Re-scan descendants once in case a hung process forked during the SIGTERM window.
    for pid in collect_descendants_bottom_up(&matched_roots, read_ps_table(), &excluded) {
        if !targets.contains(&pid) {
            targets.push(pid);
        }
    }

    let survivors: Vec<u32> = targets
        .iter()
        .copied()
        .filter(|&pid| !excluded.contains(&pid) && is_pid_alive(pid))
        .collect();
    if !survivors.is_empty() {
        signal_and_wait(&survivors, "-KILL", 1);
    }
    timed_out_while(2, || {
        matched_roots.iter().copied().any(is_lsappinfo_registered)
    });
    targets
}

#[cfg(target_os = "macos")]
fn discover_bundle_pids(
    target_exe: &Path,
    target_macos_dir: &Path,
    excluded: &BTreeSet<u32>,
) -> BTreeSet<u32> {
    let matches = |path: &Path| path == target_exe || path.starts_with(target_macos_dir);
    libproc::processes::pids_by_type(libproc::processes::ProcFilter::All)
        .unwrap_or_default()
        .into_iter()
        .filter(|pid| !excluded.contains(pid))
        .filter_map(|pid| {
            let path = libproc::proc_pid::pidpath(i32::try_from(pid).ok()?).ok()?;
            let path = Path::new(&path);
            (matches(path) || fs::canonicalize(path).is_ok_and(|p| matches(&p))).then_some(pid)
        })
        .collect()
}

#[cfg(not(target_os = "macos"))]
fn discover_bundle_pids(
    _target_exe: &Path,
    _target_macos_dir: &Path,
    _excluded: &BTreeSet<u32>,
) -> BTreeSet<u32> {
    BTreeSet::new()
}

type Parents = Vec<(u32, u32)>;

fn read_ps_table() -> Parents {
    command_stdout(
        Command::new("/bin/ps").args(["-axo", "pid=,ppid=,pgid="]),
        PS_COMMAND_TIMEOUT,
    )
    .map(|out| parse_ps_table(&String::from_utf8_lossy(&out)))
    .unwrap_or_default()
}

fn parse_ps_table(raw: &str) -> Parents {
    fn row<'a>(mut cols: impl Iterator<Item = &'a str>) -> Option<(u32, u32)> {
        let mut next = || cols.next()?.parse::<u32>().ok();
        let pair = (next()?, next()?);
        next()?;
        Some(pair)
    }
    raw.lines()
        .filter_map(|line| {
            row(line.split_ascii_whitespace()).or_else(|| row(line.split_whitespace()))
        })
        .collect()
}

fn collect_ancestors(start_pid: u32, table: &[(u32, u32)]) -> BTreeSet<u32> {
    let mut parents = std::borrow::Cow::Borrowed(table);
    if !parents.is_sorted_by_key(|row| row.0) {
        parents.to_mut().sort_by_key(|row| row.0);
    }
    let mut ancestors = BTreeSet::new();
    let mut current = start_pid;
    loop {
        let end = parents.partition_point(|&(pid, _)| pid <= current);
        let Some(&(pid, parent)) = parents[..end].last() else {
            break;
        };
        if pid != current || parent == 0 || parent == current || !ancestors.insert(parent) {
            break;
        }
        current = parent;
    }
    ancestors
}

fn collect_descendants_bottom_up(
    roots: &BTreeSet<u32>,
    mut children: Parents,
    excluded: &BTreeSet<u32>,
) -> Vec<u32> {
    children.sort_by_key(|&(_, parent)| parent);

    let mut seen: HashSet<_> = roots.iter().copied().collect();
    let mut queue: Vec<_> = roots.iter().copied().collect();
    let mut cursor = 0;
    while let Some(&parent) = queue.get(cursor) {
        cursor += 1;
        let start = children.partition_point(|&(_, ppid)| ppid < parent);
        let direct = children[start..]
            .iter()
            .take_while(|row| row.1 == parent)
            .map(|&(pid, _)| pid);
        queue.extend(direct.filter(|&pid| pid > 1 && seen.insert(pid)));
    }
    // Roots form the visited prefix and cannot reappear in the descendant suffix.
    queue.reverse();
    queue.truncate(queue.len() - roots.len());
    queue.retain(|pid| !excluded.contains(pid));
    queue
}

fn is_lsappinfo_registered(pid: u32) -> bool {
    command_stdout(
        Command::new("/usr/bin/lsappinfo").args(["find", &format!("pid={pid}")]),
        LSAPPINFO_TIMEOUT,
    )
    .is_ok_and(|out| !String::from_utf8_lossy(&out).trim().is_empty())
}

impl ApplyUpdateArgs {
    fn wait_for_pid_exit(&self) -> UpdateResult<()> {
        let pid = self.wait_pid;
        let deadline = Instant::now() + Duration::from_millis(self.wait_timeout_ms);
        while is_pid_alive(pid) {
            if Instant::now() >= deadline {
                return Err(HelperError::WaitPidTimeout(pid));
            }
            std::thread::sleep(POLL_STEP);
        }

        if self.launch_mode == LaunchModeArg::LaunchServices {
            timed_out_while(2, || is_lsappinfo_registered(pid));
        }
        Ok(())
    }

    fn launch_and_wait(&self) -> Result<(), String> {
        let path = self.ready_file.to_string_lossy();
        let mut child = self.launch(&[
            (ENV_UPDATE_READY_FILE, &path),
            (ENV_UPDATE_READY_TOKEN, &self.ready_token),
            (ENV_UPDATE_WINDOW, self.window_target()),
        ])?;
        let deadline = Instant::now() + Duration::from_millis(self.ready_timeout_ms);
        let ready = || is_ready_file_valid(&self.ready_file, &self.ready_token);
        let error = loop {
            if ready() {
                return Ok(());
            }
            if let Some(child) = child.as_mut()
                && let Ok(Some(status)) = child.try_wait()
            {
                // Re-check ready file once in case the launched process wrote it just before exiting.
                if ready() {
                    return Ok(());
                }
                break format!("新版本在完成启动握手前提前退出 ({status})");
            }
            if Instant::now() >= deadline {
                break "等待新版本启动就绪超时".into();
            }
            std::thread::sleep(POLL_STEP);
        };
        if let Some(child) = child.as_mut() {
            terminate_direct_child_group(child);
        }
        Err(error)
    }

    fn launch(&self, env_pairs: &[(&str, &str)]) -> Result<Option<Child>, String> {
        if self.launch_mode == LaunchModeArg::DirectExec {
            let exe = resolve_bundle_executable(&self.target_app)?;
            let mut cmd = Command::new(exe);
            cmd.current_dir("/").envs(env_pairs.iter().copied());
            return spawn_detached(&mut cmd)
                .map(Some)
                .map_err(|e| format!("启动新版本进程失败: {e}"));
        }
        let args = build_launch_services_args(&self.target_app, env_pairs);
        let mut cmd = Command::new("/usr/bin/open");
        let out = run_command_with_timeout(cmd.args(args), None, OPEN_BUNDLE_TIMEOUT)
            .map_err(|e| format!("执行 /usr/bin/open 失败: {e}"))?;
        let Some(stderr) = failure_stderr(&out) else {
            return Ok(None);
        };
        Err(match stderr.trim() {
            "" => format!("open 返回非零状态 {}", out.status),
            detail => format!("open 启动失败: {detail}"),
        })
    }
}

fn resolve_bundle_executable(target_app: &Path) -> Result<PathBuf, String> {
    let plist_path = target_app.join("Contents/Info.plist");
    let plist = read_plist_as_json(&plist_path).map_err(|e| e.to_string())?;
    let exe_name = plist["CFBundleExecutable"]
        .as_str()
        .filter(|s| !s.is_empty() && !s.contains('/') && !s.contains(".."))
        .ok_or_else(|| "Info.plist 缺少合法的 CFBundleExecutable".to_string())?;
    let exe = target_app.join("Contents/MacOS").join(exe_name);
    regular_file_id(&exe)
        .map_err(|e| format!("找不到可执行文件: {e}"))?
        .ok_or_else(|| "主可执行文件不是普通文件".to_owned())?;
    Ok(exe)
}

fn is_ready_file_valid(ready_file: &Path, expected_token: &str) -> bool {
    read_regular_file(ready_file).is_some_and(|raw| raw.trim() == expected_token)
}

fn read_regular_file(path: &Path) -> Option<String> {
    io::read_to_string(open_regular_file(path).ok()?).ok()
}

fn active_ready_path() -> Option<PathBuf> {
    std::env::var_os(ENV_UPDATE_READY_FILE)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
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
pub fn acknowledge_update_ready_from_env() -> UpdateResult<bool> {
    let Some(ready_path) = active_ready_path() else {
        return Ok(false);
    };
    let token = std::env::var(ENV_UPDATE_READY_TOKEN)
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "ready".into());

    acknowledge_update_ready_at(&ready_path, &token)?;
    Ok(true)
}

fn check_ready_filename(ready_path: &Path) -> UpdateResult<()> {
    require_safe(
        file_name(ready_path) == Some(READY_TOKEN_FILENAME),
        "ready_file 文件名必须为 ready.token",
    )
}

fn acknowledge_update_ready_at(ready_path: &Path, token: &str) -> UpdateResult<()> {
    crate::validate_absolute_path(ready_path, "ready_file")
        .map_err(|_| SecurityViolation("ready_file 必须是无上级遍历的绝对路径".into()))?;
    check_ready_filename(ready_path)?;
    let stage_dir = ready_path
        .parent()
        .ok_or_else(|| SecurityViolation("ready_file 缺少父暂存目录".into()))?;
    verify_private_stage_dir(stage_dir)?;

    if let Ok(meta) = fs::symlink_metadata(ready_path) {
        require_safe(meta.is_file(), "ready_file 不能为符号链接或目录")?;
    }

    atomic_write_no_symlink(ready_path, token.as_bytes(), 0o600)?;
    Ok(())
}

/// Reads and deletes a persisted rollback notice file if one exists (never follows symlinks).
#[must_use]
pub fn consume_rollback_notice(path: &Path) -> Option<RollbackNotice> {
    let mut raw = Vec::new();
    open_regular_file(path).ok()?.read_to_end(&mut raw).ok()?;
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
    cleanup_stale_update_artifacts_with_ready_file(
        updates_dir,
        bundle_parent,
        app_name,
        active_ready_path().as_deref(),
    );
}

fn cleanup_stale_update_artifacts_with_ready_file(
    updates_dir: &Path,
    bundle_parent: Option<&Path>,
    app_name: Option<&str>,
    active_ready_file: Option<&Path>,
) {
    let sweep = |dir: &Path, prefix: &str, kinds: &[&str]| {
        let artifact = |name: &str| {
            let (kind, rest) = name.strip_prefix(prefix)?.split_once('-')?;
            if !kinds.contains(&kind) {
                return None;
            }
            let pid = rest.split('-').next()?.parse::<u32>().ok()?;
            Some((pid, kind == "stage"))
        };
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let Some((pid, stage)) = entry.file_name().to_str().and_then(artifact) else {
                continue;
            };
            let path = entry.path();
            if !is_pid_alive(pid) && !(stage && is_stage_dir_active(&path, active_ready_file)) {
                let _ = remove_entry_no_follow(&path);
            }
        }
    };
    if let (Some(parent), Some(name)) = (bundle_parent, app_name) {
        sweep(parent, &format!(".{name}."), &["old", "failed", "stage"]);
    }
    sweep(updates_dir, "", &["unpacked", "download"]);
}

fn is_stage_dir_active(stage: &Path, active_ready_file: Option<&Path>) -> bool {
    if active_ready_file.is_some_and(|file| file.starts_with(stage)) {
        return true;
    }
    if !fs::symlink_metadata(stage).is_ok_and(|m| m.is_dir()) {
        return false;
    }
    if read_regular_file(&stage.join(HELPER_PID_FILENAME))
        .and_then(|raw| raw.trim().parse().ok())
        .is_some_and(is_pid_alive)
    {
        return true;
    }
    let Some(parent) = active_ready_file.and_then(Path::parent) else {
        return false;
    };
    fs::symlink_metadata(parent).is_ok_and(|m| !m.is_symlink())
        && fs::canonicalize(stage)
            .is_ok_and(|root| fs::canonicalize(parent).is_ok_and(|p| p.starts_with(root)))
}

fn remove_entry_no_follow(path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.is_symlink() || meta.is_file() {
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
        unix_time().as_nanos() as u64,
        next_nonce()
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;

    #[test]
    fn same_volume_requires_every_swap_participant_to_match_the_parent() {
        let tmp = tempfile::tempdir().unwrap();
        let parent = tmp.path();
        let dev = fs::symlink_metadata(parent).unwrap().dev();
        assert!(ensure_same_volume(parent, &[dev, dev]).is_ok());
        assert!(ensure_same_volume(parent, &[dev, dev, dev]).is_ok());
        for i in 0..3 {
            let mut devices = [dev; 3];
            devices[i] ^= 1;
            assert!(matches!(ensure_same_volume(parent, &devices),
                Err(SecurityViolation(message)) if message.contains("原子 rename")));
        }
    }

    #[test]
    fn apply_paths_recheck_permissions_and_links_on_every_pass() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("Meowoo.app");
        let stage = tmp.path().join(".Meowoo.app.stage-fixture");
        fs::create_dir(&target).unwrap();
        crate::util::create_private_dir(&stage).unwrap();
        let staged = stage.join("Meowoo.app");
        fs::create_dir(&staged).unwrap();
        let mut args = ApplyUpdateArgs {
            wait_pid: 0,
            target_app: target.clone(),
            staged_app: staged.clone(),
            stage_dir: stage.clone(),
            ready_file: stage.join(READY_TOKEN_FILENAME),
            ready_token: "ready".into(),
            expected_version: "0.1.0".into(),
            rollback_notice_file: None,
            wait_timeout_ms: 0,
            ready_timeout_ms: 0,
            launch_mode: LaunchModeArg::DirectExec,
            reopen_page: None,
        };
        assert_eq!(
            validate_apply_paths(&args).unwrap(),
            (tmp.path(), "Meowoo.app")
        );
        fs::set_permissions(&stage, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(
            validate_apply_paths(&args),
            Err(SecurityViolation(_))
        ));
        fs::set_permissions(&stage, fs::Permissions::from_mode(0o700)).unwrap();
        fs::remove_dir(&staged).unwrap();
        symlink(&target, &staged).unwrap();
        assert!(matches!(
            validate_apply_paths(&args),
            Err(SecurityViolation(_))
        ));
        args.staged_app = target.clone();
        assert!(matches!(
            validate_apply_paths(&args),
            Err(SecurityViolation(_))
        ));
        assert!(target.is_dir());
    }

    #[test]
    fn apply_args_reject_invalid_values_before_touching_the_filesystem() {
        use std::os::unix::ffi::OsStringExt as _;
        let invalid = OsString::from_vec(vec![0xff]);
        for (flag, value, expected) in [
            ("--wait-pid", invalid.clone(), "invalid --wait-pid"),
            (
                "--wait-timeout-ms",
                "-1".into(),
                "bad --wait-timeout-ms: -1",
            ),
            (
                "--launch-mode",
                "unknown".into(),
                "unknown --launch-mode: unknown",
            ),
            ("--resume-window", invalid, "invalid --resume-window"),
            ("--unknown", "x".into(), "unknown flag: --unknown"),
        ] {
            assert!(
                matches!(parse_apply_args([flag.into(), value].into_iter()), Err(InvalidArgs(msg)) if msg == expected)
            );
        }
    }

    #[test]
    fn handoff_paths_preserve_os_bytes_and_last_value_with_legacy_defaults() {
        use std::os::unix::ffi::OsStringExt as _;
        let path = OsString::from_vec(vec![b'/', 0xff]);
        let mut args: Vec<OsString> = [
            "--ready-token",
            "tok",
            "--expected-version",
            "0.1.0",
            "--wait-pid",
            "0",
            "--target-app",
            "old",
            "--ready-file",
            "ready",
            "--stage-dir",
            "stage",
            "--staged-app",
            "staged",
            "--target-app",
        ]
        .into_iter()
        .map(Into::into)
        .collect();
        args.push(path.clone());
        let parsed = parse_apply_args(args.clone().into_iter()).unwrap();
        assert_eq!(parsed.target_app.as_os_str(), path);
        assert_eq!(parsed.launch_mode, LaunchModeArg::LaunchServices);
        assert_eq!(parsed.wait_timeout_ms, 15_000);
        assert_eq!(parsed.ready_timeout_ms, 20_000);
        assert_eq!(parsed.reopen_page, Some(Page::Overview));
        assert_eq!(
            parse_apply_args(parsed.to_cli_args().into_iter().skip(1)).unwrap(),
            parsed
        );
        args.extend(["--ready-token".into(), "".into()]);
        assert!(
            matches!(parse_apply_args(args.into_iter()), Err(InvalidArgs(msg)) if msg == "missing --ready-token")
        );
        assert!(
            matches!(parse_apply_args(["--wait-pid".into(), "0".into()].into_iter()), Err(InvalidArgs(msg)) if msg == "missing --target-app")
        );
    }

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
        let parsed = parse_apply_args(cli[1..].iter().cloned()).expect("roundtrip parse");
        assert_eq!(parsed, orig);
        for flag in ["--ready-token", "--expected-version"] {
            let mut duplicate = cli[1..].to_vec();
            duplicate.push(flag.into());
            assert!(
                matches!(parse_apply_args(duplicate.iter().cloned()), Err(InvalidArgs(msg)) if msg == format!("missing value for {flag}"))
            );
            duplicate.push(OsString::new());
            assert!(
                matches!(parse_apply_args(duplicate.iter().cloned()), Err(InvalidArgs(msg)) if msg == format!("missing {flag}"))
            );
        }
        for page in Page::ALL.into_iter().map(Some).chain([None]) {
            let mut args = orig.clone();
            args.reopen_page = page;
            let parsed = parse_apply_args(args.to_cli_args().into_iter().skip(1)).unwrap();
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
    fn sweep_limits_each_directory_to_its_own_artifacts() {
        let apps = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let cases = [
            (apps.path(), ".Test-beta.app.stage-0-x", false),
            (apps.path(), ".Test-beta.app.failed-0", false),
            (apps.path(), ".Test-beta.app.download-0-x", true),
            (apps.path(), ".Test-beta.app.stage--0", true),
            (apps.path(), ".Test-beta.app.stage-0x", true),
            (apps.path(), ".Test-beta.app.old-4294967296", true),
            (apps.path(), ".Test.app.old-0", true),
            (cache.path(), "download-0", false),
            (cache.path(), "stage-0", true),
            (cache.path(), ".Test-beta.app.old-0", true),
        ];
        for (dir, name, _) in cases {
            fs::create_dir(dir.join(name)).unwrap();
        }
        cleanup_stale_update_artifacts_with_ready_file(
            cache.path(),
            Some(apps.path()),
            Some("Test-beta.app"),
            None,
        );
        for (dir, name, keep) in cases {
            assert_eq!(dir.join(name).is_dir(), keep, "{name}");
        }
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
        let descendants = collect_descendants_bottom_up(&roots, table, &excluded);
        assert_eq!(descendants, vec![202, 201]);
    }

    #[test]
    fn ancestor_scan_retains_last_parent_for_repeated_pids_and_stops_at_cycles() {
        for raw in ["2 1 1\n3 1 1\n3 2 1", "3 1 1\n2\u{2003}1 1\n3 2 1"] {
            assert_eq!(
                collect_ancestors(3, &parse_ps_table(raw)),
                BTreeSet::from([1, 2])
            );
        }
        assert_eq!(
            collect_ancestors(3, &[(2, 3), (3, 2)]),
            BTreeSet::from([2, 3])
        );
        assert!(collect_ancestors(3, &[(2, 1), (4, 1)]).is_empty());
    }

    #[test]
    fn descendant_scan_preserves_order_with_cycles_duplicates_and_exclusions() {
        let table = parse_ps_table("9 8 1\n4 3 1\n8 3 1\n1 3 1\n3 9 1\n5 3 1\n8 3 1\n7 3 bad");
        let roots = BTreeSet::from([3]);
        let excluded = BTreeSet::from([8]);
        assert_eq!(
            collect_descendants_bottom_up(&roots, table, &excluded),
            [9, 5, 4]
        );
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
    fn executable_resolution_rejects_unsafe_names_and_final_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let app = build_test_app_bundle(tmp.path(), "0.3.0", None);
        let exe = app.join("Contents/MacOS/meowoo");
        assert_eq!(resolve_bundle_executable(&app).unwrap(), exe);
        let original = exe.with_file_name("original");
        fs::rename(&exe, &original).unwrap();
        std::os::unix::fs::symlink(original, &exe).unwrap();
        assert_eq!(
            resolve_bundle_executable(&app).unwrap_err(),
            "主可执行文件不是普通文件"
        );
        fs::remove_file(&exe).unwrap();
        assert!(
            resolve_bundle_executable(&app)
                .unwrap_err()
                .starts_with("找不到可执行文件: ")
        );
        let path = app.join("Contents/Info.plist");
        let xml = fs::read_to_string(&path).unwrap();
        for name in ["../original", "me..ow", ""] {
            fs::write(&path, xml.replace(">meowoo<", &format!(">{name}<"))).unwrap();
            assert_eq!(
                resolve_bundle_executable(&app).unwrap_err(),
                "Info.plist 缺少合法的 CFBundleExecutable"
            );
        }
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
    fn failed_restore_preserves_stage_target_backup_and_records_both_failures() {
        let tmp = tempfile::tempdir().unwrap();
        let parent = tmp.path();
        let target = parent.join("Meowoo.app");
        let backup = parent.join(".Meowoo.app.old-0");
        let stage = parent.join(".Meowoo.app.stage-0");
        for path in [&target, &backup, &stage] {
            fs::create_dir(path).unwrap();
            fs::write(
                path.join("marker"),
                path.file_name().unwrap().as_encoded_bytes(),
            )
            .unwrap();
        }
        let notice = parent.join(ROLLBACK_NOTICE_FILENAME);
        let args = ApplyUpdateArgs {
            target_app: target.clone(),
            stage_dir: stage.clone(),
            staged_app: stage.join("Meowoo.app"),
            ready_file: stage.join(READY_TOKEN_FILENAME),
            rollback_notice_file: Some(notice.clone()),
            ready_token: "test".into(),
            expected_version: "0.3.0".into(),
            wait_pid: 0,
            wait_timeout_ms: 0,
            ready_timeout_ms: 0,
            launch_mode: LaunchModeArg::DirectExec,
            reopen_page: None,
        };
        let err = recover_after_swap_step2_failure(
            &args,
            parent,
            &backup,
            &io::Error::other("swap denied"),
        );
        let RollbackFailed(reason) = err else {
            panic!("unexpected error: {err}")
        };
        assert!(reason.contains("swap denied"));
        assert!(reason.contains("恢复旧版目录失败"));
        assert_eq!(consume_rollback_notice(&notice).unwrap().reason, reason);
        for path in [&target, &backup, &stage] {
            assert_eq!(
                fs::read(path.join("marker")).unwrap(),
                path.file_name().unwrap().as_encoded_bytes()
            );
        }
    }

    #[test]
    fn missing_backup_after_quarantine_puts_failed_bundle_back() {
        let tmp = tempfile::tempdir().unwrap();
        let parent = tmp.path();
        let stage = parent.join(".Meowoo.app.stage-0");
        let target = parent.join("Meowoo.app");
        fs::create_dir(&stage).unwrap();
        fs::create_dir(&target).unwrap();
        fs::write(target.join("marker"), b"new").unwrap();
        let result =
            quarantine_failed_and_restore_backup(&target, &parent.join("missing"), &stage, parent);
        assert!(
            matches!(result, Err(RollbackFailed(message)) if message.starts_with("恢复旧版目录失败"))
        );
        assert_eq!(fs::read(target.join("marker")).unwrap(), b"new");
        assert_eq!(fs::read_dir(&stage).unwrap().count(), 0);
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

    #[cfg(unix)]
    #[test]
    fn ready_and_rollback_files_are_never_read_through_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("real");
        let link = tmp.path().join("link");
        fs::write(&file, "token").unwrap();
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(is_ready_file_valid(&file, "token"));
        assert!(!is_ready_file_valid(&link, "token"));
        fs::write(
            &file,
            br#"{"failed_version":"1.0.0","reason":"test","recorded_at_unix":1}"#,
        )
        .unwrap();
        assert!(consume_rollback_notice(&link).is_none());
        assert!(link.is_symlink());
        assert_eq!(consume_rollback_notice(&file).unwrap().reason, "test");
    }
}
