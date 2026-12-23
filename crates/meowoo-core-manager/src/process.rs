//! Core process supervision: stale PID verification, `-v` / `-t` validation, spawn, health check,
//! and graceful SIGTERM -> SIGKILL teardown.

use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use meowoo_core_client::CoreClient;
use meowoo_model::CoreVersion;
use thiserror::Error;
use tokio::process::{Child, Command};
use tracing::{info, warn};

use crate::paths::{AppDirs, atomic_write_private, atomic_write_public};

/// Allows `meow-rs` enough time on `SIGTERM` to tear down TUN routes and restore macOS DNS.
const SHUTDOWN_WAIT: Duration = Duration::from_secs(5);
const VERSION_CHECK_TIMEOUT: Duration = Duration::from_secs(10);
const CONFIG_CHECK_TIMEOUT: Duration = Duration::from_secs(15);
#[cfg(unix)]
const SECRET_BYTES: usize = 32;
#[cfg(unix)]
const STALE_REAP_GRACE: Duration = Duration::from_millis(1000);
#[cfg(unix)]
const STALE_REAP_KILL_WAIT: Duration = Duration::from_millis(500);
#[cfg(unix)]
const STALE_REAP_POLL: Duration = Duration::from_millis(50);

#[derive(Debug, Error)]
pub enum ProcessError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("core version check failed: {0}")]
    VersionCheck(String),
    #[error("core config check (-t) failed: {0}")]
    ConfigCheck(String),
    #[error("health check failed: {0}")]
    HealthCheck(String),
}

/// Runs `meow -v` with an explicit timeout and parses `Meow Meta <semver>`.
pub async fn validate_version(binary: &Path) -> Result<CoreVersion, ProcessError> {
    validate_version_with_timeout(binary, VERSION_CHECK_TIMEOUT).await
}

async fn validate_version_with_timeout(
    binary: &Path,
    timeout: Duration,
) -> Result<CoreVersion, ProcessError> {
    let child = Command::new(binary)
        .arg("-v")
        .kill_on_drop(true)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let out = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .map_err(|_| {
            ProcessError::VersionCheck(format!("core version check timed out after {timeout:?}"))
        })??;
    if !out.status.success() {
        return Err(ProcessError::VersionCheck(
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    CoreVersion::parse_cli_output(&stdout).ok_or_else(|| {
        ProcessError::VersionCheck(format!("unrecognized output: {}", stdout.trim()))
    })
}

/// Runs `meow -t --no-external-plugins -d <home> -f <config>` with an explicit timeout to verify
/// a configuration before applying or upgrading.
pub async fn validate_config(
    binary: &Path,
    home: &Path,
    config: &Path,
) -> Result<(), ProcessError> {
    validate_config_with_timeout(binary, home, config, CONFIG_CHECK_TIMEOUT).await
}

async fn validate_config_with_timeout(
    binary: &Path,
    home: &Path,
    config: &Path,
    timeout: Duration,
) -> Result<(), ProcessError> {
    let child = Command::new(binary)
        .arg("-t")
        .arg("--no-external-plugins")
        .arg("-d")
        .arg(home)
        .arg("-f")
        .arg(config)
        .kill_on_drop(true)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let out = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .map_err(|_| {
            ProcessError::ConfigCheck(format!(
                "core config check (-t) timed out after {timeout:?}"
            ))
        })??;
    if out.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let msg = if !stderr.trim().is_empty() {
            stderr.trim().to_string()
        } else {
            stdout.trim().to_string()
        };
        Err(ProcessError::ConfigCheck(msg))
    }
}

/// Ensures a `0600` secret file exists and returns its secret token.
///
/// # Errors
/// Rejects links, non-regular files, foreign owners and I/O failures.
pub fn ensure_secret_file(dirs: &AppDirs) -> Result<String, ProcessError> {
    #[cfg(unix)]
    if let Some(secret) = read_private_secret(&dirs.secret_file)? {
        return Ok(secret);
    }
    let secret = generate_secret()?;
    atomic_write_private(&dirs.secret_file, secret.as_bytes())?;
    Ok(secret)
}

#[cfg(unix)]
fn read_private_secret(path: &Path) -> std::io::Result<Option<String>> {
    use rustix::fs::{Mode, OFlags, open};
    use rustix::io::Errno;
    use std::io::{Error, ErrorKind, Read as _};
    use std::os::unix::fs::MetadataExt as _;

    let flags =
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY;
    let file = match open(path, flags, Mode::empty()) {
        Ok(fd) => fs::File::from(fd),
        Err(Errno::NOENT) => return Ok(None),
        Err(Errno::LOOP) => {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "refused non-regular secret file",
            ));
        }
        Err(err) => return Err(err.into()),
    };
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "refused non-regular or multiply linked secret file",
        ));
    }
    if meta.uid() != rustix::process::geteuid().as_raw() {
        return Err(Error::new(
            ErrorKind::PermissionDenied,
            "unexpected secret file owner",
        ));
    }
    if meta.mode() & 0o7777 != 0o600 {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    file.take((SECRET_BYTES * 2 + 1) as u64)
        .read_to_end(&mut bytes)?;
    Ok(String::from_utf8(bytes)
        .ok()
        .filter(|s| s.len() == SECRET_BYTES * 2 && s.bytes().all(|b| b.is_ascii_hexdigit())))
}

