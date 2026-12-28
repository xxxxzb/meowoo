//! Privileged helper daemon (`meowoo-helper`) for macOS TUN mode.
//!
//! Security boundary:
//! - Only accepts Unix socket connections whose peer UID matches `--allow-uid` or `root` (UID 0).
//! - Exclusively owns its root-only internal runtime storage (`<root>/priv/ctl.sock`,
//!   `<root>/priv/secret`, `<root>/home`, `<root>/cores`, `<root>/logs` — all `0700`/`0600`
//!   root-owned) and NEVER exposes `meow`'s raw control socket or bearer secret to callers.
//! - Exposes ONLY a peer-UID-authenticated, strict allowlisting HTTP/1.1 + WebSocket reverse proxy
//!   at `<root>/run/api.sock` that hard-rejects (`403 Forbidden`) `PUT /configs`, disallowed
//!   `PATCH /configs` keys, `/api/subscriptions`, `/listeners`, and `/ui`.
//! - Rejects `InstallCoreArchive` fail-closed (never executes unverified caller-submitted archives
//!   as `root`), and rejects symlink `--core` binaries.
//! - Enforces a strict top-level YAML allowlist matching `meowoo-core-manager::build_runtime_config`
//!   (blocking `geodata`, `geox-url`, `listeners`, `external-*`, `secret`, `subscriptions`, `tls`,
//!   etc.), restricts `allow-lan` to `ALLOWED_LAN_SOURCES`, forbids privileged ports (`< 1024`),
//!   non-loopback `bind-address` when `allow-lan` is false, non-loopback/privileged `dns.listen`,
//!   `dns.nftset`, external SIP003 proxy plugins, and escaping provider names/paths.
//! - Never modifies macOS system DNS directly (`meow-rs` owns `DnsGuard` in `meow-listener/src/tun/dns.rs`);
//!   always sends `SIGTERM` and waits for graceful core exit on stop, restart, or daemon shutdown so
//!   `meow` cleanly restores routes and DNS.

