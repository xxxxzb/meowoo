//! Core process supervision: stale PID verification, `-v` / `-t` validation, spawn, health check,
//! and graceful SIGTERM -> SIGKILL teardown.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use meowoo_core_client::CoreClient;
use meowoo_model::CoreVersion;
#[cfg(unix)]
use rustix::process::{Pid, Signal, kill_process, test_kill_process};
use thiserror::Error;
use tokio::net::TcpStream;
use tokio::process::{Child, Command};
#[cfg(unix)]
use tokio::time::Instant;
use tokio::time::{sleep, timeout};
use tracing::warn;

use crate::paths::{AppDirs, atomic_write_private, atomic_write_public};
#[cfg(unix)]
use crate::paths::{CoreFile, if_present, read_prefix};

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
    Io(#[from] io::Error),
    #[error("core version check failed: {0}")]
    VersionCheck(String),
    #[error("core config check (-t) failed: {0}")]
    ConfigCheck(String),
    #[error("health check failed: {0}")]
    HealthCheck(String),
}

type ProcessResult<T = ()> = Result<T, ProcessError>;

/// Runs `meow -v` with an explicit timeout and parses `Meow Meta <semver>`.
pub async fn validate_version(binary: &Path) -> ProcessResult<CoreVersion> {
    let bytes = run_check(binary, None, VERSION_CHECK_TIMEOUT).await?;
    let stdout = String::from_utf8_lossy(&bytes);
    CoreVersion::parse_cli_output(&stdout).ok_or_else(|| {
        ProcessError::VersionCheck(format!("unrecognized output: {}", stdout.trim()))
    })
}

/// Runs `meow -t --no-external-plugins -d <home> -f <config>` with an explicit timeout to verify
/// a configuration before applying or upgrading.
pub async fn validate_config(binary: &Path, home: &Path, config: &Path) -> ProcessResult {
    run_check(binary, Some((home, config)), CONFIG_CHECK_TIMEOUT)
        .await
        .map(drop)
}

fn config_args<'a>(cmd: &'a mut Command, home: &Path, config: &Path) -> &'a mut Command {
    cmd.arg("-d").arg(home).arg("-f").arg(config)
}

async fn run_check(
    binary: &Path,
    config: Option<(&Path, &Path)>,
    budget: Duration,
) -> ProcessResult<Vec<u8>> {
    let mut cmd = Command::new(binary);
    let (name, error): (_, fn(String) -> ProcessError) = match config {
        Some((home, path)) => {
            cmd.args(["-t", "--no-external-plugins"]);
            config_args(&mut cmd, home, path);
            ("config check (-t)", ProcessError::ConfigCheck)
        }
        None => {
            cmd.arg("-v");
            ("version check", ProcessError::VersionCheck)
        }
    };
    let out = timeout(budget, cmd.kill_on_drop(true).output())
        .await
        .map_err(|_| error(format!("core {name} timed out after {budget:?}")))??;
    if out.status.success() {
        return Ok(out.stdout);
    }
    let mut message = String::from_utf8_lossy(&out.stderr);
    if config.is_some() && message.trim().is_empty() {
        message = String::from_utf8_lossy(&out.stdout);
    }
    Err(error(message.trim().to_owned()))
}

/// Ensures a `0600` secret file exists and returns its secret token.
///
/// # Errors
/// Rejects links, non-regular files, foreign owners and I/O failures.
pub fn ensure_secret_file(dirs: &AppDirs) -> ProcessResult<String> {
    #[cfg(unix)]
    if let Some(secret) = read_private_secret(&dirs.secret_file)? {
        return Ok(secret);
    }
    let secret = generate_secret()?;
    atomic_write_private(&dirs.secret_file, secret.as_bytes())?;
    Ok(secret)
}

#[cfg(unix)]
fn read_private_secret(path: &Path) -> io::Result<Option<String>> {
    use std::os::unix::fs::MetadataExt as _;
    let Some((file, meta)) = if_present(CoreFile::Secret.open(path))? else {
        return Ok(None);
    };
    if meta.mode() & 0o7777 != 0o600 {
        return Ok(None);
    }
    let bytes = read_prefix(file, (SECRET_BYTES * 2 + 1) as u64)?;
    Ok(String::from_utf8(bytes)
        .ok()
        .filter(|s| s.len() == SECRET_BYTES * 2 && s.bytes().all(|b| b.is_ascii_hexdigit())))
}

fn generate_secret() -> ProcessResult<String> {
    #[cfg(unix)]
    return generate_secret_from_path(Path::new("/dev/urandom"));
    #[cfg(not(unix))]
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "OS CSPRNG secret generation is unsupported on this platform",
    )
    .into())
}