fn generate_secret() -> Result<String, ProcessError> {
    #[cfg(unix)]
    {
        generate_secret_from_path(Path::new("/dev/urandom"))
    }
    #[cfg(not(unix))]
    {
        Err(ProcessError::Io(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "OS CSPRNG secret generation is unsupported on this platform",
        )))
    }
}

#[cfg(unix)]
fn generate_secret_from_path(urandom_path: &Path) -> Result<String, ProcessError> {
    use std::io::Read as _;
    let mut file = fs::File::open(urandom_path)?;
    let mut buf = [0u8; SECRET_BYTES];
    file.read_exact(&mut buf)?;
    Ok(hex::encode(buf))
}

#[cfg(unix)]
fn managed_core_binary(cmdline: &str, dirs: &AppDirs) -> Option<PathBuf> {
    let needle = format!(
        " -d {} -f {}",
        dirs.home_dir.display(),
        dirs.config_yaml.display()
    );
    let (exe, tail) = cmdline.trim().split_once(&needle)?;
    if !tail.is_empty() && !tail.starts_with(char::is_whitespace) {
        return None;
    }
    let path = Path::new(exe.trim());
    (path.file_name()? == "meow").then(|| path.to_path_buf())
}

#[cfg(unix)]
async fn ps_managed_core_binary(ps_bin: &str, pid: u32, dirs: &AppDirs) -> Option<PathBuf> {
    let out = Command::new(ps_bin)
        .args(["-ww", "-p", &format!("{pid}"), "-o", "command="])
        .kill_on_drop(true)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .await
        .ok()?;
    if !out.status.success() {
        return None;
    }
    managed_core_binary(&String::from_utf8_lossy(&out.stdout), dirs)
}