mod api_proxy;

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use api_proxy::InternalApiTarget;
use meowoo_core_client::{ControlEndpoint, CoreClient};
use meowoo_core_manager::CoreStore;
use meowoo_core_manager::paths::{AppDirs, atomic_write_private};
use meowoo_core_manager::process::{ManagedCore, ensure_secret_file, health_check};
use meowoo_helper_proto::{
    HelperRequest, HelperResponse, HelperStatus, PROTOCOL_VERSION, ProtoError, decode_request,
    encode_response, verify_and_canonicalize_privileged_config,
};
use meowoo_model::{CompatibilityStatus, CoreVersion};
use meowoo_platform::helper::client::read_request_line;
use meowoo_platform::helper::{DEFAULT_HELPER_ROOT_DIR, DEFAULT_HELPER_SOCKET_PATH};
use tokio::io::{AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::process::Command as AsyncCommand;
use tokio::sync::{RwLock, Semaphore, mpsc, oneshot};
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

const MAX_CONCURRENT_CONTROL_CONNS: usize = 32;
const CONTROL_SOCKET_WAIT_TIMEOUT: Duration = Duration::from_secs(20);
const HEALTH_CHECK_TIMEOUT: Duration = Duration::from_secs(10);
const VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const CONFIG_VALIDATE_TIMEOUT: Duration = Duration::from_secs(15);
const CONTROL_READ_TIMEOUT: Duration = Duration::from_secs(15);
const CONTROL_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(75);
const ORPHAN_STOP_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(7);
#[cfg(target_os = "macos")]
const PEER_CODESIGN_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct CliOptions {
    socket_path: PathBuf,
    root_dir: PathBuf,
    bundled_core: Option<PathBuf>,
    allow_uid: Option<u32>,
    show_version: bool,
    wait_ready: bool,
}

impl CliOptions {
    fn parse(args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> Result<Self, String> {
        let mut iter = args.into_iter();
        let mut opts = Self {
            socket_path: DEFAULT_HELPER_SOCKET_PATH.into(),
            root_dir: DEFAULT_HELPER_ROOT_DIR.into(),
            ..Self::default()
        };
        while let Some(raw) = iter.next() {
            let arg = raw.as_ref().to_string_lossy();
            let mut value = |kind: &str| {
                iter.next()
                    .ok_or_else(|| format!("{arg} requires a {kind}"))
            };
            let mut path = |kind| value(kind).map(|v| PathBuf::from(v.as_ref()));
            match arg.as_ref() {
                "--socket" => opts.socket_path = path("path argument")?,
                "--root" => opts.root_dir = path("directory argument")?,
                "--core" => opts.bundled_core = Some(path("binary path argument")?),
                "--allow-uid" => {
                    let val = value("numeric UID")?;
                    let s = val.as_ref().to_string_lossy();
                    let uid = s
                        .trim()
                        .parse::<u32>()
                        .map_err(|_| format!("invalid --allow-uid '{s}'"))?;
                    opts.allow_uid = Some(uid);
                }
                "-V" | "--version" => opts.show_version = true,
                "--wait-ready" => opts.wait_ready = true,
                other => return Err(format!("unknown argument: {other}")),
            }
        }
        Ok(opts)
    }
}

struct RunningCore {
    child: ManagedCore,
    mixed_port: Option<u16>,
    tun_enabled: bool,
}

pub struct HelperDaemon {
    dirs: AppDirs,
    internal_dir: PathBuf,
    run_dir: PathBuf,
    api_socket_path: PathBuf,
    api_target: api_proxy::SharedApiTarget,
    store: CoreStore,
    bundled_core: Option<PathBuf>,
    core: Option<RunningCore>,
    core_version: Option<String>,
    restart_count: u64,
}

// Keep the backup until the next installation so a lost IPC reply can be retried after a crash.
fn restore_backup_link(backup: &Path, dest: &Path) -> io::Result<()> {
    let stage = backup.with_added_extension("restoring");
    if let Err(err) = fs::remove_file(&stage)
        && err.kind() != io::ErrorKind::NotFound
    {
        return Err(err);
    }
    fs::hard_link(backup, &stage)?;
    let result = fs::rename(&stage, dest);
    let _ = fs::remove_file(stage);
    result
}

fn trusted_core_file(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let owner = rustix::process::geteuid().as_raw();
    let trusted = |m: &fs::Metadata| m.uid() == owner && m.mode() & 0o022 == 0;
    path.is_absolute()
        && path
            .parent()
            .and_then(|dir| fs::symlink_metadata(dir).ok())
            .is_some_and(|m| m.is_dir() && trusted(&m))
        && fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && trusted(&m))
}

impl HelperDaemon {
    #[must_use]
    pub fn new(root: PathBuf, bundled_core: Option<PathBuf>) -> Self {
        let mut dirs = AppDirs::from_root(root);
        let internal_dir = dirs.root.join("priv");
        let run_dir = dirs.root.join("run");
        let api_socket_path = run_dir.join("api.sock");
        // Raw `meow` control socket and bearer secret live strictly inside root-only `priv/`
        // (short names keep canonicalized Unix `sun_path` well under macOS's 104-byte limit).
        // `meow.pid` lives inside root-only `home/` (protected because providers are confined to `home/providers/`).
        dirs.control_sock = internal_dir.join("ctl.sock");
        dirs.secret_file = internal_dir.join("secret");
        dirs.pid_file = dirs.home_dir.join("meow.pid");
        let store = CoreStore::new(dirs.clone(), None);
        Self {
            dirs,
            internal_dir,
            run_dir,
            api_socket_path,
            api_target: Arc::new(RwLock::new(None)),
            store,
            bundled_core,
            core: None,
            core_version: None,
            restart_count: 0,
        }
    }

    async fn refresh_running_state(&mut self) -> bool {
        if let Some(core) = &mut self.core
            && !matches!(core.child.try_wait(), Ok(None))
        {
            self.core = None;
            *self.api_target.write().await = None;
            remove_stale_socket_if_socket(&self.dirs.control_sock);
        }
        self.core.is_some()
    }

    #[must_use]
    pub async fn status(&mut self) -> HelperStatus {
        let running = self.refresh_running_state().await;
        HelperStatus {
            protocol_version: PROTOCOL_VERSION,
            core_running: running,
            core_version: self.core_version.clone(),
            core_pid: self.core.as_ref().and_then(|core| core.child.pid()),
            tun_enabled: self.core.as_ref().is_some_and(|core| core.tun_enabled),
            restart_count: self.restart_count,
            gave_up: false,
            control_socket_path: Some(self.api_socket_path.to_string_lossy().into_owned()),
        }
    }

    pub async fn stop_core(&mut self) {
        *self.api_target.write().await = None;
        if let Some(mut core) = self.core.take() {
            core.child.stop_gracefully().await;
        }
    }

    /// Gracefully reaps any stale orphan `meow` process recorded in `<root>/home/meow.pid`
    /// (or legacy `<root>/meow.pid`) before serving requests, verifying process identity first.
    pub async fn reap_orphan_core_on_startup(&mut self) {
        for pid_path in [&self.dirs.pid_file, &self.dirs.root.join("meow.pid")] {
            reap_verified_orphan_pid_file(pid_path, &self.dirs.home_dir).await;
        }
        remove_stale_socket_if_socket(&self.dirs.control_sock);
    }

    async fn supervise(
        &mut self,
        mut queue: mpsc::Receiver<ControlCall>,
        cancel: &CancellationToken,
    ) {
        while let Some(Some((request, reply))) = cancel.run_until_cancelled(queue.recv()).await {
            if cancel.is_cancelled() {
                break;
            }
            let _ = reply.send(self.handle(request, cancel).await);
        }
    }

    pub async fn handle(
        &mut self,
        request: HelperRequest,
        cancel: &CancellationToken,
    ) -> HelperResponse {
        match request {
            HelperRequest::Ping | HelperRequest::Status => {}
            HelperRequest::InstallCoreArchive {
                version,
                archive_path,
                ..
            } => return Self::install_archive(&version, Path::new(&archive_path)),
            HelperRequest::ApplyCore {
                config_yaml,
                tun_enabled,
            } => {
                if let Err(response) = self.apply_core(&config_yaml, tun_enabled, cancel).await {
                    return response;
                }
            }
            HelperRequest::RollbackCore => {
                if let Err(e) = self.restore_previous_core() {
                    return err("rollback_failed", e);
                }
                self.stop_core().await;
                self.core_version = self
                    .store
                    .read_pointer()
                    .unwrap_or_default()
                    .map(|ptr| ptr.version);
            }
            HelperRequest::StopCore => self.stop_core().await,
        }
        HelperResponse::Ok {
            status: self.status().await,
        }
    }

    fn restore_previous_core(&self) -> Result<(), String> {
        let dir = self.dirs.root.join("bundled");
        let target = dir.join("meow");
        if self.bundled_core.as_ref() == Some(&target)
            && fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir())
        {
            let pointer = dir.join("current.previous.json");
            let previous = dir.join("meow.previous");
            let has_pointer = trusted_core_file(&pointer);
            let has_previous = trusted_core_file(&previous);
            if has_pointer || (has_previous && !self.dirs.current_json.exists()) {
                if has_previous {
                    restore_backup_link(&previous, &target).map_err(|e| e.to_string())?;
                }
                if has_pointer {
                    restore_backup_link(&pointer, &self.dirs.current_json)
                        .map_err(|e| e.to_string())?;
                }
                return Ok(());
            }
        }
        self.store.rollback().map(drop).map_err(|e| e.to_string())
    }

    /// Resolves ONLY trusted helper-managed core binaries (committed `current.json` inside the
    /// helper root, or the explicit non-symlink `--core` binary installed by root). Never reads
    /// untrusted environment variables, `PATH`, symlinks, or user-writable Homebrew directories.
    fn resolve_trusted_core(&self) -> Result<PathBuf, String> {
        if let Some(ptr) = self.store.read_pointer().map_err(|e| e.to_string())?
            && let Some(p) = self
                .store
                .resolve_binary_for_version(&ptr.version)
                .map_err(|e| e.to_string())?
            && trusted_core_file(&p)
        {
            return Ok(p);
        }
        self.bundled_core
            .as_ref()
            .filter(|path| trusted_core_file(path))
            .cloned()
            .ok_or_else(|| "no trusted meow core binary installed in helper store".into())
    }

    // Fail closed without filesystem I/O so root `lstat` cannot act as an existence oracle.
    fn install_archive(version: &str, archive_path: &Path) -> HelperResponse {
        let Ok(parsed_ver) = version.parse::<CoreVersion>() else {
            return err("invalid_version", format!("invalid version: {version}"));
        };
        if parsed_ver.compatibility() == CompatibilityStatus::BelowMinimum {
            return err(
                "version_floor",
                format!("refused version {version}: below bundled floor"),
            );
        }
        if let Err(msg) = meowoo_platform::validate_absolute_path(archive_path, "archive_path") {
            return err("unsafe_archive", msg);
        }
        err(
            "untrusted_archive_origin",
            "refused to unpack or execute unverified caller archive as root; reinstall/upgrade helper with administrator authorization to update the privileged core".into(),
        )
    }

    fn ensure_runtime_directories(&self) -> io::Result<()> {
        use meowoo_core_manager::paths::ensure_owned_dir;
        use std::os::unix::fs::PermissionsExt as _;

        for (dir, mode) in [
            (&self.dirs.root, 0o755),
            (&self.run_dir, 0o755),
            (&self.internal_dir, 0o700),
            (&self.dirs.home_dir, 0o700),
            (&self.dirs.cores_dir, 0o700),
            (&self.dirs.profiles_dir, 0o700),
            (&self.dirs.logs_dir, 0o700),
        ] {
            ensure_owned_dir(dir)?.set_permissions(fs::Permissions::from_mode(mode))?;
        }
        Ok(())
    }

    fn ensure_helper_runtime_layout(&self) -> Result<String, String> {
        self.ensure_runtime_directories()
            .map_err(|e| e.to_string())?;
        ensure_secret_file(&self.dirs).map_err(|e| e.to_string())
    }

    async fn apply_core(
        &mut self,
        config_yaml: &str,
        tun_enabled: bool,
        cancel: &CancellationToken,
    ) -> Result<(), HelperResponse> {
        let check_running = || (!cancel.is_cancelled()).then_some(()).ok_or_else(shutdown);
        let failure = |code: &str, msg| {
            let code = if cancel.is_cancelled() {
                "shutting_down"
            } else {
                code
            };
            warn!(code, tun_enabled, "helper failed to apply configuration");
            err(code, msg)
        };
        check_running()?;
        let rejected = |msg| err("config_policy_rejected", msg);
        let verified = verify_and_canonicalize_privileged_config(config_yaml).map_err(rejected)?;
        if verified.tun_enabled != tun_enabled {
            return Err(rejected(format!(
                "tun_enabled flag ({tun_enabled}) does not match YAML tun.enable ({})",
                verified.tun_enabled
            )));
        }
        let secret = self
            .ensure_helper_runtime_layout()
            .map_err(|msg| err("layout_failed", msg))?;
        ensure_provider_paths_no_symlinks(&self.dirs.home_dir, &verified.provider_paths)
            .map_err(rejected)?;
        let binary = self
            .resolve_trusted_core()
            .map_err(|msg| err("core_missing", msg))?;
        let write_config = |path: &Path| {
            atomic_write_private(path, verified.canonical_yaml.as_bytes())
                .map_err(|e| err("write_config_failed", e.to_string()))
        };
        let candidate = self.internal_dir.join("config.candidate.yaml");
        write_config(&candidate)?;
        let home = &self.dirs.home_dir;
        let checked =
            validate_config_privileged(&binary, home, &candidate, CONFIG_VALIDATE_TIMEOUT, cancel)
                .await;
        let _ = fs::remove_file(&candidate);
        checked.map_err(|e| failure("config_invalid", e))?;
        check_running()?;

        let mixed_port = verified.mixed_port;
        let target = InternalApiTarget {
            socket_path: self.dirs.control_sock.clone(),
            secret,
        };
        let client = |path, secret| CoreClient::new(ControlEndpoint::Unix(path), Some(secret));

        // The core only reads its secret at startup.
        self.refresh_running_state().await;
        if let Some(core) = &mut self.core
            && core.child.binary() == binary
            && core.mixed_port == mixed_port
            && self.api_target.read().await.as_deref() == Some(&target)
        {
            let client = client(target.socket_path, target.secret);
            let reload = client.reload_config_yaml(&verified.canonical_yaml);
            during_apply(cancel, reload).await?.map_err(|e| {
                let msg = e.to_string();
                let code = classify_tun_apply_error(tun_enabled, &msg);
                warn!(
                    code,
                    "helper hot-reload failed; keeping existing core intact"
                );
                err(code, msg)
            })?;
            let cfg = during_apply(cancel, client.configs()).await?.map_err(|e| {
                err(
                    "tun_apply_failed",
                    format!("热重载后无法确认 TUN 状态: {e}"),
                )
            })?;
            check_tun(tun_enabled, cfg.tun_enable, "热重载后")?;
            write_config(&self.dirs.config_yaml)?;
            core.tun_enabled = tun_enabled;
            return Ok(());
        }

        // Spawn / restart path: stop any prior core gracefully (SIGTERM -> wait so `meow` cleans
        // up TUN routes & restores macOS DNS), then spawn and verify readiness.
        let binary_version = probe_version_privileged(&binary, VERSION_PROBE_TIMEOUT, cancel).await;
        check_running()?;
        if self.core.is_some() {
            self.stop_core().await;
            self.restart_count = self.restart_count.saturating_add(1);
        }
        check_running()?;
        write_config(&self.dirs.config_yaml)?;
        let mut child = ManagedCore::spawn(&binary, &self.dirs)
            .map_err(|e| failure("spawn_failed", e.to_string()))?;

        let ready = async {
            wait_for_control_socket(&mut child, &target.socket_path)
                .await
                .map_err(|msg| failure("spawn_failed", msg))?;
            grant_socket_access(&target.socket_path, None)
                .map_err(|msg| err("socket_permission_failed", msg))?;
            let client = client(target.socket_path.clone(), target.secret.clone());
            let version = match mixed_port {
                Some(port) => health_check(&client, port, HEALTH_CHECK_TIMEOUT)
                    .await
                    .map_err(|e| e.to_string()),
                None => wait_for_api_version(&client, HEALTH_CHECK_TIMEOUT).await,
            }
            .map_err(|msg| failure("health_check_failed", msg))?;
            let effective_tun = client.configs().await.is_ok_and(|cfg| cfg.tun_enable);
            Ok((version, effective_tun))
        };
        let (live_version, effective_tun) = match during_apply(cancel, ready).await.flatten() {
            Ok(status) => status,
            Err(error) => {
                child.stop_gracefully().await;
                return Err(error);
            }
        };

        self.core = Some(RunningCore {
            child,
            mixed_port,
            tun_enabled: effective_tun,
        });
        self.core_version = Some(CoreVersion::reconcile_live_version(
            &live_version,
            binary_version.as_ref(),
        ));
        *self.api_target.write().await = Some(Arc::new(target));

        check_tun(tun_enabled, effective_tun, "启动后")
    }
}

fn shutdown() -> HelperResponse {
    err("shutting_down", "helper daemon is shutting down".into())
}

async fn during_apply<T>(
    cancel: &CancellationToken,
    op: impl Future<Output = T>,
) -> Result<T, HelperResponse> {
    cancel.run_until_cancelled(op).await.ok_or_else(shutdown)
}