#[cfg(unix)]
fn generate_secret_from_path(urandom_path: &Path) -> ProcessResult<String> {
    use std::io::Read as _;
    let mut buf = [0u8; SECRET_BYTES];
    fs::File::open(urandom_path)?.read_exact(&mut buf)?;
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
async fn ps_managed_core_binary(ps_bin: &Path, pid: u32, dirs: &AppDirs) -> Option<PathBuf> {
    let out = Command::new(ps_bin)
        .args(["-ww", "-p", &pid.to_string(), "-o", "command="])
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .ok()?;
    out.status.success().then_some(())?;
    managed_core_binary(&String::from_utf8_lossy(&out.stdout), dirs)
}

/// Reaps a leftover `meow` process ONLY if recorded in our `meow.pid` AND its OS command line
/// matches executable `meow` with exact `-d <home_dir> -f <config_yaml>` arguments.
pub async fn reap_stale_pid(dirs: &AppDirs) {
    let Ok(recorded) = recorded_pid(&dirs.pid_file) else {
        return;
    };
    let Some(pid) = recorded else {
        let _ = fs::remove_file(&dirs.pid_file);
        return;
    };

    #[cfg(unix)]
    if let Some(id) = process_id(pid) {
        let ps = Path::new("/bin/ps");
        let ps_bin = if ps.is_file() { ps } else { Path::new("ps") };
        let matches = || async { ps_managed_core_binary(ps_bin, pid, dirs).await.is_some() };
        for (signal, wait) in shutdown_steps(STALE_REAP_GRACE) {
            if !matches().await {
                break;
            }
            if signal == Signal::TERM {
                tracing::info!(pid, "reaping stale meow core belonging to this app home");
            }
            let _ = kill_process(id, signal);
            wait_for_exit(wait, matches).await;
        }
    }
    cleanup_control_files(&dirs.pid_file, Some(pid), &dirs.control_sock);
}

#[cfg(unix)]
fn shutdown_steps(grace: Duration) -> [(Signal, Duration); 2] {
    [(Signal::TERM, grace), (Signal::KILL, STALE_REAP_KILL_WAIT)]
}

#[cfg(unix)]
async fn wait_for_exit<F: Future<Output = bool>>(
    wait: Duration,
    still_running: impl Fn() -> F,
) -> bool {
    let deadline = Instant::now() + wait;
    while Instant::now() < deadline {
        if !still_running().await {
            return true;
        }
        sleep(STALE_REAP_POLL.min(deadline.saturating_duration_since(Instant::now()))).await;
    }
    false
}

#[cfg(unix)]
fn process_id(pid: u32) -> Option<Pid> {
    Pid::from_raw(i32::try_from(pid).ok()?).filter(|_| pid > 1)
}

#[cfg(unix)]
fn process_exists(pid: Pid) -> bool {
    test_kill_process(pid) != Err(rustix::io::Errno::SRCH)
}

/// Polls `/version` and verifies the mixed proxy port answers TCP connect within `timeout`.
pub async fn health_check(
    client: &CoreClient,
    mixed_port: u16,
    budget: Duration,
) -> ProcessResult<String> {
    let addr = (std::net::Ipv4Addr::LOCALHOST, mixed_port);
    let accepting = async || {
        let connect = timeout(Duration::from_millis(400), TcpStream::connect(addr));
        matches!(connect.await, Ok(Ok(_)))
    };
    let mut last_err = String::from("timed out waiting for core");
    let check = async {
        let mut retry = Duration::from_millis(10);
        loop {
            last_err = match client.version().await {
                Ok(info) if accepting().await => return info.version,
                Ok(_) => format!("mixed port {mixed_port} not yet accepting connections"),
                Err(e) => e.to_string(),
            };
            sleep(retry).await;
            retry = (retry * 2).min(Duration::from_millis(100));
        }
    };
    timeout(budget, check)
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
    pid: Pid,
    started: u64,
}

#[cfg(target_os = "macos")]
impl AdoptedProcess {
    fn start_time(pid: Pid) -> Option<u64> {
        use libproc::pid_rusage::{RUsageInfoV4, pidrusage};
        pidrusage::<RUsageInfoV4>(pid.as_raw_nonzero().get())
            .ok()
            .map(|info| info.ri_proc_start_abstime)
    }

    fn alive(&self) -> Option<bool> {
        Self::start_time(self.pid)
            .map(|started| started == self.started)
            .or_else(|| (!process_exists(self.pid)).then_some(false))
    }

    fn signal(&self, signal: Signal) {
        if self.alive() == Some(true) {
            let _ = kill_process(self.pid, signal);
        }
    }

    async fn stop(&self) {
        for (signal, wait) in shutdown_steps(SHUTDOWN_WAIT) {
            self.signal(signal);
            if wait_for_exit(wait, || std::future::ready(self.alive() != Some(false))).await {
                return;
            }
        }
    }
}

pub struct ManagedCore {
    process: CoreProcess,
    owned_pid: Option<u32>,
    exited: bool,
    binary: PathBuf,
    pid_file: PathBuf,
    control_sock: PathBuf,
}

impl ManagedCore {
    fn supervise(process: CoreProcess, binary: PathBuf, dirs: &AppDirs) -> Self {
        let owned_pid = match &process {
            CoreProcess::Child(child) => child.id().inspect(|pid| {
                let _ = atomic_write_public(&dirs.pid_file, pid.to_string().as_bytes());
            }),
            #[cfg(target_os = "macos")]
            CoreProcess::Adopted(process) => Some(process.pid.as_raw_nonzero().get() as u32),
            CoreProcess::Detached => None,
        };
        Self {
            process,
            owned_pid,
            exited: false,
            binary,
            pid_file: dirs.pid_file.clone(),
            control_sock: dirs.control_sock.clone(),
        }
    }

    pub fn recorded_process_exists(pid: u32) -> bool {
        #[cfg(unix)]
        {
            process_id(pid).is_some_and(process_exists)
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
        let pid = recorded_pid(&dirs.pid_file).ok()??;
        let id = process_id(pid)?;
        let process = AdoptedProcess {
            pid: id,
            started: AdoptedProcess::start_time(id)?,
        };
        // The updater can already have removed the old bundle, making pidpath unavailable.
        let binary = ps_managed_core_binary(Path::new("/bin/ps"), pid, dirs).await?;
        let socket = tokio::net::UnixStream::connect(&dirs.control_sock)
            .await
            .ok()?;
        let peer = socket.peer_cred().ok()?;
        let own = rustix::process::geteuid().as_raw();
        if peer.uid() != own || peer.pid() != Some(id.as_raw_nonzero().get()) {
            return None;
        }
        let secret = read_private_secret(&dirs.secret_file).ok()??;
        let endpoint = ControlEndpoint::Unix(dirs.control_sock.clone());
        if !pid_file_matches(&dirs.pid_file, Some(pid)) || process.alive() != Some(true) {
            return None;
        }
        Some((
            Self::supervise(CoreProcess::Adopted(process), binary, dirs),
            CoreClient::new(endpoint, Some(secret)),
        ))
    }

    pub fn spawn(binary: &Path, dirs: &AppDirs) -> ProcessResult<Self> {
        Self::spawn_with_args(binary, dirs, &["--no-external-plugins"])
    }

    pub fn spawn_with_args(
        binary: &Path,
        dirs: &AppDirs,
        extra_args: &[&str],
    ) -> ProcessResult<Self> {
        remove_stale_control_socket(&dirs.control_sock);
        let mut cmd = Command::new(binary);
        config_args(&mut cmd, &dirs.home_dir, &dirs.config_yaml)
            .arg("--secret-file")
            .arg(&dirs.secret_file)
            .args(extra_args)
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        #[cfg(unix)]
        cmd.arg("--ext-ctl-unix").arg(&dirs.control_sock);

        let process = CoreProcess::Child(cmd.spawn()?);
        Ok(Self::supervise(process, binary.to_owned(), dirs))
    }

    #[must_use]
    pub fn pid(&self) -> Option<u32> {
        self.owned_pid.filter(|_| !self.exited)
    }

    #[must_use]
    pub fn binary(&self) -> &Path {
        &self.binary
    }

    pub fn try_wait(&mut self) -> ProcessResult<Option<CoreExit>> {
        let status = match &mut self.process {
            CoreProcess::Child(child) => child.try_wait()?.map(CoreExit::Child),
            #[cfg(target_os = "macos")]
            CoreProcess::Adopted(process) => {
                (process.alive() == Some(false)).then_some(CoreExit::Adopted)
            }
            CoreProcess::Detached => None,
        };
        self.exited |= status.is_some();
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
            if let Some(id) = process_id(live_pid) {
                let _ = kill_process(id, Signal::TERM);
            }
            #[cfg(not(unix))]
            let _ = child.start_kill();
            if timeout(SHUTDOWN_WAIT, child.wait()).await.is_err() {
                warn!(
                    pid = live_pid,
                    "core did not exit after SIGTERM; sending SIGKILL"
                );
                let _ = child.kill().await;
                let _ = child.wait().await;
            }
        }
        self.exited = true;
        cleanup_control_files(&self.pid_file, self.owned_pid, &self.control_sock);
    }
}

fn cleanup_control_files(pid_file: &Path, pid: Option<u32>, socket: &Path) {
    if pid_file_matches(pid_file, pid) {
        let _ = fs::remove_file(pid_file);
        remove_stale_control_socket(socket);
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
                if !self.exited {
                    process.signal(Signal::KILL);
                }
            }
            CoreProcess::Detached => return,
        }
        cleanup_control_files(&self.pid_file, self.owned_pid, &self.control_sock);
    }
}