/// Reaps a leftover `meow` process ONLY if recorded in our `meow.pid` AND its OS command line
/// matches executable `meow` with exact `-d <home_dir> -f <config_yaml>` arguments.
pub async fn reap_stale_pid(dirs: &AppDirs) {
    let Ok(raw) = fs::read_to_string(&dirs.pid_file) else {
        return;
    };
    let Ok(pid) = raw.trim().parse::<u32>() else {
        let _ = fs::remove_file(&dirs.pid_file);
        return;
    };
    if pid == 0 || pid == std::process::id() {
        let _ = fs::remove_file(&dirs.pid_file);
        return;
    }

    #[cfg(unix)]
    {
        let ps_bin = if Path::new("/bin/ps").is_file() {
            "/bin/ps"
        } else {
            "ps"
        };
        let kill_bin = if Path::new("/bin/kill").is_file() {
            "/bin/kill"
        } else {
            "kill"
        };
        if ps_managed_core_binary(ps_bin, pid, dirs).await.is_some() {
            info!(pid, "reaping stale meow core belonging to this app home");
            let _ = Command::new(kill_bin)
                .args(["-TERM", &pid.to_string()])
                .kill_on_drop(true)
                .status()
                .await;
            let deadline = tokio::time::Instant::now() + STALE_REAP_GRACE;
            while tokio::time::Instant::now() < deadline {
                if ps_managed_core_binary(ps_bin, pid, dirs).await.is_none() {
                    break;
                }
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                tokio::time::sleep(STALE_REAP_POLL.min(remaining)).await;
            }
            if ps_managed_core_binary(ps_bin, pid, dirs).await.is_some() {
                let _ = Command::new(kill_bin)
                    .args(["-KILL", &pid.to_string()])
                    .kill_on_drop(true)
                    .status()
                    .await;
                let kill_deadline = tokio::time::Instant::now() + STALE_REAP_KILL_WAIT;
                while tokio::time::Instant::now() < kill_deadline {
                    if ps_managed_core_binary(ps_bin, pid, dirs).await.is_none() {
                        break;
                    }
                    let remaining =
                        kill_deadline.saturating_duration_since(tokio::time::Instant::now());
                    tokio::time::sleep(STALE_REAP_POLL.min(remaining)).await;
                }
            }
        }
    }

    if pid_file_matches(&dirs.pid_file, Some(pid)) {
        let _ = fs::remove_file(&dirs.pid_file);
        remove_stale_control_socket(&dirs.control_sock);
    }
}

/// Polls `/version` and verifies the mixed proxy port answers TCP connect within `timeout`.
pub async fn health_check(
    client: &CoreClient,
    mixed_port: u16,
    timeout: Duration,
) -> Result<String, ProcessError> {
    let addr = SocketAddr::from(([127, 0, 0, 1], mixed_port));
    let mut last_err = String::from("timed out waiting for core");
    let check = async {
        let mut retry = Duration::from_millis(10);
        loop {
            match client.version().await {
                Ok(info) => {
                    if tokio::time::timeout(
                        Duration::from_millis(400),
                        tokio::net::TcpStream::connect(addr),
                    )
                    .await
                    .is_ok_and(|res| res.is_ok())
                    {
                        return info.version;
                    }
                    last_err = format!("mixed port {mixed_port} not yet accepting connections");
                }
                Err(e) => {
                    last_err = e.to_string();
                }
            }
            tokio::time::sleep(retry).await;
            retry = (retry * 2).min(Duration::from_millis(100));
        }
    };
    tokio::time::timeout(timeout, check)
        .await
        .map_err(|_| ProcessError::HealthCheck(last_err))
}

#[derive(Debug, Error)]
pub enum CoreExit {
    #[error("{0}")]
    Child(std::process::ExitStatus),
    #[error("原内核进程已退出")]
    Adopted,
}

impl CoreExit {
    #[must_use]
    pub fn code(&self) -> Option<i32> {
        match self {
            Self::Child(status) => status.code(),
            Self::Adopted => None,
        }
    }
}

enum CoreProcess {
    Child(Child),
    #[cfg(target_os = "macos")]
    Adopted(AdoptedProcess),
    Detached,
}

#[cfg(target_os = "macos")]
struct AdoptedProcess {
    pid: rustix::process::Pid,
    started: u64,
}

#[cfg(target_os = "macos")]
impl AdoptedProcess {
    fn start_time(pid: rustix::process::Pid) -> Option<u64> {
        use libproc::pid_rusage::{RUsageInfoV4, pidrusage};
        pidrusage::<RUsageInfoV4>(pid.as_raw_nonzero().get())
            .ok()
            .map(|info| info.ri_proc_start_abstime)
    }

    fn alive(&self) -> Option<bool> {
        Self::start_time(self.pid)
            .map(|started| started == self.started)
            .or_else(|| {
                (rustix::process::test_kill_process(self.pid) == Err(rustix::io::Errno::SRCH))
                    .then_some(false)
            })
    }