fn check_tun(expected: bool, actual: bool, stage: &str) -> Result<(), HelperResponse> {
    if expected == actual {
        return Ok(());
    }
    let message = if expected {
        format!("内核{stage} TUN 未处于运行状态（可能权限不足或被其他 VPN 占用）")
    } else {
        format!("内核{stage} TUN 状态仍为 {actual}，未能按预期关闭")
    };
    warn!(
        expected,
        actual, stage, "helper TUN state did not match requested state"
    );
    Err(err("tun_apply_failed", message))
}

fn classify_tun_apply_error(tun_enabled: bool, msg: &str) -> &'static str {
    if !tun_enabled {
        return "reload_failed";
    }
    let lower = msg.to_ascii_lowercase();
    let conflicts = [
        "busy",
        "in use",
        "already exists",
        "conflict",
        "other",
        "named `type: tun`",
    ];
    if conflicts.iter().any(|word| lower.contains(word)) {
        "tun_blocked"
    } else {
        "tun_apply_failed"
    }
}

fn privileged_output(
    cmd: &mut AsyncCommand,
    budget: Duration,
) -> tokio::time::Timeout<impl Future<Output = io::Result<Output>> + use<>> {
    timeout(budget, cmd.stdin(Stdio::null()).kill_on_drop(true).output())
}

async fn probe_version_privileged(
    binary: &Path,
    budget: Duration,
    cancel: &CancellationToken,
) -> Option<CoreVersion> {
    let probe = privileged_output(AsyncCommand::new(binary).arg("-v"), budget);
    let out = cancel.run_until_cancelled(probe).await?.ok()?.ok()?;
    out.status.success().then_some(())?;
    CoreVersion::parse_cli_output(&String::from_utf8_lossy(&out.stdout))
}

async fn validate_config_privileged(
    binary: &Path,
    home: &Path,
    config: &Path,
    budget: Duration,
    cancel: &CancellationToken,
) -> Result<(), String> {
    let mut command = AsyncCommand::new(binary);
    command
        .args(["-t", "--no-external-plugins", "-d"])
        .arg(home)
        .arg("-f")
        .arg(config);
    let out = cancel
        .run_until_cancelled(privileged_output(&mut command, budget))
        .await
        .ok_or("config validation aborted due to helper shutdown")?
        .map_err(|_| {
            format!("core config check (-t --no-external-plugins) timed out after {budget:?}")
        })?
        .map_err(|e| format!("config validation failed: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    let message = meowoo_platform::command_diagnostic(&out).unwrap_or_default();
    Err(format!("core config check (-t) failed: {}", message.trim()))
}

fn ensure_provider_paths_no_symlinks(
    home_dir: &Path,
    provider_paths: &[String],
) -> Result<(), String> {
    let mut current = PathBuf::new();
    for rel in std::iter::once("providers").chain(provider_paths.iter().map(String::as_str)) {
        current.clear();
        current.push(home_dir);
        for segment in rel.split('/') {
            current.push(segment);
            match fs::symlink_metadata(&current) {
                Ok(m) if m.is_symlink() => {
                    return Err(format!(
                        "refused symlink inside helper provider path: {}",
                        current.display()
                    ));
                }
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("stat provider path {}: {e}", current.display())),
            }
        }
    }
    Ok(())
}

fn remove_stale_socket_if_socket(path: &Path) {
    use std::os::unix::fs::FileTypeExt as _;
    if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_socket()) {
        let _ = fs::remove_file(path);
    }
}

#[cfg(unix)]
async fn reap_verified_orphan_pid_file(pid_path: &Path, home_dir: &Path) {
    let file = meowoo_platform::open_regular_file(pid_path).inspect_err(|error| {
        if error.kind() == io::ErrorKind::InvalidInput {
            warn!(
                pid_file = %pid_path.display(),
                "refusing to read symlink or non-regular PID file during startup orphan cleanup"
            );
        }
    });
    let Ok(raw) = file.and_then(io::read_to_string) else {
        return;
    };
    let Some(process) = raw
        .trim()
        .parse::<i32>()
        .ok()
        .filter(|&pid| pid > 1 && pid as u32 != std::process::id())
        .and_then(rustix::process::Pid::from_raw)
    else {
        let _ = fs::remove_file(pid_path);
        return;
    };
    let pid = process.as_raw_nonzero().get();
    let ps_bin = if cfg!(target_os = "macos") || Path::new("/bin/ps").is_file() {
        "/bin/ps"
    } else {
        "ps"
    };
    #[cfg(target_os = "macos")]
    let start_time = || {
        use libproc::pid_rusage::{RUsageInfoV4, pidrusage};
        pidrusage::<RUsageInfoV4>(pid)
            .ok()
            .map(|info| info.ri_proc_start_abstime)
    };
    #[cfg(target_os = "macos")]
    let started = start_time();
    let pid_text = pid.to_string();
    let home = home_dir.to_string_lossy();
    let matches = async || {
        let mut command = AsyncCommand::new(ps_bin);
        command.args(["-ww", "-p", &pid_text, "-o", "command="]);
        let Ok(Ok(out)) = privileged_output(&mut command, Duration::from_secs(2)).await else {
            return false;
        };
        #[cfg(target_os = "macos")]
        if started.is_none() || start_time() != started {
            return false;
        }
        out.status.success()
            && cmdline_matches_helper_home(&String::from_utf8_lossy(&out.stdout), &home)
    };

    if matches().await {
        use rustix::process::{Signal, kill_process};
        info!(
            pid, home = %home_dir.display(),
            "gracefully reaping stale orphan meow core from previous helper run"
        );
        let _ = kill_process(process, Signal::TERM);
        let wait_exit = async {
            while matches().await {
                sleep(Duration::from_millis(50)).await;
            }
        };
        if timeout(ORPHAN_STOP_WAIT_TIMEOUT, wait_exit).await.is_err() && matches().await {
            warn!(
                pid,
                "stale orphan meow core did not exit after SIGTERM; sending SIGKILL"
            );
            let _ = kill_process(process, Signal::KILL);
        }
    }

    let _ = fs::remove_file(pid_path);
}

#[cfg(not(unix))]
async fn reap_verified_orphan_pid_file(_pid_path: &Path, _home_dir: &Path) {}

#[must_use]
fn cmdline_matches_helper_home(cmdline: &str, home_dir: &str) -> bool {
    !home_dir.is_empty()
        && cmdline
            .split_once(" -d ")
            .and_then(|(_, args)| args.strip_prefix(home_dir))
            .is_some_and(|rest| rest.trim_end().is_empty() || rest.starts_with(" -f "))
}

async fn wait_for_control_socket(
    child: &mut ManagedCore,
    socket_path: &Path,
) -> Result<(), String> {
    let deadline = Instant::now() + CONTROL_SOCKET_WAIT_TIMEOUT;
    let mut retry = Duration::from_millis(5);
    while Instant::now() < deadline {
        if socket_path.exists() {
            return Ok(());
        }
        if let Ok(Some(status)) = child.try_wait() {
            return Err(format!("meow exited prematurely ({status})"));
        }
        sleep(retry).await;
        retry = (retry * 2).min(Duration::from_millis(25));
    }
    Err(format!(
        "timed out waiting for control socket {}",
        socket_path.display()
    ))
}

async fn wait_for_api_version(client: &CoreClient, budget: Duration) -> Result<String, String> {
    let mut last_err = "timed out waiting for core /version".to_string();
    let poll = async {
        loop {
            match client.version().await {
                Ok(info) => break info.version,
                Err(e) => last_err = e.to_string(),
            }
            sleep(Duration::from_millis(80)).await;
        }
    };
    timeout(budget, poll).await.map_err(|_| last_err)
}

#[cfg(unix)]
fn grant_socket_access(socket_path: &Path, allow_uid: Option<u32>) -> Result<(), String> {
    use rustix::fs::{AtFlags, CWD, Mode, chmodat};
    use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
    let path = socket_path.display();
    let meta = fs::symlink_metadata(socket_path)
        .map_err(|e| format!("stat internal socket {path}: {e}"))?;
    if !meta.file_type().is_socket() || meta.uid() != rustix::process::geteuid().as_raw() {
        return Err(format!("refused untrusted socket path {path}"));
    }
    chmodat(
        CWD,
        socket_path,
        Mode::RUSR | Mode::WUSR,
        AtFlags::SYMLINK_NOFOLLOW,
    )
    .map_err(|e| format!("chmod internal socket {path}: {e}"))?;
    if let Some(uid) = allow_uid {
        match std::os::unix::fs::lchown(socket_path, Some(uid), None) {
            Ok(()) => debug!(socket = %path, uid, "granted 0600 socket ownership"),
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                debug!(socket = %path, uid, "skipping socket lchown while running unprivileged");
            }
            Err(e) => return Err(format!("lchown socket {path} to uid {uid}: {e}")),
        }
    }
    Ok(())
}

/// Enforces the privileged root boundary on any config the helper runs.
pub fn verify_privileged_config(config_yaml: &str) -> Result<(), String> {
    verify_and_canonicalize_privileged_config(config_yaml).map(|_| ())
}

#[must_use]
pub fn is_peer_uid_authorized(peer_uid: u32, allow_uid: Option<u32>, own_uid: Option<u32>) -> bool {
    peer_uid == 0 || allow_uid.or(own_uid) == Some(peer_uid)
}

#[must_use]
fn parse_codesign_team_id(codesign_stderr: &str) -> Option<String> {
    codesign_stderr
        .lines()
        .filter_map(|line| line.strip_prefix("TeamIdentifier="))
        .map(str::trim)
        .find(|s| (1..=32).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric()))
        .map(str::to_owned)
}

#[must_use]
fn build_peer_codesign_requirement(team_id: &str) -> String {
    format!("anchor apple generic and certificate leaf[subject.OU] = \"{team_id}\"")
}