fn pid_file_matches(pid_file: &Path, expected_pid: Option<u32>) -> bool {
    expected_pid.is_some() && recorded_pid(pid_file).ok().flatten() == expected_pid
}

fn recorded_pid(path: &Path) -> io::Result<Option<u32>> {
    let pid = fs::read_to_string(path)?.trim().parse().ok();
    Ok(pid.filter(|&p| p != 0 && p != std::process::id()))
}

fn remove_stale_control_socket(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt as _;
        if !fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_socket()) {
            return;
        }
    }
    let _ = fs::remove_file(path);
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

        let ver_err = run_check(&hang, None, Duration::from_millis(120))
            .await
            .expect_err("hanging -v must time out");
        assert!(
            matches!(ver_err, ProcessError::VersionCheck(ref m) if m.contains("timed out")),
            "got {ver_err:?}"
        );

        let cfg = tmp.path().join("config.yaml");
        fs::write(&cfg, "proxies: []\n").expect("write cfg");
        let cfg_err = run_check(&hang, Some((tmp.path(), &cfg)), Duration::from_millis(120))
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

    #[cfg(unix)]
    #[tokio::test]
    async fn validation_preserves_arguments_and_error_streams() {
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = tempfile::tempdir().unwrap();
        let binary = tmp.path().join("check");
        fs::write(
            &binary,
            r#"#!/bin/sh
if [ "$1" = "-v" ]; then
    echo ignored
    echo version-error >&2
else
    echo "$@"
    echo " " >&2
fi
exit 1
"#,
        )
        .unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(matches!(validate_version(&binary).await,
            Err(ProcessError::VersionCheck(msg)) if msg == "version-error"));
        assert!(
            matches!(validate_config(&binary, Path::new("home"), Path::new("config.yaml")).await,
            Err(ProcessError::ConfigCheck(msg)) if msg == "-t --no-external-plugins -d home -f config.yaml")
        );
    }

    #[cfg(unix)]
    #[test]
    fn supervisor_shutdown_can_run_on_a_multithreaded_executor() {
        fn assert_send(_: impl Send) {}
        fn check(core: &mut ManagedCore, dirs: &AppDirs) {
            assert_send(core.stop_gracefully());
            assert_send(reap_stale_pid(dirs));
        }
        let _ = check;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_rechecks_identity_with_bounded_wait_and_rejects_special_pids() {
        for pid in [0, 1, u32::MAX] {
            assert!(process_id(pid).is_none());
        }
        let grace = Duration::from_millis(150);
        assert_eq!(
            shutdown_steps(grace),
            [(Signal::TERM, grace), (Signal::KILL, STALE_REAP_KILL_WAIT)]
        );
        let running = std::cell::Cell::new(true);
        assert!(
            wait_for_exit(Duration::from_secs(2), || std::future::ready(
                running.replace(false)
            ))
            .await
        );
        assert!(!wait_for_exit(Duration::from_millis(1), || std::future::ready(true)).await);
    }
    #[cfg(unix)]
    #[test]
    fn secret_and_store_keep_distinct_trust_and_rotation_rules() {
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("test-file");
        let token = "AB".repeat(SECRET_BYTES);
        atomic_write_private(&file, token.as_bytes()).unwrap();
        assert_eq!(read_private_secret(&file).unwrap().as_ref(), Some(&token));
        fs::hard_link(&file, tmp.path().join("backup")).unwrap();
        assert!(crate::store::compute_plain_file_sha256(&file).is_ok());
        assert_eq!(
            read_private_secret(&file).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        fs::remove_file(tmp.path().join("backup")).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o620)).unwrap();
        assert!(read_private_secret(&file).unwrap().is_none());
        assert!(matches!(crate::store::compute_plain_file_sha256(&file),
            Err(crate::StoreError::Io(e)) if e.kind() == io::ErrorKind::PermissionDenied));
    }

    #[tokio::test]
    async fn invalid_pid_records_never_authorize_socket_cleanup() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = AppDirs::from_root(tmp.path().to_owned());
        dirs.ensure_layout().unwrap();
        fs::write(&dirs.control_sock, b"untouched").unwrap();
        for raw in ["0", "", "bad", &std::process::id().to_string()] {
            fs::write(&dirs.pid_file, raw).unwrap();
            assert_eq!(recorded_pid(&dirs.pid_file).unwrap(), None);
            reap_stale_pid(&dirs).await;
            assert!(!dirs.pid_file.exists());
            assert_eq!(fs::read(&dirs.control_sock).unwrap(), b"untouched");
        }
    }
}