    fn signal(&self, signal: rustix::process::Signal) {
        if self.alive() == Some(true) {
            let _ = rustix::process::kill_process(self.pid, signal);
        }
    }

    async fn stop(&self) {
        for (signal, wait) in [
            (rustix::process::Signal::TERM, SHUTDOWN_WAIT),
            (rustix::process::Signal::KILL, STALE_REAP_KILL_WAIT),
        ] {
            self.signal(signal);
            let deadline = tokio::time::Instant::now() + wait;
            while tokio::time::Instant::now() < deadline {
                if self.alive() == Some(false) {
                    return;
                }
                tokio::time::sleep(STALE_REAP_POLL).await;
            }
        }
    }
}

pub struct ManagedCore {
    process: CoreProcess,
    pid: Option<u32>,
    owned_pid: Option<u32>,
    binary: PathBuf,
    pid_file: PathBuf,
    control_sock: PathBuf,
}

impl ManagedCore {
    pub fn recorded_process_exists(pid: u32) -> bool {
        #[cfg(unix)]
        {
            let Some(id) = i32::try_from(pid)
                .ok()
                .and_then(rustix::process::Pid::from_raw)
            else {
                return false;
            };
            pid > 1 && rustix::process::test_kill_process(id) != Err(rustix::io::Errno::SRCH)
        }
        #[cfg(not(unix))]
        false
    }

    /// Relinquish supervision only after the detached app updater has started.
    pub fn detach_for_update(mut self) {
        self.process = CoreProcess::Detached;
    }

    #[cfg(target_os = "macos")]
    pub async fn adopt_for_update(dirs: &AppDirs) -> Option<(Self, CoreClient)> {
        use meowoo_core_client::ControlEndpoint;
        let pid = fs::read_to_string(&dirs.pid_file)
            .ok()?
            .trim()
            .parse::<u32>()
            .ok()?;
        if pid <= 1 || pid == std::process::id() {
            return None;
        }
        let raw = i32::try_from(pid).ok()?;
        let process_pid = rustix::process::Pid::from_raw(raw)?;
        let started = AdoptedProcess::start_time(process_pid)?;
        let process = AdoptedProcess {
            pid: process_pid,
            started,
        };
        // The updater can already have removed the old bundle, making pidpath unavailable.
        let binary = ps_managed_core_binary("/bin/ps", pid, dirs).await?;
        let socket = tokio::net::UnixStream::connect(&dirs.control_sock)
            .await
            .ok()?;
        let peer = socket.peer_cred().ok()?;
        if peer.uid() != rustix::process::geteuid().as_raw() || peer.pid() != Some(raw) {
            return None;
        }
        let secret = read_private_secret(&dirs.secret_file).ok()??;
        let client = CoreClient::new(
            ControlEndpoint::Unix(dirs.control_sock.clone()),
            Some(secret),
        );
        if !pid_file_matches(&dirs.pid_file, Some(pid)) || process.alive() != Some(true) {
            return None;
        }
        Some((
            Self {
                process: CoreProcess::Adopted(process),
                pid: Some(pid),
                owned_pid: Some(pid),
                binary,
                pid_file: dirs.pid_file.clone(),
                control_sock: dirs.control_sock.clone(),
            },
            client,
        ))
    }

    pub fn spawn(binary: &Path, dirs: &AppDirs) -> Result<Self, ProcessError> {
        Self::spawn_with_args(binary, dirs, &["--no-external-plugins"])
    }