fn detect_own_codesign_team_id() -> Option<String> {
    if !cfg!(target_os = "macos") || cfg!(debug_assertions) {
        return None;
    }
    let exe = std::env::current_exe().ok()?;
    let out = std::process::Command::new("/usr/bin/codesign")
        .args(["-dv", "--verbose=4"])
        .arg(exe)
        .stdout(Stdio::null())
        .output()
        .ok()?;
    out.status.success().then_some(())?;
    parse_codesign_team_id(&String::from_utf8_lossy(&out.stderr))
}

/// Shared Unix-socket peer authentication policy for both the helper control socket and API proxy.
///
/// Always enforces kernel `peer_cred().uid()` against `--allow-uid` (or own UID) and `root` (0).
/// When `meowoo-helper` itself is Developer-ID signed (non-ad-hoc `TeamIdentifier`), non-root
/// callers must additionally present a valid macOS `LOCAL_PEEREPID` executable signed by the same
/// Apple Developer `TeamIdentifier`.
#[derive(Clone, Debug)]
pub(crate) struct PeerAuthPolicy {
    allow_uid: Option<u32>,
    own_uid: Option<u32>,
    required_team_id: Option<String>,
}

impl PeerAuthPolicy {
    #[must_use]
    fn new(allow_uid: Option<u32>) -> Self {
        Self {
            allow_uid,
            own_uid: Some(rustix::process::geteuid().as_raw()),
            required_team_id: detect_own_codesign_team_id(),
        }
    }

    #[cfg(unix)]
    pub(crate) async fn authorize_unix_stream(&self, stream: &UnixStream) -> Result<(), String> {
        let cred = stream
            .peer_cred()
            .map_err(|e| format!("failed to read unix peer_cred: {e}"))?;
        let peer_uid = cred.uid();
        if !is_peer_uid_authorized(peer_uid, self.allow_uid, self.own_uid) {
            return Err(format!("peer UID {peer_uid} is not authorized"));
        }

        #[cfg(target_os = "macos")]
        if peer_uid != 0
            && let Some(team_id) = &self.required_team_id
        {
            let Some(pid) = cred.pid().filter(|&p| p > 0) else {
                return Err("missing peer PID for codesign verification".into());
            };
            let peer_path = libproc::proc_pid::pidpath(pid)
                .map_err(|e| format!("failed to resolve peer PID {pid} executable path: {e}"))?;
            let req = build_peer_codesign_requirement(team_id);
            let out = privileged_output(
                AsyncCommand::new("/usr/bin/codesign")
                    .args(["--verify", "--strict", "-R", &req, &peer_path]),
                PEER_CODESIGN_TIMEOUT,
            )
            .await
            .map_err(|_| format!("peer codesign verification timed out for PID {pid}"))?
            .map_err(|e| format!("failed to execute /usr/bin/codesign: {e}"))?;
            if !out.status.success() {
                return Err(format!(
                    "peer PID {pid} failed codesign TeamIdentifier={team_id} verification"
                ));
            }
        }

        Ok(())
    }
}

fn err(code: &str, message: String) -> HelperResponse {
    HelperResponse::Error {
        code: code.to_string(),
        message,
    }
}

fn timed_io<T>(
    budget: Duration,
    op: impl Future<Output = io::Result<T>>,
) -> impl Future<Output = io::Result<T>> {
    let timed = timeout(budget, op);
    async move { timed.await.map_err(|_| io::ErrorKind::TimedOut)? }
}

async fn write_frame(writer: &mut (impl AsyncWrite + Unpin), parts: &[&[u8]]) -> io::Result<()> {
    for part in parts {
        writer.write_all(part).await?;
    }
    writer.flush().await
}

async fn write_control_response(writer: &mut UnixStream, resp: &HelperResponse) -> io::Result<()> {
    let encoded = encode_response(resp).map_err(io::Error::other)?;
    timed_io(CONTROL_WRITE_TIMEOUT, write_frame(writer, &[&encoded])).await
}

#[derive(Clone)]
enum Service {
    Control(mpsc::Sender<ControlCall>),
    Api(api_proxy::SharedApiTarget),
}

impl Service {
    async fn serve(self, mut stream: UnixStream, auth: &PeerAuthPolicy, cancel: CancellationToken) {
        if let Err(reason) = auth.authorize_unix_stream(&stream).await {
            warn!(%reason, socket = ?stream.local_addr(), "rejected unauthorized unix socket peer");
            match self {
                Self::Control(_) => {
                    let response = err("unauthorized", reason);
                    let _ = write_control_response(&mut stream, &response).await;
                }
                Self::Api(_) => api_proxy::reject_peer(&mut stream).await,
            }
            // Drain in-flight bytes so the peer receives the rejection instead of EPIPE.
            let _ = timeout(Duration::from_millis(200), stream.read(&mut [0; 512])).await;
            return;
        }
        match self {
            Self::Control(calls) => {
                let _ = handle_control_connection(stream, calls, cancel).await;
            }
            Self::Api(target) => api_proxy::handle_client_connection(stream, target, cancel).await,
        }
    }
}

type ControlCall = (HelperRequest, oneshot::Sender<HelperResponse>);

async fn handle_control_connection(
    stream: UnixStream,
    calls: mpsc::Sender<ControlCall>,
    cancel: CancellationToken,
) -> io::Result<()> {
    let mut reader = BufReader::new(stream);
    let mut line = Vec::new();
    loop {
        let frame = timed_io(
            CONTROL_READ_TIMEOUT,
            read_request_line(&mut reader, &mut line),
        );
        let read = cancel.run_until_cancelled(frame).await;
        if matches!(read.transpose()?, None | Some(0)) {
            return Ok(());
        }
        let resp = match decode_request(&line) {
            Ok(req) => {
                let (reply, response) = oneshot::channel();
                let closed = io::ErrorKind::BrokenPipe;
                calls.send((req, reply)).await.map_err(|_| closed)?;
                response.await.map_err(|_| closed)?
            }
            Err(ProtoError::VersionMismatch {
                installed,
                expected,
            }) => HelperResponse::VersionMismatch {
                installed,
                expected,
            },
            Err(e) => err("bad_request", e.to_string()),
        };
        write_control_response(reader.get_mut(), &resp).await?;
    }
}

struct SocketPath(PathBuf);

impl Drop for SocketPath {
    fn drop(&mut self) {
        remove_stale_socket_if_socket(&self.0);
    }
}

fn bind_helper_socket(
    path: PathBuf,
    allow_uid: Option<u32>,
) -> io::Result<(UnixListener, SocketPath)> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    remove_stale_socket_if_socket(&path);
    let listener = UnixListener::bind(&path)?;
    let bound = SocketPath(path);
    grant_socket_access(&bound.0, allow_uid).map_err(io::Error::other)?;
    Ok((listener, bound))
}

#[cfg(unix)]
async fn serve_connections(
    listener: &UnixListener,
    service: Service,
    auth: &Arc<PeerAuthPolicy>,
    cancel: &CancellationToken,
) {
    let limit = match service {
        Service::Control(_) => MAX_CONCURRENT_CONTROL_CONNS,
        Service::Api(_) => api_proxy::MAX_CONCURRENT_API_CONNS,
    };
    let slots = Arc::new(Semaphore::new(limit));
    while let Ok(permit) = slots.clone().acquire_owned().await {
        match listener.accept().await {
            Ok((stream, _)) => {
                let auth = auth.clone();
                let service = service.clone();
                let cancel = cancel.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    service.serve(stream, &auth, cancel).await;
                });
            }
            Err(e) => {
                drop(permit);
                warn!(
                    error = %e, socket = ?listener.local_addr(),
                    "helper socket accept failed; backing off"
                );
                sleep(ACCEPT_ERROR_BACKOFF).await;
            }
        }
    }
}