    pub fn spawn_with_args(
        binary: &Path,
        dirs: &AppDirs,
        extra_args: &[&str],
    ) -> Result<Self, ProcessError> {
        remove_stale_control_socket(&dirs.control_sock);
        let mut cmd = Command::new(binary);
        cmd.arg("-d")
            .arg(&dirs.home_dir)
            .arg("-f")
            .arg(&dirs.config_yaml)
            .arg("--secret-file")
            .arg(&dirs.secret_file)
            .args(extra_args)
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        #[cfg(unix)]
        cmd.arg("--ext-ctl-unix").arg(&dirs.control_sock);

        let child = cmd.spawn()?;
        let pid = child.id();
        if let Some(p) = pid {
            let _ = atomic_write_public(&dirs.pid_file, p.to_string().as_bytes());
        }
        Ok(Self {
            process: CoreProcess::Child(child),
            pid,
            owned_pid: pid,
            binary: binary.to_path_buf(),
            pid_file: dirs.pid_file.clone(),
            control_sock: dirs.control_sock.clone(),
        })
    }

    #[must_use]
    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    #[must_use]
    pub fn binary(&self) -> &Path {
        &self.binary
    }

    pub fn try_wait(&mut self) -> Result<Option<CoreExit>, ProcessError> {
        let status = match &mut self.process {
            CoreProcess::Child(child) => child.try_wait()?.map(CoreExit::Child),
            #[cfg(target_os = "macos")]
            CoreProcess::Adopted(process) => {
                (process.alive() == Some(false)).then_some(CoreExit::Adopted)
            }
            CoreProcess::Detached => None,
        };
        if status.is_some() {
            self.pid = None;
        }
        Ok(status)
    }

    pub async fn stop_gracefully(&mut self) {
        #[cfg(target_os = "macos")]
        if let CoreProcess::Adopted(process) = &self.process {
            process.stop().await;
        }
        if let CoreProcess::Child(child) = &mut self.process
            && let Some(live_pid) = child.id()
        {
            #[cfg(unix)]
            {
                let kill_bin = if Path::new("/bin/kill").is_file() {
                    "/bin/kill"
                } else {
                    "kill"
                };
                let _ = Command::new(kill_bin)
                    .args(["-TERM", &live_pid.to_string()])
                    .kill_on_drop(true)
                    .status()
                    .await;
            }
            #[cfg(not(unix))]
            {
                let _ = child.start_kill();
            }
            if tokio::time::timeout(SHUTDOWN_WAIT, child.wait())
                .await
                .is_err()
            {
                warn!(
                    pid = live_pid,
                    "core did not exit after SIGTERM; sending SIGKILL"
                );
                let _ = child.kill().await;
                let _ = child.wait().await;
            }
        }
        self.pid = None;
        self.cleanup_owned_control_files();
    }

    fn cleanup_owned_control_files(&self) {
        if pid_file_matches(&self.pid_file, self.owned_pid) {
            let _ = fs::remove_file(&self.pid_file);
            remove_stale_control_socket(&self.control_sock);
        }
    }
}

impl Drop for ManagedCore {
    fn drop(&mut self) {
        match &mut self.process {
            CoreProcess::Child(child) => {
                let _ = child.start_kill();
            }
            #[cfg(target_os = "macos")]
            CoreProcess::Adopted(process) => {
                if self.pid.is_some() {
                    process.signal(rustix::process::Signal::KILL);
                }
            }
            CoreProcess::Detached => return,
        }
        self.pid = None;
        self.cleanup_owned_control_files();
    }
}

fn pid_file_matches(pid_file: &Path, expected_pid: Option<u32>) -> bool {
    let Some(expected) = expected_pid else {
        return false;
    };
    fs::read_to_string(pid_file)
        .ok()
        .and_then(|raw| raw.trim().parse::<u32>().ok())
        .is_some_and(|recorded| recorded == expected)
}