#[cfg(unix)]
async fn serve_unix(opts: CliOptions) -> io::Result<()> {
    let mut daemon = HelperDaemon::new(opts.root_dir, opts.bundled_core);
    daemon.ensure_runtime_directories()?;
    daemon.reap_orphan_core_on_startup().await;
    let api_target = daemon.api_target.clone();
    let (calls, queue) = mpsc::channel::<ControlCall>(1);
    let allow_uid = opts.allow_uid;
    let peer_auth = Arc::new(PeerAuthPolicy::new(allow_uid));
    let cancel = CancellationToken::new();
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let (listener, control_path) = bind_helper_socket(opts.socket_path, allow_uid)?;
    let (api, api_path) = bind_helper_socket(daemon.api_socket_path.clone(), allow_uid)?;

    info!(
        socket = %control_path.0.display(),
        api_socket = %api_path.0.display(),
        allow_uid = ?allow_uid,
        required_team_id = ?peer_auth.required_team_id,
        protocol_version = PROTOCOL_VERSION,
        "meowoo-helper listening"
    );

    // Keep signal handling and accepts independent of synchronous work in the supervisor.
    let shutdown = cancel.clone();
    let listen = tokio::spawn(async move {
        // Drop in reverse order: cancel outstanding work before unlinking the API socket.
        let _api_path = api_path;
        let _cancel_on_exit = cancel.clone().drop_guard();
        tokio::select! {
            _ = sigterm.recv() => {
                info!("meowoo-helper received SIGTERM; shutting down core gracefully");
            }
            _ = tokio::signal::ctrl_c() => {
                info!("meowoo-helper received SIGINT; shutting down core gracefully");
            }
            _ = serve_connections(&api, Service::Api(api_target), &peer_auth, &cancel) => {}
            _ = serve_connections(&listener, Service::Control(calls), &peer_auth, &cancel) => {}
        }
    });
    let drain_deadline = async {
        shutdown.cancelled().await;
        sleep(SHUTDOWN_DRAIN_TIMEOUT).await;
    };
    tokio::select! {
        _ = drain_deadline => warn!(
            timeout = ?SHUTDOWN_DRAIN_TIMEOUT,
            "timed out draining helper control request during shutdown"
        ),
        _ = daemon.supervise(queue, &shutdown) => daemon.stop_core().await,
    }
    if let Err(error) = listen.await {
        warn!(%error, "helper listener task failed");
    }
    drop(control_path);
    info!("meowoo-helper shut down cleanly");
    Ok(())
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let fail = |msg: &str, code| -> ! {
        eprintln!("meowoo-helper: {msg}");
        std::process::exit(code)
    };
    let opts = CliOptions::parse(std::env::args_os().skip(1)).unwrap_or_else(|msg| fail(&msg, 2));
    if opts.show_version {
        println!(
            "meowoo-helper {} (protocol v{})",
            env!("CARGO_PKG_VERSION"),
            PROTOCOL_VERSION
        );
        return;
    }

    if opts.wait_ready {
        let client = meowoo_platform::helper::HelperClient::new(opts.socket_path)
            .with_timeout(Duration::from_secs(2));
        if let Err(err) = client.wait_for_ready(Duration::from_secs(8)).await {
            fail(&err.to_string(), 1);
        }
        return;
    }

    if let Err(e) = serve_unix(opts).await {
        warn!(error = %e, "meowoo-helper exited with error");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn privileged_output_reaps_its_direct_child_on_timeout_and_cancellation() {
        use rustix::process::{Pid, test_kill_process};
        for cancel_early in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let mut command = AsyncCommand::new("/bin/sh");
            command
                .current_dir(dir.path())
                .args(["-c", "echo $$ > pid && exec /bin/sleep 10"]);
            let cancel = CancellationToken::new();
            let trigger = async {
                let path = dir.path().join("pid");
                loop {
                    if let Some(pid) = fs::read_to_string(&path)
                        .ok()
                        .and_then(|text| text.trim().parse().ok())
                        .and_then(Pid::from_raw)
                    {
                        if cancel_early {
                            cancel.cancel();
                        }
                        return pid;
                    }
                    sleep(Duration::from_millis(5)).await;
                }
            };
            let run = privileged_output(&mut command, Duration::from_secs(1));
            let (result, pid) = timeout(Duration::from_secs(3), async {
                tokio::join!(cancel.run_until_cancelled(run), trigger)
            })
            .await
            .unwrap();
            if cancel_early {
                assert!(result.is_none());
            } else {
                assert!(matches!(result, Some(Err(_))));
            }
            timeout(Duration::from_secs(2), async {
                while test_kill_process(pid) != Err(rustix::io::Errno::SRCH) {
                    sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("direct child was not reaped");
        }
    }

    #[tokio::test]
    async fn control_session_closes_without_reply_when_supervisor_exits() {
        use meowoo_helper_proto::encode_request_with_version;
        let ping = encode_request_with_version(PROTOCOL_VERSION, HelperRequest::Ping).unwrap();
        for accepted in [false, true] {
            let (stream, mut peer) = UnixStream::pair().unwrap();
            let (calls, mut queue) = mpsc::channel(1);
            peer.write_all(&ping).await.unwrap();
            let serve = handle_control_connection(stream, calls, CancellationToken::new());
            let shutdown = async move {
                if accepted {
                    let (req, reply) = queue.recv().await.unwrap();
                    assert_eq!(req, HelperRequest::Ping);
                    drop(reply);
                }
                drop(queue);
            };
            let ((), result) = timeout(Duration::from_secs(2), async {
                tokio::join!(biased; shutdown, serve)
            })
            .await
            .unwrap();
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::BrokenPipe);
            assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
        }
    }

    #[tokio::test]
    async fn control_session_dispatches_only_valid_frames_and_cancels_idle_reads() {
        use meowoo_helper_proto::{decode_response, encode_request_with_version};
        use tokio::io::AsyncBufReadExt as _;
        let (stream, client) = UnixStream::pair().unwrap();
        let (calls, mut queue) = mpsc::channel(1);
        let cancel = CancellationToken::new();
        let policy = PeerAuthPolicy::new(None);
        let server = Service::Control(calls).serve(stream, &policy, cancel.clone());
        let peer = async {
            let mut client = BufReader::new(client);
            let mut frames = b"bad json\n".to_vec();
            for version in [0, PROTOCOL_VERSION] {
                frames.extend(encode_request_with_version(version, HelperRequest::Ping).unwrap());
            }
            client.get_mut().write_all(&frames).await.unwrap();
            let (request, reply) = queue.recv().await.unwrap();
            assert_eq!(request, HelperRequest::Ping);
            reply.send(err("test", "ok".into())).unwrap();
            let mut line = Vec::new();
            for expected in ["bad_request", "version", "test"] {
                line.clear();
                client.read_until(b'\n', &mut line).await.unwrap();
                match decode_response(&line).unwrap() {
                    HelperResponse::Error { code, .. } => assert_eq!(code, expected),
                    HelperResponse::VersionMismatch { .. } => assert_eq!(expected, "version"),
                    other => panic!("unexpected response {other:?}"),
                }
            }
            cancel.cancel();
            assert_eq!(client.read(&mut [0]).await.unwrap(), 0);
            assert!(queue.recv().await.is_none());
        };
        timeout(Duration::from_secs(3), async { tokio::join!(server, peer) })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn supervisor_drains_live_calls_and_drops_queued_work_on_shutdown() {
        let root = tempfile::tempdir().unwrap();
        let mut daemon = HelperDaemon::new(root.path().to_owned(), None);
        for cancelled in [true, false] {
            let cancel = CancellationToken::new();
            let (sender, queue) = mpsc::channel(1);
            let (reply, response) = oneshot::channel();
            sender.send((HelperRequest::Ping, reply)).await.unwrap();
            if cancelled {
                cancel.cancel();
            }
            let client = async {
                let result = response.await;
                if cancelled {
                    assert!(result.is_err());
                } else {
                    assert!(matches!(result, Ok(HelperResponse::Ok { .. })));
                    cancel.cancel();
                }
                sender.closed().await;
            };
            timeout(Duration::from_secs(2), async {
                tokio::join!(daemon.supervise(queue, &cancel), client);
            })
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn control_lines_are_independent_and_bounded_including_the_delimiter() {
        let mut line = Vec::new();
        let mut input = b"first\nsecond\nlast".as_slice();
        for expected in ["first\n", "second\n", "last", ""] {
            assert_eq!(
                read_request_line(&mut input, &mut line).await.unwrap(),
                expected.len()
            );
            assert_eq!(line, expected.as_bytes());
        }
        use meowoo_platform::helper::client::MAX_REQUEST_LINE_BYTES;
        let mut frame = vec![b'x'; MAX_REQUEST_LINE_BYTES];
        for end in *b"\nX" {
            frame[MAX_REQUEST_LINE_BYTES - 1] = end;
            assert_eq!(
                read_request_line(&mut frame.as_slice(), &mut line)
                    .await
                    .unwrap(),
                MAX_REQUEST_LINE_BYTES
            );
        }
        frame.push(b'\n');
        let error = read_request_line(&mut frame.as_slice(), &mut line)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(line.len(), MAX_REQUEST_LINE_BYTES);
    }

    #[test]
    fn cli_parses_allow_uid_socket_root_and_core() {
        let opts = CliOptions::parse([
            "--socket",
            "/tmp/h.sock",
            "--root",
            "/tmp/h-root",
            "--core",
            "/tmp/meow",
            "--allow-uid",
            "501",
        ])
        .unwrap();
        assert_eq!(opts.socket_path, PathBuf::from("/tmp/h.sock"));
        assert_eq!(opts.root_dir, PathBuf::from("/tmp/h-root"));
        assert_eq!(opts.bundled_core, Some(PathBuf::from("/tmp/meow")));
        assert_eq!(opts.allow_uid, Some(501));

        assert!(CliOptions::parse(["--allow-uid", "not-a-uid"]).is_err());
        assert!(CliOptions::parse(["--unknown"]).is_err());
        assert!(CliOptions::parse(["--wait-ready"]).unwrap().wait_ready);
    }

    #[test]
    fn peer_uid_policy_allows_only_configured_uid_and_root() {
        assert!(is_peer_uid_authorized(0, Some(501), Some(0)));
        assert!(is_peer_uid_authorized(501, Some(501), Some(0)));
        assert!(!is_peer_uid_authorized(502, Some(501), Some(0)));
        assert!(!is_peer_uid_authorized(501, Some(502), Some(501)));
        // Without explicit --allow-uid: root + own UID only
        assert!(is_peer_uid_authorized(0, None, Some(501)));
        assert!(is_peer_uid_authorized(501, None, Some(501)));
        assert!(!is_peer_uid_authorized(502, None, Some(501)));
    }

    #[test]
    fn privileged_config_gate_rejects_public_lan_custom_listeners_controllers_and_priv_ports() {
        assert!(verify_privileged_config("mixed-port: 7890\nallow-lan: false\n").is_ok());
        assert!(
            verify_privileged_config("allow-lan: true\n").is_err(),
            "allow-lan without lan-allowed-ips must be rejected"
        );
        assert!(
            verify_privileged_config("allow-lan: true\nlan-allowed-ips:\n  - 0.0.0.0/0\n").is_err(),
            "public CIDR must be rejected"
        );
        assert!(
            verify_privileged_config(
                "allow-lan: true\nlan-allowed-ips:\n  - 127.0.0.0/8\n  - 192.168.0.0/16\n"
            )
            .is_ok()
        );
        assert!(
            verify_privileged_config(
                "listeners:\n  - name: evil\n    type: mixed\n    port: 9999\n"
            )
            .is_err()
        );
        assert!(
            verify_privileged_config("external-controller: 0.0.0.0:9090\n").is_err(),
            "external-controller in YAML must be rejected"
        );
        assert!(
            verify_privileged_config("external-ui: /etc\n").is_err(),
            "external-ui in YAML must be rejected"
        );
        assert!(
            verify_privileged_config("secret: leaked\n").is_err(),
            "YAML secret must be rejected"
        );
        assert!(
            verify_privileged_config("mixed-port: 80\n").is_err(),
            "privileged port < 1024 must be rejected"
        );
        assert!(
            verify_privileged_config("allow-lan: false\nbind-address: 0.0.0.0\n").is_err(),
            "non-loopback bind-address with allow-lan: false must be rejected"
        );
        assert!(verify_privileged_config("allow-lan: false\nbind-address: 127.0.0.1\n").is_ok());
        assert!(
            verify_privileged_config("dns:\n  enable: true\n  listen: 0.0.0.0:53\n").is_err(),
            "non-loopback privileged dns.listen must be rejected"
        );
        assert!(
            verify_privileged_config("dns:\n  enable: true\n  listen: 127.0.0.1:53\n").is_err(),
            "privileged port in dns.listen must be rejected"
        );
        assert!(
            verify_privileged_config("dns:\n  enable: true\n  listen: 0.0.0.0:5353\n").is_err(),
            "non-loopback dns.listen must be rejected"
        );
        assert!(
            verify_privileged_config("dns:\n  enable: true\n  listen: 127.0.0.1:1053\n").is_ok()
        );
        assert!(
            verify_privileged_config(
                "proxy-providers:\n  evil:\n    type: file\n    path: /etc/passwd\n"
            )
            .is_err(),
            "absolute proxy-provider path must be rejected"
        );
        assert!(
            verify_privileged_config(
                "rule-providers:\n  evil:\n    type: http\n    path: ../../etc/hosts\n"
            )
            .is_err(),
            "parent traversal rule-provider path must be rejected"
        );
        assert!(
            verify_privileged_config(
                "rule-providers:\n  evil:\n    type: http\n    url: https://example.com/a.yaml\n    path: ./rules/direct.yaml\n"
            )
            .is_err(),
            "rule-provider path outside providers/ must be rejected"
        );
        assert!(
            verify_privileged_config(
                "rule-providers:\n  evil:\n    type: http\n    url: https://example.com/a.yaml\n    path: Country.mmdb\n"
            )
            .is_err(),
            "rule-provider path overwriting root home file must be rejected"
        );
        assert!(
            verify_privileged_config(
                "rule-providers:\n  ok:\n    type: http\n    url: https://example.com/direct.yaml\n    path: ./providers/rules/direct.yaml\n"
            )
            .is_ok()
        );
        // Strict top-level allowlist blocks geodata/geox-url/subscriptions/tls/logbook/ntp/profile/etc.
        assert!(
            verify_privileged_config(
                "mixed-port: 7890\ngeodata:\n  mmdb-path: /tmp/pwn.plist\n  url:\n    mmdb: http://127.0.0.1:9999/p\n"
            )
            .is_err(),
            "geodata directive must be rejected by strict top-level allowlist"
        );
        assert!(
            verify_privileged_config("geox-url:\n  geoip: http://127.0.0.1/x\n").is_err(),
            "geox-url directive must be rejected"
        );
        assert!(
            verify_privileged_config("geo-auto-update: true\n").is_err(),
            "geo-auto-update directive must be rejected"
        );
        assert!(
            verify_privileged_config("subscriptions: []\n").is_err(),
            "subscriptions directive must be rejected"
        );
        assert!(
            verify_privileged_config("tls:\n  certificate: /etc/ssl/cert.pem\n").is_err(),
            "tls directive must be rejected"
        );
        assert!(
            verify_privileged_config("dns:\n  enable: true\n  nftset: {}\n").is_err(),
            "dns.nftset must be rejected"
        );
        assert!(
            verify_privileged_config(
                "proxies:\n  - name: pwn\n    type: ss\n    plugin: /tmp/evil.sh\n"
            )
            .is_err(),
            "external SIP003 proxy plugin must be rejected"
        );
        assert!(
            verify_privileged_config("proxies:\n  - name: ok\n    type: ss\n    plugin: obfs\n")
                .is_ok(),
            "built-in in-process proxy plugin remains permitted"
        );
        assert!(
            verify_privileged_config(
                "proxy-providers:\n  ../escape:\n    type: http\n    url: https://example.com\n"
            )
            .is_err(),
            "provider name with path traversal must be rejected"
        );
        assert!(
            verify_privileged_config(
                "proxies:\n  - name: ext-obfs\n    type: ss\n    plugin: obfs-local\n"
            )
            .is_err(),
            "obfs-local is an external SIP003 binary in meow-rs and must be rejected"
        );
        assert!(
            verify_privileged_config(
                "proxies:\n  - name: pem-path\n    type: ss\n    plugin: gost-plugin\n    plugin-opts:\n      certificate: /etc/ssl/cert.pem\n"
            )
            .is_err(),
            "file path certificate in plugin-opts must be rejected"
        );
        assert!(
            verify_privileged_config(
                "proxies:\n  - name: pem-str\n    type: ss\n    plugin: gost-plugin\n    plugin-opts: mode=tls;private-key=/etc/ssl/key.pem\n"
            )
            .is_err(),
            "string plugin-opts private-key file path must be rejected"
        );
        assert!(
            verify_privileged_config("tun:\n  enable: \"true\"\n").is_err(),
            "quoted non-boolean tun.enable must be rejected"
        );
        assert!(
            verify_privileged_config(
                "proxy-providers:\n  ext:\n    type: http\n    allow-external-plugin: true\n"
            )
            .is_err(),
            "allow-external-plugin on proxy-providers must be rejected"
        );
        assert!(
            verify_privileged_config(
                "proxy-providers:\n  ext:\n    type: http\n    allow-external-plugin: \"true\"\n"
            )
            .is_err(),
            "quoted non-boolean allow-external-plugin must be rejected"
        );
    }

    #[test]
    fn privileged_config_gate_validates_hosts_and_dns_ipv6_fail_closed() {
        assert!(
            verify_privileged_config(
                "dns:\n  enable: true\n  ipv6: false\n  listen: 127.0.0.1:7874\nhosts:\n  edge-alias.example.test: edge-origin.example.test\n  multi.example.test:\n    - 198.51.100.1\n    - 2001:db8::1\n"
            )
            .is_ok()
        );
        assert!(
            verify_privileged_config("dns:\n  enable: true\n  ipv6: \"false\"\n").is_err(),
            "quoted non-boolean dns.ipv6 must be rejected"
        );
        assert!(
            verify_privileged_config("hosts:\n  - 127.0.0.1\n").is_err(),
            "non-mapping hosts must be rejected"
        );
        assert!(
            verify_privileged_config("hosts:\n  \"bad host\": 127.0.0.1\n").is_err(),
            "whitespace in hosts key must be rejected"
        );
        assert!(
            verify_privileged_config("hosts:\n  a.test: \"127.0.0.1\\ninjected\"\n").is_err(),
            "control char in hosts value must be rejected"
        );
        assert!(
            verify_privileged_config("hosts:\n  a.test: []\n").is_err(),
            "empty array in hosts must be rejected"
        );
        let long_host = format!("hosts:\n  a.test: {}\n", "a".repeat(254));
        assert!(
            verify_privileged_config(&long_host).is_err(),
            "oversized hosts value must be rejected"
        );
        for bad_listen in [
            "127.0.0.53:1053",
            "127.0.0.2:7874",
            "localhost:5353",
            "::1:5353",
            "[127.0.0.1]:5353",
            "127.0.0.1:+5353",
        ] {
            let yaml = format!("dns:\n  enable: true\n  listen: \"{bad_listen}\"\n");
            assert!(
                verify_privileged_config(&yaml).is_err(),
                "invalid dns.listen '{bad_listen}' must be rejected"
            );
        }
        for bad_hosts in [
            "hosts:\n  a.test: localhost\n",
            "hosts:\n  a.test: system\n",
            "hosts:\n  a.test: dhcp://en0\n",
            "hosts:\n  a.test: 1.1.1.1,8.8.8.8\n",
            "hosts:\n  a.test: 192.168.1.0/24\n",
            "hosts:\n  a.test: \"[::1]\"\n",
            "hosts:\n  a.test:\n    - 198.51.100.1\n    - target.example.test\n",
        ] {
            assert!(
                verify_privileged_config(bad_hosts).is_err(),
                "meow-incompatible hosts must be rejected: {bad_hosts}"
            );
        }
    }

    #[tokio::test]
    async fn helper_eliminates_archive_lstat_oracle_and_rejects_symlink_core_and_secret() {
        let tmp = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        let mut daemon = HelperDaemon::new(tmp.path().join("root"), None);

        let resp = daemon
            .handle(
                HelperRequest::InstallCoreArchive {
                    version: "0.29.0".into(),
                    archive_path: "/nonexistent.tar.gz".into(),
                    expected_sha256: "00".into(),
                    proxy_port: None,
                },
                &cancel,
            )
            .await;
        assert!(matches!(resp, HelperResponse::Error { ref code, .. } if code == "version_floor"));

        let rel_resp = daemon
            .handle(
                HelperRequest::InstallCoreArchive {
                    version: "0.30.0".into(),
                    archive_path: "relative/path.tar.gz".into(),
                    expected_sha256: "00".into(),
                    proxy_port: None,
                },
                &cancel,
            )
            .await;
        assert!(
            matches!(rel_resp, HelperResponse::Error { ref code, .. } if code == "unsafe_archive")
        );

        let target = tmp.path().join("real.tar.gz");
        fs::write(&target, b"hello").unwrap();
        let missing = tmp.path().join("does-not-exist.tar.gz");
        let subdir = tmp.path().join("adir");
        fs::create_dir_all(&subdir).unwrap();

        let mut oracle_probes = vec![target.clone(), missing, subdir];
        #[cfg(unix)]
        {
            let link = tmp.path().join("sym.tar.gz");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            oracle_probes.push(link);

            // Symlink `--core` must also be refused by resolve_trusted_core.
            let core_real = tmp.path().join("meow-real");
            fs::write(&core_real, b"bin").unwrap();
            let core_link = tmp.path().join("meow-link");
            std::os::unix::fs::symlink(&core_real, &core_link).unwrap();
            let sym_daemon = HelperDaemon::new(tmp.path().join("sym-root"), Some(core_link));
            assert!(sym_daemon.resolve_trusted_core().is_err());

            let secret_daemon = HelperDaemon::new(tmp.path().join("secret-root"), None);
            fs::create_dir_all(&secret_daemon.internal_dir).unwrap();
            let decoy = tmp.path().join("decoy-secret");
            fs::write(&decoy, b"decoy-content").unwrap();
            std::os::unix::fs::symlink(&decoy, &secret_daemon.dirs.secret_file).unwrap();
            let layout_err = secret_daemon
                .ensure_helper_runtime_layout()
                .expect_err("symlink secret file must be rejected before read");
            assert!(layout_err.contains("non-regular secret file"));
            assert_eq!(fs::read_to_string(&decoy).unwrap(), "decoy-content");

            let home = tmp.path().join("prov-home");
            fs::create_dir_all(home.join("providers")).unwrap();
            let outside = tmp.path().join("outside");
            fs::create_dir_all(&outside).unwrap();
            std::os::unix::fs::symlink(&outside, home.join("providers/escape")).unwrap();
            assert!(
                ensure_provider_paths_no_symlinks(&home, &["providers/escape/a.yaml".into()])
                    .is_err()
            );
        }

        let mut responses = Vec::new();
        for probe in oracle_probes {
            let r = daemon
                .handle(
                    HelperRequest::InstallCoreArchive {
                        version: "0.30.9".into(),
                        archive_path: probe.to_string_lossy().into(),
                        expected_sha256: meowoo_core_manager::compute_sha256_hex(b"hello"),
                        proxy_port: None,
                    },
                    &cancel,
                )
                .await;
            assert!(
                matches!(r, HelperResponse::Error { ref code, .. } if code == "untrusted_archive_origin"),
                "expected identical untrusted_archive_origin for {}, got {r:?}",
                probe.display()
            );
            responses.push(r);
        }
        for resp in &responses[1..] {
            assert_eq!(resp, &responses[0]);
        }
    }

    #[test]
    fn orphan_matching_requires_the_home_argument_with_an_exact_boundary() {
        let home = "/Library/Application Support/Example/home";
        assert!(cmdline_matches_helper_home(
            &format!("meow -d {home} -f config.yaml"),
            home
        ));
        assert!(cmdline_matches_helper_home(
            &format!("meow -d {home}\n"),
            home
        ));
        for cmd in [
            format!("meow -d {home}-other"),
            format!("meow -d {home} other -f config.yaml"),
            format!("other --file {home}"),
            format!("other -d {home}/sub"),
        ] {
            assert!(!cmdline_matches_helper_home(&cmd, home));
        }
    }

    #[test]
    fn codesign_team_id_parser_and_requirement_builder() {
        assert_eq!(
            parse_codesign_team_id("Identifier=app.meowoo.helper\nTeamIdentifier=not set\n"),
            None
        );
        assert_eq!(
            parse_codesign_team_id("Identifier=app.meowoo.helper\nTeamIdentifier=ABC1234567\n"),
            Some("ABC1234567".into())
        );
        assert_eq!(parse_codesign_team_id("TeamIdentifier=bad\"quote\n"), None);
        assert_eq!(
            build_peer_codesign_requirement("ABC1234567"),
            "anchor apple generic and certificate leaf[subject.OU] = \"ABC1234567\""
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn validate_config_privileged_passes_no_external_plugins_and_honors_timeout_and_cancel() {
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let cfg = tmp.path().join("cfg.yaml");
        fs::write(&cfg, "mixed-port: 7890\n").unwrap();

        let args_log = tmp.path().join("args.txt");
        let ok_script = tmp.path().join("fake-meow-ok");
        fs::write(
            &ok_script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nexit 0\n",
                args_log.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&ok_script, fs::Permissions::from_mode(0o755)).unwrap();

        let cancel = CancellationToken::new();
        validate_config_privileged(&ok_script, &home, &cfg, CONFIG_VALIDATE_TIMEOUT, &cancel)
            .await
            .expect("ok validator");
        let recorded = fs::read_to_string(&args_log).unwrap();
        assert!(
            recorded.lines().any(|l| l == "--no-external-plugins"),
            "expected --no-external-plugins in args: {recorded}"
        );

        let hang_script = tmp.path().join("fake-meow-hang");
        fs::write(&hang_script, "#!/bin/sh\nexec /bin/sleep 30\n").unwrap();
        fs::set_permissions(&hang_script, fs::Permissions::from_mode(0o755)).unwrap();
        let timeout_err = validate_config_privileged(
            &hang_script,
            &home,
            &cfg,
            Duration::from_millis(120),
            &cancel,
        )
        .await
        .expect_err("hanging validator must time out");
        assert!(timeout_err.contains("timed out"), "{timeout_err}");

        let cancel2 = CancellationToken::new();
        let cancel_trigger = cancel2.clone();
        tokio::spawn(async move {
            sleep(Duration::from_millis(80)).await;
            cancel_trigger.cancel();
        });
        let started = Instant::now();
        let cancel_err = validate_config_privileged(
            &hang_script,
            &home,
            &cfg,
            Duration::from_secs(10),
            &cancel2,
        )
        .await
        .expect_err("cancelled validator must abort");
        assert!(cancel_err.contains("shutdown"), "{cancel_err}");
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn refresh_running_state_clears_api_target_when_child_exits() {
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = tempfile::tempdir().unwrap();
        let mut daemon = HelperDaemon::new(tmp.path().join("root"), None);
        daemon.ensure_helper_runtime_layout().unwrap();

        let fast_exit = tmp.path().join("fast-exit");
        fs::write(&fast_exit, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&fast_exit, fs::Permissions::from_mode(0o755)).unwrap();

        let child = ManagedCore::spawn(&fast_exit, &daemon.dirs).unwrap();
        daemon.core = Some(RunningCore {
            child,
            mixed_port: None,
            tun_enabled: true,
        });
        *daemon.api_target.write().await = Some(Arc::new(InternalApiTarget {
            socket_path: daemon.dirs.control_sock.clone(),
            secret: "sec".into(),
        }));

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if !daemon.refresh_running_state().await {
                break;
            }
            sleep(Duration::from_millis(20)).await;
        }
        assert!(daemon.core.is_none());
        let status = daemon.status().await;
        assert!(!status.tun_enabled && !status.core_running && status.core_pid.is_none());
        assert!(
            daemon.api_target.read().await.is_none(),
            "api_target must be cleared when supervised child exits"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn startup_orphan_reaper_kills_matching_orphan_and_preserves_unrelated_process() {
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = tempfile::tempdir().unwrap();
        let home_dir = tmp.path().join("helper-root/home");
        fs::create_dir_all(&home_dir).unwrap();

        let orphan_script = tmp.path().join("fake-orphan-meow");
        let ready_marker = tmp.path().join("orphan-ready.marker");
        let sigterm_marker = tmp.path().join("orphan-sigterm.marker");
        fs::write(
            &orphan_script,
            format!(
                "#!/bin/sh\ntrap 'printf reaped > \"{}\"; exit 0' TERM\nprintf ready > \"{}\"\nwhile :; do /bin/sleep 0.05; done\n",
                sigterm_marker.display(),
                ready_marker.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&orphan_script, fs::Permissions::from_mode(0o755)).unwrap();

        let mut orphan = std::process::Command::new(&orphan_script)
            .args(["-d", &home_dir.to_string_lossy()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let wait_ready = Instant::now() + Duration::from_secs(3);
        while !ready_marker.exists() && Instant::now() < wait_ready {
            sleep(Duration::from_millis(10)).await;
        }
        assert!(
            ready_marker.exists(),
            "orphan script failed to arm SIGTERM trap"
        );
        let pid_file = home_dir.join("meow.pid");
        fs::write(&pid_file, orphan.id().to_string()).unwrap();

        reap_verified_orphan_pid_file(&pid_file, &home_dir).await;
        let status = orphan.wait().unwrap();
        assert!(status.success(), "orphan should exit cleanly on SIGTERM");
        assert_eq!(fs::read_to_string(&sigterm_marker).unwrap(), "reaped");
        assert!(!pid_file.exists());

        let mut unrelated = std::process::Command::new("/bin/sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        fs::write(&pid_file, unrelated.id().to_string()).unwrap();
        reap_verified_orphan_pid_file(&pid_file, &home_dir).await;
        assert!(
            unrelated.try_wait().unwrap().is_none(),
            "unrelated process must NOT be signaled by orphan reaper"
        );
        let _ = unrelated.kill();
        let _ = unrelated.wait();
    }

    #[test]
    fn runtime_directory_links_and_shared_writable_cores_are_refused() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let external = tmp.path().join("outside");
        fs::create_dir(&external).unwrap();
        fs::set_permissions(&external, fs::Permissions::from_mode(0o700)).unwrap();
        let core = external.join("meow");
        let daemon = HelperDaemon::new(root.clone(), Some(core.clone()));
        symlink(&external, &root).unwrap();
        assert!(daemon.ensure_runtime_directories().is_err());
        assert!(!external.join("run").exists());
        fs::remove_file(&root).unwrap();
        fs::create_dir(&root).unwrap();
        symlink(&external, &daemon.run_dir).unwrap();
        assert!(daemon.ensure_runtime_directories().is_err());
        assert_eq!(
            fs::metadata(&external).unwrap().permissions().mode() & 0o777,
            0o700
        );
        fs::write(&core, b"fixture").unwrap();
        fs::set_permissions(&core, fs::Permissions::from_mode(0o775)).unwrap();
        assert!(daemon.resolve_trusted_core().is_err());
        fs::set_permissions(&core, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(daemon.resolve_trusted_core().unwrap(), core);
        fs::set_permissions(&external, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(daemon.resolve_trusted_core().is_err());
    }

    #[tokio::test]
    async fn rollback_survives_helper_restart_and_rejects_symlink_backups() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("bundled");
        fs::create_dir(&dir).unwrap();
        let current = dir.join("meow");
        let previous = dir.join("meow.previous");
        fs::write(&current, b"candidate").unwrap();
        let mut daemon = HelperDaemon::new(tmp.path().into(), Some(current.clone()));
        std::os::unix::fs::symlink(&current, &previous).unwrap();
        assert!(daemon.restore_previous_core().is_err());
        fs::remove_file(&previous).unwrap();
        fs::write(&previous, b"last-good").unwrap();
        let result = daemon
            .handle(HelperRequest::RollbackCore, &CancellationToken::new())
            .await;
        assert!(matches!(result, HelperResponse::Ok { .. }));
        drop(daemon);
        let mut restarted = HelperDaemon::new(tmp.path().into(), Some(current.clone()));
        assert!(matches!(
            restarted
                .handle(HelperRequest::RollbackCore, &CancellationToken::new())
                .await,
            HelperResponse::Ok { .. }
        ));
        assert_eq!(fs::read(current).unwrap(), b"last-good");
        assert!(!previous.with_added_extension("restoring").exists());
    }

    #[test]
    fn installer_rollback_restores_active_store_pointer_before_bundled_fallback() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("bundled");
        fs::create_dir(&dir).unwrap();
        let target = dir.join("meow");
        fs::write(&target, b"candidate").unwrap();
        fs::write(dir.join("meow.previous"), b"unused").unwrap();
        let daemon = HelperDaemon::new(tmp.path().into(), Some(target.clone()));
        let existing = daemon.store.binary_path_for_version("0.31.1");
        fs::create_dir_all(existing.parent().unwrap()).unwrap();
        fs::write(&existing, b"known-good").unwrap();
        fs::write(
            dir.join("current.previous.json"),
            br#"{"version":"0.31.1","sha256":"aa","previous":"0.30.0"}"#,
        )
        .unwrap();
        assert_eq!(daemon.resolve_trusted_core().unwrap(), target);
        daemon.restore_previous_core().unwrap();
        assert_eq!(daemon.resolve_trusted_core().unwrap(), existing);
        drop(daemon);
        let daemon = HelperDaemon::new(tmp.path().into(), Some(target));
        daemon.restore_previous_core().unwrap();
        assert_eq!(daemon.resolve_trusted_core().unwrap(), existing);
        fs::remove_file(existing).unwrap();
        assert_eq!(
            fs::read(daemon.resolve_trusted_core().unwrap()).unwrap(),
            b"unused"
        );
    }

    #[tokio::test]
    async fn rollback_to_legacy_uppercase_core_is_resolved_by_resolve_trusted_core() {
        let tmp = tempfile::tempdir().unwrap();
        let mut daemon = HelperDaemon::new(tmp.path().join("root"), None);
        daemon.ensure_helper_runtime_layout().unwrap();

        let legacy_ver = "Prerelease-Alpha-0123456789abcdef";
        let legacy_dir = daemon.dirs.cores_dir.join(legacy_ver);
        fs::create_dir_all(&legacy_dir).unwrap();
        let legacy_bin = legacy_dir.join("meow");
        fs::write(&legacy_bin, b"legacy-helper-core").unwrap();

        let current_dir = daemon.dirs.cores_dir.join("0.31.3");
        fs::create_dir_all(&current_dir).unwrap();
        let current_bin = current_dir.join("meow");
        fs::write(&current_bin, b"current-313").unwrap();

        let ptr_bytes = serde_json::to_vec_pretty(&meowoo_core_manager::CurrentCorePointer {
            version: "0.31.3".to_string(),
            sha256: meowoo_core_manager::compute_sha256_hex(b"current-313"),
            previous: Some(legacy_ver.to_string()),
        })
        .unwrap();
        meowoo_core_manager::atomic_write_public(&daemon.dirs.current_json, &ptr_bytes).unwrap();

        let cancel = CancellationToken::new();
        let resp = daemon.handle(HelperRequest::RollbackCore, &cancel).await;
        assert!(
            matches!(
                resp,
                HelperResponse::Ok { ref status } if status.core_version.as_deref() == Some(legacy_ver)
            ),
            "expected Ok rollback to {legacy_ver}, got {resp:?}"
        );

        let resolved = daemon
            .resolve_trusted_core()
            .expect("resolve_trusted_core must find rolled-back legacy uppercase core");
        assert_eq!(resolved, legacy_bin);
        assert_eq!(fs::read(&resolved).unwrap(), b"legacy-helper-core");

        let bundled = tmp.path().join("bundled-meow");
        fs::write(&bundled, b"bundled-core").unwrap();
        let daemon_with_bundled = HelperDaemon::new(tmp.path().join("root"), Some(bundled));
        assert_eq!(
            daemon_with_bundled.resolve_trusted_core().unwrap(),
            legacy_bin
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn probe_version_privileged_parses_alpha_build_and_honors_timeout_and_cancel() {
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = tempfile::tempdir().unwrap();
        let alpha_script = tmp.path().join("fake-meow-alpha");
        fs::write(
            &alpha_script,
            "#!/bin/sh\nif [ \"$1\" = \"-v\" ]; then echo 'Meow Meta 0.31.3-alpha+d0ab7e4 darwin arm64'; exit 0; fi\nexit 1\n",
        )
        .unwrap();
        fs::set_permissions(&alpha_script, fs::Permissions::from_mode(0o755)).unwrap();

        let cancel = CancellationToken::new();
        let parsed = probe_version_privileged(&alpha_script, VERSION_PROBE_TIMEOUT, &cancel)
            .await
            .expect("parse alpha -v");
        assert_eq!(parsed.to_string(), "0.31.3-alpha+d0ab7e4");
        assert_eq!(
            CoreVersion::reconcile_live_version("v0.31.3", Some(&parsed)),
            "0.31.3-alpha+d0ab7e4"
        );

        let hang_script = tmp.path().join("fake-meow-hang");
        fs::write(&hang_script, "#!/bin/sh\nexec /bin/sleep 30\n").unwrap();
        fs::set_permissions(&hang_script, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            probe_version_privileged(&hang_script, Duration::from_millis(80), &cancel).await,
            None
        );

        let cancel2 = CancellationToken::new();
        let trigger = cancel2.clone();
        tokio::spawn(async move {
            sleep(Duration::from_millis(60)).await;
            trigger.cancel();
        });
        let started = Instant::now();
        assert_eq!(
            probe_version_privileged(&hang_script, Duration::from_secs(10), &cancel2).await,
            None
        );
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn socket_guards_clean_partial_binds_and_preserve_path_replacements() {
        let tmp = tempfile::tempdir().unwrap();
        let control = tmp.path().join("control");
        let api = tmp.path().join("api");
        fs::write(&api, b"protected").unwrap();
        let bind_pair = || -> io::Result<_> {
            let first = bind_helper_socket(control.clone(), None)?;
            let second = bind_helper_socket(api.clone(), None)?;
            Ok((first, second))
        };
        assert!(bind_pair().is_err());
        assert!(!control.exists());
        assert_eq!(fs::read(&api).unwrap(), b"protected");

        for link in [false, true] {
            let (listener, guard) = bind_helper_socket(control.clone(), None).unwrap();
            fs::remove_file(&control).unwrap();
            if link {
                std::os::unix::fs::symlink(&api, &control).unwrap();
            } else {
                fs::write(&control, b"protected").unwrap();
            }
            drop(guard);
            assert_eq!(fs::symlink_metadata(&control).unwrap().is_symlink(), link);
            assert_eq!(fs::read(&control).unwrap(), b"protected");
            drop(listener);
            fs::remove_file(&control).unwrap();
        }
    }

    #[tokio::test]
    async fn frame_write_keeps_byte_order_and_reports_timeout_and_disconnect() {
        let (mut writer, mut reader) = tokio::io::duplex(4);
        let frame = write_frame(&mut writer, &[b"hdr", b"", b"body"]);
        let result = timed_io(Duration::from_millis(20), frame).await;
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        let mut bytes = [0; 4];
        reader.read_exact(&mut bytes).await.unwrap();
        assert_eq!(&bytes, b"hdrb");
        drop(reader);
        let frame = write_frame(&mut writer, &[b"other"]);
        let result = timed_io(Duration::from_secs(1), frame).await;
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::BrokenPipe);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn helper_socket_never_removes_non_sockets_and_rebinds_stale_sockets_privately() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        let tmp = tempfile::tempdir().unwrap();
        let regular = tmp.path().join("file");
        let link = tmp.path().join("link");
        fs::write(&regular, b"protected").unwrap();
        symlink(&regular, &link).unwrap();
        for path in [&regular, &link] {
            assert!(bind_helper_socket(path.clone(), None).is_err());
        }
        assert_eq!(fs::read(&regular).unwrap(), b"protected");
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        let socket = tmp.path().join("sock");
        for _ in 0..2 {
            drop(UnixListener::bind(&socket).unwrap());
            let (_listener, bound) = bind_helper_socket(socket.clone(), None).unwrap();
            assert_eq!(
                fs::metadata(&socket).unwrap().permissions().mode() & 0o777,
                0o600
            );
            drop(bound);
            assert!(!socket.exists());
        }
    }
}