fn remove_stale_control_socket(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt as _;
        if let Ok(meta) = fs::symlink_metadata(path)
            && meta.file_type().is_socket()
        {
            let _ = fs::remove_file(path);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use meowoo_core_client::ControlEndpoint;

    #[tokio::test]
    async fn unresponsive_version_request_respects_total_health_budget() -> std::io::Result<()> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let client = CoreClient::new(ControlEndpoint::Tcp(addr), None);
        let check = health_check(&client, addr.port(), Duration::from_millis(80));
        assert!(matches!(
            tokio::time::timeout(Duration::from_millis(500), check).await,
            Ok(Err(ProcessError::HealthCheck(_)))
        ));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn secret_file_reuses_private_tokens_and_rotates_exposed_ones() {
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = tempfile::tempdir().unwrap();
        let dirs = AppDirs::from_root(tmp.path().into());
        let first = ensure_secret_file(&dirs).unwrap();
        assert!(ensure_secret_file(&dirs).unwrap() == first);
        fs::set_permissions(&dirs.secret_file, fs::Permissions::from_mode(0o644)).unwrap();
        let rotated = ensure_secret_file(&dirs).unwrap();
        assert!(rotated != first);
        assert_eq!(rotated.len(), 64);
        assert!(fs::read_to_string(&dirs.secret_file).unwrap() == rotated);
        assert_eq!(
            fs::metadata(&dirs.secret_file)
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o600
        );
        assert!(ensure_secret_file(&dirs).unwrap() == rotated);
        for invalid in [vec![], vec![b'x'; 64], vec![b'a'; 65]] {
            fs::write(&dirs.secret_file, &invalid).unwrap();
            let token = ensure_secret_file(&dirs).unwrap();
            assert_eq!(token.len(), 64);
            assert!(token.bytes().all(|b| b.is_ascii_hexdigit()));
            assert!(token.as_bytes() != invalid);
        }
    }

    #[cfg(unix)]
    #[test]
    fn secret_file_rejects_links_and_non_regular_files() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let dirs = AppDirs::from_root(tmp.path().into());
        let other = tmp.path().join("other");
        let original = ensure_secret_file(&dirs).unwrap();
        fs::rename(&dirs.secret_file, &other).unwrap();
        symlink(&other, &dirs.secret_file).unwrap();
        assert!(ensure_secret_file(&dirs).is_err());
        fs::remove_file(&dirs.secret_file).unwrap();
        fs::hard_link(&other, &dirs.secret_file).unwrap();
        assert!(ensure_secret_file(&dirs).is_err());
        assert!(fs::read_to_string(&other).unwrap() == original);
        fs::remove_file(&dirs.secret_file).unwrap();
        fs::create_dir(&dirs.secret_file).unwrap();
        assert!(ensure_secret_file(&dirs).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn generate_secret_fails_closed_when_entropy_source_is_unavailable() {
        let err = generate_secret_from_path(Path::new("/nonexistent/meowoo-urandom"))
            .expect_err("missing entropy device must fail closed");
        assert!(matches!(err, ProcessError::Io(_)));

        let secret = generate_secret().expect("system /dev/urandom must succeed");
        assert_eq!(secret.len(), 64);
        assert!(secret.bytes().all(|b| b.is_ascii_hexdigit()));
    }

    #[cfg(unix)]
    #[test]
    fn cmdline_matcher_requires_meow_executable_and_exact_home_and_config_flags() {
        let dirs = AppDirs::from_root(PathBuf::from("/tmp/Library/Application Support/Meowoo"));
        let exact = "/opt/homebrew/bin/meow -d /tmp/Library/Application Support/Meowoo/home -f /tmp/Library/Application Support/Meowoo/config.yaml --secret-file /tmp/s";
        assert!(managed_core_binary(exact, &dirs).is_some());

        let wrong_exe = "/usr/bin/tail -d /tmp/Library/Application Support/Meowoo/home -f /tmp/Library/Application Support/Meowoo/config.yaml";
        assert!(managed_core_binary(wrong_exe, &dirs).is_none());

        let prefix_config = "/opt/homebrew/bin/meow -d /tmp/Library/Application Support/Meowoo/home -f /tmp/Library/Application Support/Meowoo/config.yaml.bak";
        assert!(managed_core_binary(prefix_config, &dirs).is_none());

        let substring_only = "/usr/bin/less /tmp/Library/Application Support/Meowoo/home/log.txt";
        assert!(managed_core_binary(substring_only, &dirs).is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn validate_version_and_config_enforce_timeouts_and_kill_hanging_children() {
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = tempfile::tempdir().expect("tempdir");
        let hang = tmp.path().join("hang-meow");
        fs::write(&hang, "#!/bin/sh\nexec /bin/sleep 30\n").expect("write script");
        fs::set_permissions(&hang, fs::Permissions::from_mode(0o755)).expect("chmod");

        let ver_err = validate_version_with_timeout(&hang, Duration::from_millis(120))
            .await
            .expect_err("hanging -v must time out");
        assert!(
            matches!(ver_err, ProcessError::VersionCheck(ref m) if m.contains("timed out")),
            "got {ver_err:?}"
        );

        let cfg = tmp.path().join("config.yaml");
        fs::write(&cfg, "proxies: []\n").expect("write cfg");
        let cfg_err =
            validate_config_with_timeout(&hang, tmp.path(), &cfg, Duration::from_millis(120))
                .await
                .expect_err("hanging -t must time out");
        assert!(
            matches!(cfg_err, ProcessError::ConfigCheck(ref m) if m.contains("timed out")),
            "got {cfg_err:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn managed_core_clears_pid_after_reap_and_drop_does_not_clobber_newer_pid_file() {
        use std::os::unix::fs::PermissionsExt as _;
        use std::os::unix::net::UnixListener;

        let tmp = tempfile::tempdir().expect("tempdir");
        let dirs = AppDirs::from_root(tmp.path().to_path_buf());
        dirs.ensure_layout().expect("layout");

        let fast_script = tmp.path().join("meow");
        fs::write(&fast_script, "#!/bin/sh\nexit 0\n").expect("write script");
        fs::set_permissions(&fast_script, fs::Permissions::from_mode(0o755)).expect("chmod");

        let mut old_core = ManagedCore::spawn(&fast_script, &dirs).expect("spawn old core");
        let old_pid = old_core.pid().expect("old pid");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            if old_core.try_wait().expect("try_wait").is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(old_core.pid(), None, "reaped core must clear live pid");

        let newer_pid = old_pid.saturating_add(999);
        atomic_write_public(&dirs.pid_file, newer_pid.to_string().as_bytes()).expect("write newer");
        let _newer_sock = UnixListener::bind(&dirs.control_sock).expect("bind newer sock");

        old_core.stop_gracefully().await;
        drop(old_core);

        assert_eq!(
            fs::read_to_string(&dirs.pid_file).unwrap().trim(),
            newer_pid.to_string(),
            "old ManagedCore drop/stop must never delete newer instance's pid_file"
        );
        assert!(
            dirs.control_sock.exists(),
            "old ManagedCore drop/stop must never delete newer instance's control_sock"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn validate_version_accepts_semver_build_metadata_and_rejects_malformed_plus() {
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = tempfile::tempdir().expect("tempdir");
        let write_fake_core = |name: &str, out: &str| {
            let path = tmp.path().join(name);
            fs::write(&path, format!("#!/bin/sh\necho '{out}'\n")).expect("write script");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod");
            path
        };

        let alpha = write_fake_core("meow-alpha", "Meow Meta 0.31.2-alpha+e82adf4 darwin arm64");
        let parsed_alpha = validate_version(&alpha).await.expect("parse alpha +build");
        assert_eq!(parsed_alpha.to_string(), "0.31.2-alpha+e82adf4");
        assert_eq!(parsed_alpha.build.as_deref(), Some("e82adf4"));

        let stable = write_fake_core("meow-stable", "Meow Meta 0.31.2+e82adf4");
        let parsed_stable = validate_version(&stable)
            .await
            .expect("parse stable +build");
        assert_eq!(parsed_stable.to_string(), "0.31.2+e82adf4");
        assert_eq!(parsed_stable.pre, None);

        let bad = write_fake_core("meow-bad", "Meow Meta 0.31.2+bad_char");
        assert!(matches!(
            validate_version(&bad).await,
            Err(ProcessError::VersionCheck(_))
        ));
    }
}
