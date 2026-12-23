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
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use api_proxy::InternalApiTarget;
use meowoo_core_client::{ControlEndpoint, CoreClient};
use meowoo_core_manager::CoreStore;
use meowoo_core_manager::paths::{AppDirs, atomic_write_private};
use meowoo_core_manager::process::{ManagedCore, ensure_secret_file, health_check};
use meowoo_helper_proto::{
    HelperRequest, HelperResponse, HelperStatus, PROTOCOL_VERSION, decode_request, encode_response,
    verify_and_canonicalize_privileged_config,
};
use meowoo_model::{CompatibilityStatus, CoreVersion};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::process::Command as AsyncCommand;
use tokio::sync::{Mutex, RwLock, Semaphore};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

const DEFAULT_SOCKET_PATH: &str = "/var/run/meowoo-helper.sock";
const DEFAULT_ROOT_DIR: &str = "/Library/Application Support/MeowooHelper";
const MAX_REQUEST_LINE_BYTES: usize = 8 * 1024 * 1024;
const MAX_CONCURRENT_CONTROL_CONNS: usize = 32;
const CONTROL_SOCKET_WAIT_TIMEOUT: Duration = Duration::from_secs(20);
const HEALTH_CHECK_TIMEOUT: Duration = Duration::from_secs(10);
const VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const CONFIG_VALIDATE_TIMEOUT: Duration = Duration::from_secs(15);
const CONTROL_READ_TIMEOUT: Duration = Duration::from_secs(15);
const CONTROL_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(75);
const ORPHAN_STOP_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const SHUTDOWN_LOCK_WAIT_TIMEOUT: Duration = Duration::from_secs(7);
#[cfg(target_os = "macos")]
const PEER_CODESIGN_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone, Debug, PartialEq, Eq)]
struct CliOptions {
    socket_path: PathBuf,
    root_dir: PathBuf,
    bundled_core: Option<PathBuf>,
    allow_uid: Option<u32>,
    show_version: bool,
    wait_ready: bool,
}

impl CliOptions {
    fn parse<I, S>(args: I) -> Result<Self, String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut iter = args.into_iter();
        let mut opts = Self {
            socket_path: PathBuf::from(DEFAULT_SOCKET_PATH),
            root_dir: PathBuf::from(DEFAULT_ROOT_DIR),
            bundled_core: None,
            allow_uid: None,
            show_version: false,
            wait_ready: false,
        };
        while let Some(raw) = iter.next() {
            let arg = raw.as_ref().to_string_lossy();
            match arg.as_ref() {
                "--socket" => {
                    let val = iter
                        .next()
                        .ok_or_else(|| "--socket requires a path argument".to_string())?;
                    opts.socket_path = PathBuf::from(val.as_ref());
                }
                "--root" => {
                    let val = iter
                        .next()
                        .ok_or_else(|| "--root requires a directory argument".to_string())?;
                    opts.root_dir = PathBuf::from(val.as_ref());
                }
                "--core" => {
                    let val = iter
                        .next()
                        .ok_or_else(|| "--core requires a binary path argument".to_string())?;
                    opts.bundled_core = Some(PathBuf::from(val.as_ref()));
                }
                "--allow-uid" => {
                    let val = iter
                        .next()
                        .ok_or_else(|| "--allow-uid requires a numeric UID".to_string())?;
                    let s = val.as_ref().to_string_lossy();
                    let uid = s
                        .trim()
                        .parse::<u32>()
                        .map_err(|_| format!("invalid --allow-uid '{s}'"))?;
                    opts.allow_uid = Some(uid);
                }
                "-V" | "--version" => {
                    opts.show_version = true;
                }
                "--wait-ready" => opts.wait_ready = true,
                other => {
                    return Err(format!("unknown argument: {other}"));
                }
            }
        }
        Ok(opts)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RunningCoreMeta {
    binary: PathBuf,
    mixed_port: Option<u16>,
}

pub struct HelperDaemon {
    dirs: AppDirs,
    internal_dir: PathBuf,
    run_dir: PathBuf,
    api_socket_path: PathBuf,
    api_target: Arc<RwLock<Option<InternalApiTarget>>>,
    store: CoreStore,
    bundled_core: Option<PathBuf>,
    core: Option<ManagedCore>,
    running_meta: Option<RunningCoreMeta>,
    tun_enabled: bool,
    core_version: Option<String>,
    restart_count: u64,
    gave_up: bool,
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
        let store = CoreStore::new(dirs.clone(), bundled_core.clone());
        Self {
            dirs,
            internal_dir,
            run_dir,
            api_socket_path,
            api_target: Arc::new(RwLock::new(None)),
            store,
            bundled_core,
            core: None,
            running_meta: None,
            tun_enabled: false,
            core_version: None,
            restart_count: 0,
            gave_up: false,
        }
    }

    #[cfg(unix)]
    fn api_proxy_setup(&self) -> (PathBuf, PathBuf, Arc<RwLock<Option<InternalApiTarget>>>) {
        (
            self.run_dir.clone(),
            self.api_socket_path.clone(),
            Arc::clone(&self.api_target),
        )
    }

    async fn refresh_running_state(&mut self) -> bool {
        let exited = match &mut self.core {
            Some(c) => !matches!(c.try_wait(), Ok(None)),
            None => false,
        };
        if exited {
            self.core = None;
            self.running_meta = None;
            self.tun_enabled = false;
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
            core_pid: self.core.as_ref().and_then(ManagedCore::pid),
            tun_enabled: self.tun_enabled && running,
            restart_count: self.restart_count,
            gave_up: self.gave_up,
            control_socket_path: Some(self.api_socket_path.to_string_lossy().into_owned()),
        }
    }

    pub async fn stop_core(&mut self) {
        *self.api_target.write().await = None;
        if let Some(mut c) = self.core.take() {
            c.stop_gracefully().await;
        }
        self.running_meta = None;
        self.tun_enabled = false;
    }

    /// Gracefully reaps any stale orphan `meow` process recorded in `<root>/home/meow.pid`
    /// (or legacy `<root>/meow.pid`) before serving requests, verifying process identity first.
    pub async fn reap_orphan_core_on_startup(&mut self) {
        let legacy_pid_file = self.dirs.root.join("meow.pid");
        let pid_files = [self.dirs.pid_file.clone(), legacy_pid_file];
        for pid_path in pid_files {
            reap_verified_orphan_pid_file(&pid_path, &self.dirs.home_dir).await;
        }
        remove_stale_socket_if_socket(&self.dirs.control_sock);
    }

    pub async fn handle(
        &mut self,
        request: HelperRequest,
        cancel: &CancellationToken,
    ) -> HelperResponse {
        match request {
            HelperRequest::Ping | HelperRequest::Status => HelperResponse::Ok {
                status: self.status().await,
            },
            HelperRequest::InstallCoreArchive {
                version,
                archive_path,
                expected_sha256: _,
                proxy_port: _,
            } => self.install_archive(&version, Path::new(&archive_path)),
            HelperRequest::ApplyCore {
                config_yaml,
                tun_enabled,
            } => self.apply_core(&config_yaml, tun_enabled, cancel).await,
            HelperRequest::RollbackCore => match self.restore_previous_core() {
                Ok(()) => {
                    self.stop_core().await;
                    self.core_version = self
                        .store
                        .read_pointer()
                        .ok()
                        .flatten()
                        .map(|ptr| ptr.version);
                    HelperResponse::Ok {
                        status: self.status().await,
                    }
                }
                Err(e) => err("rollback_failed", e),
            },
            HelperRequest::StopCore => {
                self.stop_core().await;
                HelperResponse::Ok {
                    status: self.status().await,
                }
            }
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
            let has_pointer = fs::symlink_metadata(&pointer).is_ok_and(|m| m.is_file());
            let has_previous = fs::symlink_metadata(&previous).is_ok_and(|m| m.is_file());
            if has_pointer || (has_previous && !self.dirs.current_json.exists()) {
                if has_previous {
                    restore_backup_link(&previous, &target).map_err(|e| format!("{e}"))?;
                }
                if has_pointer {
                    restore_backup_link(&pointer, &self.dirs.current_json)
                        .map_err(|e| format!("{e}"))?;
                }
                return Ok(());
            }
        }
        self.store
            .rollback()
            .map(|_| ())
            .map_err(|e| format!("{e}"))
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
            && let Ok(meta) = fs::symlink_metadata(&p)
            && !meta.file_type().is_symlink()
            && meta.file_type().is_file()
        {
            return Ok(p);
        }
        if let Some(bundled) = &self.bundled_core
            && let Ok(meta) = fs::symlink_metadata(bundled)
            && !meta.file_type().is_symlink()
            && meta.file_type().is_file()
        {
            return Ok(bundled.clone());
        }
        Err("no trusted meow core binary installed in helper store".into())
    }

    // Fail closed without filesystem I/O so root `lstat` cannot act as an existence oracle.
    fn install_archive(&self, version: &str, archive_path: &Path) -> HelperResponse {
        let Ok(parsed_ver) = version.parse::<CoreVersion>() else {
            return err("invalid_version", format!("invalid version: {version}"));
        };
        if parsed_ver.compatibility() == CompatibilityStatus::BelowMinimum {
            return err(
                "version_floor",
                format!("refused version {version}: below bundled floor"),
            );
        }
        if let Err(msg) = validate_abs_no_parent_dir(archive_path, "archive_path") {
            return err("unsafe_archive", msg);
        }
        err(
            "untrusted_archive_origin",
            "refused to unpack or execute unverified caller archive as root; reinstall/upgrade helper with administrator authorization to update the privileged core".into(),
        )
    }

    fn ensure_helper_runtime_layout(&self) -> Result<String, String> {
        let runtime_dirs = [
            &self.dirs.root,
            &self.run_dir,
            &self.internal_dir,
            &self.dirs.home_dir,
            &self.dirs.cores_dir,
            &self.dirs.profiles_dir,
            &self.dirs.logs_dir,
        ];
        for dir in runtime_dirs {
            match fs::symlink_metadata(dir) {
                Ok(meta) if meta.file_type().is_symlink() || !meta.file_type().is_dir() => {
                    return Err(format!(
                        "refused symlink or non-directory runtime path {}",
                        dir.display()
                    ));
                }
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(format!("stat runtime dir {}: {e}", dir.display()));
                }
            }
        }
        self.dirs.ensure_layout().map_err(|e| e.to_string())?;
        fs::create_dir_all(&self.internal_dir).map_err(|e| e.to_string())?;
        fs::create_dir_all(&self.run_dir).map_err(|e| e.to_string())?;
        for dir in runtime_dirs {
            let meta = fs::symlink_metadata(dir)
                .map_err(|e| format!("stat runtime dir {}: {e}", dir.display()))?;
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(format!(
                    "refused symlink or non-directory runtime path {}",
                    dir.display()
                ));
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            // `0755` on root-owned `<root>` and `<root>/run/` allows `allow-uid` to traverse ONLY
            // to the `0600` allowlisting API proxy socket `<root>/run/api.sock`, while forbidding
            // non-root creation/renaming/symlinks. All sensitive subdirectories (`priv/`, `home/`,
            // `cores/`, `profiles/`, `logs/`) stay strictly `0700` owner-only.
            fs::set_permissions(&self.dirs.root, fs::Permissions::from_mode(0o755))
                .map_err(|e| e.to_string())?;
            fs::set_permissions(&self.run_dir, fs::Permissions::from_mode(0o755))
                .map_err(|e| e.to_string())?;
            for private_dir in [
                &self.internal_dir,
                &self.dirs.home_dir,
                &self.dirs.cores_dir,
                &self.dirs.profiles_dir,
                &self.dirs.logs_dir,
            ] {
                fs::set_permissions(private_dir, fs::Permissions::from_mode(0o700))
                    .map_err(|e| e.to_string())?;
            }
        }
        ensure_secret_file(&self.dirs).map_err(|e| e.to_string())
    }

    async fn apply_core(
        &mut self,
        config_yaml: &str,
        tun_enabled: bool,
        cancel: &CancellationToken,
    ) -> HelperResponse {
        if cancel.is_cancelled() {
            return err("shutting_down", "helper daemon is shutting down".into());
        }
        let verified = match verify_and_canonicalize_privileged_config(config_yaml) {
            Ok(v) => v,
            Err(msg) => return err("config_policy_rejected", msg),
        };
        if verified.tun_enabled != tun_enabled {
            return err(
                "config_policy_rejected",
                format!(
                    "tun_enabled flag ({tun_enabled}) does not match YAML tun.enable ({})",
                    verified.tun_enabled
                ),
            );
        }

        let secret = match self.ensure_helper_runtime_layout() {
            Ok(s) => s,
            Err(msg) => return err("layout_failed", msg),
        };
        if let Err(msg) =
            ensure_provider_paths_no_symlinks(&self.dirs.home_dir, &verified.provider_paths)
        {
            return err("config_policy_rejected", msg);
        }
        let binary = match self.resolve_trusted_core() {
            Ok(b) => b,
            Err(msg) => return err("core_missing", msg),
        };

        let candidate_path = self.internal_dir.join("config.candidate.yaml");
        if let Err(e) = atomic_write_private(&candidate_path, verified.canonical_yaml.as_bytes()) {
            return err("write_config_failed", e.to_string());
        }
        let check_res =
            validate_config_privileged(&binary, &self.dirs.home_dir, &candidate_path, cancel).await;
        let _ = fs::remove_file(&candidate_path);
        if let Err(e) = check_res {
            if cancel.is_cancelled() {
                return err("shutting_down", e);
            }
            return err("config_invalid", e);
        }
        if cancel.is_cancelled() {
            return err("shutting_down", "helper daemon is shutting down".into());
        }

        let mixed_port = verified.mixed_port;
        let desired_meta = RunningCoreMeta {
            binary: binary.clone(),
            mixed_port,
        };

        let control_socket_path = self.dirs.control_sock.clone();

        // The core only reads its secret at startup.
        if self.refresh_running_state().await
            && self.running_meta.as_ref() == Some(&desired_meta)
            && self
                .api_target
                .read()
                .await
                .as_ref()
                .is_some_and(|target| target.secret == secret)
        {
            let client = CoreClient::new(ControlEndpoint::Unix(control_socket_path), Some(secret));
            let reload_res = tokio::select! {
                _ = cancel.cancelled() => {
                    return err("shutting_down", "helper daemon is shutting down".into());
                }
                res = client.reload_config_yaml(&verified.canonical_yaml) => res,
            };
            if let Err(e) = reload_res {
                let msg = e.to_string();
                let code = classify_tun_apply_error(tun_enabled, &msg);
                warn!(code, error = %msg, "helper hot-reload failed; keeping existing core intact");
                return err(code, msg);
            }
            let cfg_res = tokio::select! {
                _ = cancel.cancelled() => {
                    return err("shutting_down", "helper daemon is shutting down".into());
                }
                res = client.configs() => res,
            };
            match cfg_res {
                Ok(cfg) if cfg.tun_enable == tun_enabled => {}
                Ok(cfg) => {
                    let msg = if tun_enabled {
                        "内核热重载后 TUN 未处于运行状态（可能权限不足或被其他 VPN 占用）"
                            .to_string()
                    } else {
                        format!(
                            "内核热重载后 TUN 状态仍为 {}，未能按预期关闭",
                            cfg.tun_enable
                        )
                    };
                    return err("tun_apply_failed", msg);
                }
                Err(e) => {
                    return err(
                        "tun_apply_failed",
                        format!("热重载后无法确认 TUN 状态: {e}"),
                    );
                }
            }
            if let Err(e) =
                atomic_write_private(&self.dirs.config_yaml, verified.canonical_yaml.as_bytes())
            {
                return err("write_config_failed", e.to_string());
            }
            self.tun_enabled = tun_enabled;
            return HelperResponse::Ok {
                status: self.status().await,
            };
        }

        // Spawn / restart path: stop any prior core gracefully (SIGTERM -> wait so `meow` cleans
        // up TUN routes & restores macOS DNS), then spawn and verify readiness.
        let binary_version = probe_version_privileged(&binary, cancel).await;
        if cancel.is_cancelled() {
            return err("shutting_down", "helper daemon is shutting down".into());
        }

        if self.core.is_some() {
            self.stop_core().await;
            self.restart_count = self.restart_count.saturating_add(1);
        }
        if cancel.is_cancelled() {
            return err("shutting_down", "helper daemon is shutting down".into());
        }

        if let Err(e) =
            atomic_write_private(&self.dirs.config_yaml, verified.canonical_yaml.as_bytes())
        {
            return err("write_config_failed", e.to_string());
        }

        let mut child =
            match ManagedCore::spawn_with_args(&binary, &self.dirs, &["--no-external-plugins"]) {
                Ok(c) => c,
                Err(e) => {
                    warn!(?mixed_port, tun_enabled, error = %e, "helper failed to spawn meow core");
                    return err("spawn_failed", e.to_string());
                }
            };

        if let Err(msg) = wait_for_control_socket(
            &mut child,
            &control_socket_path,
            CONTROL_SOCKET_WAIT_TIMEOUT,
            cancel,
        )
        .await
        {
            warn!(?mixed_port, tun_enabled, error = %msg, "helper control socket wait failed after spawn");
            child.stop_gracefully().await;
            let code = if cancel.is_cancelled() {
                "shutting_down"
            } else {
                "spawn_failed"
            };
            return err(code, msg);
        }
        // Keep `meow`'s raw internal control socket strictly `0600` owner-only inside `0700`
        // `<root>/priv/`; unprivileged callers only ever talk to `<root>/run/api.sock`.
        if let Err(msg) = harden_internal_control_socket(&control_socket_path) {
            child.stop_gracefully().await;
            return err("socket_permission_failed", msg);
        }

        let client = CoreClient::new(
            ControlEndpoint::Unix(control_socket_path.clone()),
            Some(secret.clone()),
        );
        let ready_ver = tokio::select! {
            _ = cancel.cancelled() => Err("helper daemon is shutting down".into()),
            res = async {
                match mixed_port {
                    Some(port) => health_check(&client, port, HEALTH_CHECK_TIMEOUT)
                        .await
                        .map_err(|e| e.to_string()),
                    None => wait_for_api_version(&client, HEALTH_CHECK_TIMEOUT).await,
                }
            } => res,
        };

        let live_version = match ready_ver {
            Ok(v) => v,
            Err(msg) => {
                warn!(?mixed_port, tun_enabled, error = %msg, "helper health check failed after spawn");
                child.stop_gracefully().await;
                let code = if cancel.is_cancelled() {
                    "shutting_down"
                } else {
                    "health_check_failed"
                };
                return err(code, msg);
            }
        };

        let effective_tun = tokio::select! {
            _ = cancel.cancelled() => {
                child.stop_gracefully().await;
                return err("shutting_down", "helper daemon is shutting down".into());
            }
            res = client.configs() => match res {
                Ok(cfg) => cfg.tun_enable,
                Err(_) => false,
            },
        };

        self.core = Some(child);
        self.running_meta = Some(desired_meta);
        self.core_version = Some(CoreVersion::reconcile_live_version(
            &live_version,
            binary_version.as_ref(),
        ));
        self.tun_enabled = effective_tun;
        *self.api_target.write().await = Some(InternalApiTarget {
            socket_path: control_socket_path,
            secret,
        });

        if effective_tun != tun_enabled {
            let msg = if tun_enabled {
                "内核已启动但 TUN 接口未能建立（可能权限不足或被其他 VPN 服务占用）".to_string()
            } else {
                format!("内核已启动但 TUN 状态为 {effective_tun}，与预期关闭不符")
            };
            warn!(
                ?mixed_port,
                tun_enabled,
                effective_tun,
                error = %msg,
                "helper core started but TUN state did not match requested state"
            );
            return err("tun_apply_failed", msg);
        }

        HelperResponse::Ok {
            status: self.status().await,
        }
    }
}

fn classify_tun_apply_error(tun_enabled: bool, msg: &str) -> &'static str {
    if !tun_enabled {
        return "reload_failed";
    }
    let lower = msg.to_ascii_lowercase();
    if lower.contains("busy")
        || lower.contains("in use")
        || lower.contains("already exists")
        || lower.contains("conflict")
        || lower.contains("other")
        || lower.contains("named `type: tun`")
    {
        "tun_blocked"
    } else {
        "tun_apply_failed"
    }
}

async fn probe_version_privileged(
    binary: &Path,
    cancel: &CancellationToken,
) -> Option<CoreVersion> {
    probe_version_privileged_with_timeout(binary, VERSION_PROBE_TIMEOUT, cancel).await
}

async fn probe_version_privileged_with_timeout(
    binary: &Path,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Option<CoreVersion> {
    let child = AsyncCommand::new(binary)
        .arg("-v")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .ok()?;

    let out = tokio::select! {
        _ = cancel.cancelled() => return None,
        res = tokio::time::timeout(timeout, child.wait_with_output()) => match res {
            Ok(Ok(o)) => o,
            Ok(Err(_)) | Err(_) => return None,
        },
    };
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    CoreVersion::parse_cli_output(&stdout)
}

async fn validate_config_privileged(
    binary: &Path,
    home: &Path,
    config: &Path,
    cancel: &CancellationToken,
) -> Result<(), String> {
    validate_config_privileged_with_timeout(binary, home, config, CONFIG_VALIDATE_TIMEOUT, cancel)
        .await
}

async fn validate_config_privileged_with_timeout(
    binary: &Path,
    home: &Path,
    config: &Path,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<(), String> {
    let child = AsyncCommand::new(binary)
        .arg("-t")
        .arg("--no-external-plugins")
        .arg("-d")
        .arg(home)
        .arg("-f")
        .arg(config)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("failed to spawn config validator: {e}"))?;

    let out = tokio::select! {
        _ = cancel.cancelled() => {
            return Err("config validation aborted due to helper shutdown".into());
        }
        res = tokio::time::timeout(timeout, child.wait_with_output()) => match res {
            Ok(Ok(o)) => o,
            Ok(Err(e)) => return Err(format!("config validation failed: {e}")),
            Err(_) => {
                return Err(format!(
                    "core config check (-t --no-external-plugins) timed out after {timeout:?}"
                ));
            }
        },
    };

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
        Err(format!("core config check (-t) failed: {msg}"))
    }
}

fn ensure_provider_paths_no_symlinks(
    home_dir: &Path,
    provider_paths: &[String],
) -> Result<(), String> {
    let check_not_symlink = |p: &Path| -> Result<(), String> {
        match fs::symlink_metadata(p) {
            Ok(meta) if meta.file_type().is_symlink() => Err(format!(
                "refused symlink inside helper provider path: {}",
                p.display()
            )),
            Ok(_) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("stat provider path {}: {e}", p.display())),
        }
    };

    check_not_symlink(&home_dir.join("providers"))?;
    for rel in provider_paths {
        let mut cur = home_dir.to_path_buf();
        for seg in rel.split('/') {
            if seg.is_empty() {
                continue;
            }
            cur.push(seg);
            check_not_symlink(&cur)?;
        }
    }
    Ok(())
}

fn remove_stale_socket_if_socket(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt as _;
        if let Ok(meta) = fs::symlink_metadata(path)
            && !meta.file_type().is_symlink()
            && meta.file_type().is_socket()
        {
            let _ = fs::remove_file(path);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

#[cfg(unix)]
async fn reap_verified_orphan_pid_file(pid_path: &Path, home_dir: &Path) {
    let Ok(meta) = fs::symlink_metadata(pid_path) else {
        return;
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        warn!(
            pid_file = %pid_path.display(),
            "refusing to read symlink or non-regular PID file during startup orphan cleanup"
        );
        return;
    }
    let Ok(raw) = fs::read_to_string(pid_path) else {
        return;
    };
    let Ok(pid) = raw.trim().parse::<u32>() else {
        let _ = fs::remove_file(pid_path);
        return;
    };
    if pid <= 1 || pid == std::process::id() {
        let _ = fs::remove_file(pid_path);
        return;
    }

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

    let ps_out = tokio::time::timeout(
        Duration::from_secs(2),
        AsyncCommand::new(ps_bin)
            .args(["-p", &pid.to_string(), "-o", "command="])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await;

    let cmdline = match ps_out {
        Ok(Ok(out)) if out.status.success() => {
            Some(String::from_utf8_lossy(&out.stdout).into_owned())
        }
        _ => None,
    };

    let home_str = home_dir.to_string_lossy();
    if let Some(cmd) = cmdline
        && cmdline_matches_helper_home(&cmd, home_str.as_ref())
    {
        info!(
            pid,
            home = %home_dir.display(),
            "gracefully reaping stale orphan meow core from previous helper run"
        );
        let _ = AsyncCommand::new(kill_bin)
            .args(["-TERM", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;

        let deadline = Instant::now() + ORPHAN_STOP_WAIT_TIMEOUT;
        let mut exited = false;
        while Instant::now() < deadline {
            let state_out = AsyncCommand::new(ps_bin)
                .args(["-p", &pid.to_string(), "-o", "state="])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .output()
                .await;
            let still_running = match state_out {
                Ok(out) if out.status.success() => {
                    let st = String::from_utf8_lossy(&out.stdout);
                    let trimmed = st.trim();
                    !trimmed.is_empty() && !trimmed.starts_with('Z')
                }
                _ => false,
            };
            if !still_running {
                exited = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        if !exited {
            warn!(
                pid,
                "stale orphan meow core did not exit after SIGTERM; sending SIGKILL"
            );
            let _ = AsyncCommand::new(kill_bin)
                .args(["-KILL", &pid.to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
        }
    }

    let _ = fs::remove_file(pid_path);
}

#[cfg(not(unix))]
async fn reap_verified_orphan_pid_file(_pid_path: &Path, _home_dir: &Path) {}

#[must_use]
fn cmdline_matches_helper_home(cmdline: &str, home_dir: &str) -> bool {
    !home_dir.is_empty() && cmdline.contains(home_dir)
}

async fn wait_for_control_socket(
    child: &mut ManagedCore,
    socket_path: &Path,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    let mut retry = Duration::from_millis(5);
    while Instant::now() < deadline {
        if cancel.is_cancelled() {
            return Err("helper daemon is shutting down".into());
        }
        if socket_path.exists() {
            return Ok(());
        }
        if let Ok(Some(status)) = child.try_wait() {
            return Err(format!("meow exited prematurely ({status})"));
        }
        tokio::select! {
            _ = cancel.cancelled() => return Err("helper daemon is shutting down".into()),
            _ = tokio::time::sleep(retry) => retry = (retry * 2).min(Duration::from_millis(25)),
        }
    }
    Err(format!(
        "timed out waiting for control socket {}",
        socket_path.display()
    ))
}

async fn wait_for_api_version(client: &CoreClient, timeout: Duration) -> Result<String, String> {
    let deadline = Instant::now() + timeout;
    let mut last_err = "timed out waiting for core /version".to_string();
    while Instant::now() < deadline {
        match client.version().await {
            Ok(info) => return Ok(info.version),
            Err(e) => last_err = e.to_string(),
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
    Err(last_err)
}

#[cfg(unix)]
fn grant_socket_access(socket_path: &Path, allow_uid: Option<u32>) -> Result<(), String> {
    use std::os::unix::fs::{FileTypeExt as _, PermissionsExt as _};
    let meta = fs::symlink_metadata(socket_path)
        .map_err(|e| format!("stat socket {}: {e}", socket_path.display()))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_socket() {
        return Err(format!("refused non-socket path {}", socket_path.display()));
    }
    fs::set_permissions(socket_path, fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("chmod socket {}: {e}", socket_path.display()))?;
    if let Some(uid) = allow_uid {
        match std::os::unix::fs::lchown(socket_path, Some(uid), None) {
            Ok(()) => {
                debug!(
                    socket = %socket_path.display(),
                    uid,
                    "granted 0600 socket ownership to allowed UID"
                );
            }
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                debug!(
                    socket = %socket_path.display(),
                    uid,
                    "skipping socket lchown while running unprivileged"
                );
            }
            Err(e) => {
                return Err(format!(
                    "lchown socket {} to uid {uid}: {e}",
                    socket_path.display()
                ));
            }
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn grant_socket_access(_socket_path: &Path, _allow_uid: Option<u32>) -> Result<(), String> {
    Ok(())
}

#[cfg(unix)]
fn harden_internal_control_socket(socket_path: &Path) -> Result<(), String> {
    use std::os::unix::fs::{FileTypeExt as _, PermissionsExt as _};
    let meta = fs::symlink_metadata(socket_path)
        .map_err(|e| format!("stat internal socket {}: {e}", socket_path.display()))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_socket() {
        return Err(format!("refused non-socket path {}", socket_path.display()));
    }
    fs::set_permissions(socket_path, fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("chmod internal socket {}: {e}", socket_path.display()))
}

#[cfg(not(unix))]
fn harden_internal_control_socket(_socket_path: &Path) -> Result<(), String> {
    Ok(())
}

fn validate_abs_no_parent_dir(path: &Path, field: &str) -> Result<(), String> {
    if !path.is_absolute() {
        return Err(format!("{field} must be an absolute path"));
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(format!("{field} must not contain '..'"));
    }
    Ok(())
}

/// Enforces the privileged root boundary on any config the helper runs.
pub fn verify_privileged_config(config_yaml: &str) -> Result<(), String> {
    verify_and_canonicalize_privileged_config(config_yaml).map(|_| ())
}

#[must_use]
pub fn is_peer_uid_authorized(peer_uid: u32, allow_uid: Option<u32>, own_uid: Option<u32>) -> bool {
    if peer_uid == 0 {
        return true;
    }
    match allow_uid {
        Some(allowed) => peer_uid == allowed,
        None => own_uid.is_some_and(|u| peer_uid == u),
    }
}

#[must_use]
fn parse_codesign_team_id(codesign_stderr: &str) -> Option<String> {
    for line in codesign_stderr.lines() {
        if let Some(raw) = line.strip_prefix("TeamIdentifier=") {
            let trimmed = raw.trim();
            if !trimmed.is_empty()
                && !trimmed.eq_ignore_ascii_case("not set")
                && trimmed.len() <= 32
                && trimmed.chars().all(|c| c.is_ascii_alphanumeric())
            {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

#[must_use]
fn build_peer_codesign_requirement(team_id: &str) -> String {
    format!("anchor apple generic and certificate leaf[subject.OU] = \"{team_id}\"")
}

#[cfg(target_os = "macos")]
fn detect_own_codesign_team_id() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    let out = std::process::Command::new("/usr/bin/codesign")
        .args(["-dv", "--verbose=4"])
        .arg(&exe)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    parse_codesign_team_id(&stderr)
}

#[cfg(not(target_os = "macos"))]
fn detect_own_codesign_team_id() -> Option<String> {
    None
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
    pub(crate) fn new(allow_uid: Option<u32>, own_uid: Option<u32>) -> Self {
        let required_team_id = if cfg!(debug_assertions) {
            None
        } else {
            detect_own_codesign_team_id()
        };
        Self {
            allow_uid,
            own_uid,
            required_team_id,
        }
    }

    #[must_use]
    pub(crate) fn allow_uid(&self) -> Option<u32> {
        self.allow_uid
    }

    #[cfg(unix)]
    pub(crate) async fn authorize_unix_stream(
        &self,
        stream: &tokio::net::UnixStream,
    ) -> Result<(), String> {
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
            let out = tokio::time::timeout(
                PEER_CODESIGN_TIMEOUT,
                AsyncCommand::new("/usr/bin/codesign")
                    .args(["--verify", "--strict", "-R", &req, &peer_path])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::piped())
                    .kill_on_drop(true)
                    .output(),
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

#[cfg(unix)]
fn own_uid_from_socket(socket_path: &Path) -> Option<u32> {
    use std::os::unix::fs::MetadataExt as _;
    fs::symlink_metadata(socket_path).ok().map(|m| m.uid())
}

#[cfg(unix)]
async fn write_control_response<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    resp: &HelperResponse,
) -> io::Result<()> {
    let encoded = encode_response(resp).map_err(io::Error::other)?;
    let write_fut = async {
        writer.write_all(&encoded).await?;
        writer.flush().await
    };
    tokio::time::timeout(CONTROL_WRITE_TIMEOUT, write_fut)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "control response write timed out"))?
}

#[cfg(unix)]
async fn read_bounded_line<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    out: &mut Vec<u8>,
    max_bytes: usize,
) -> io::Result<usize> {
    out.clear();
    let mut total = 0;
    loop {
        let buf = reader.fill_buf().await?;
        if buf.is_empty() {
            return Ok(total);
        }
        let (take, done) = match buf.iter().position(|&b| b == b'\n') {
            Some(idx) => (idx + 1, true),
            None => (buf.len(), false),
        };
        if total + take > max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "request line exceeded maximum frame size",
            ));
        }
        out.extend_from_slice(&buf[..take]);
        reader.consume(take);
        total += take;
        if done {
            return Ok(total);
        }
    }
}

#[cfg(unix)]
async fn finish_peer_rejection(stream: &mut tokio::net::UnixStream) {
    // Let an in-flight request reach the socket so the client sees the rejection instead of EPIPE.
    let mut discard = [0; 512];
    let _ = tokio::time::timeout(
        Duration::from_millis(200),
        tokio::io::AsyncReadExt::read(stream, &mut discard),
    )
    .await;
}

#[cfg(unix)]
async fn handle_control_connection(
    mut stream: tokio::net::UnixStream,
    peer_auth: Arc<PeerAuthPolicy>,
    daemon: Arc<Mutex<HelperDaemon>>,
    cancel: CancellationToken,
) {
    if let Err(reason) = peer_auth.authorize_unix_stream(&stream).await {
        warn!(reason = %reason, "rejected unauthorized unix socket peer");
        let resp = err("unauthorized", reason);
        let _ = write_control_response(&mut stream, &resp).await;
        finish_peer_rejection(&mut stream).await;
        return;
    }

    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut line = Vec::new();
    loop {
        let read_res = tokio::select! {
            _ = cancel.cancelled() => break,
            res = tokio::time::timeout(
                CONTROL_READ_TIMEOUT,
                read_bounded_line(&mut reader, &mut line, MAX_REQUEST_LINE_BYTES),
            ) => res,
        };
        match read_res {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
            Ok(Ok(_)) => {}
        }
        let resp = match decode_request(&line) {
            Ok(req) => {
                let mut guard = tokio::select! {
                    _ = cancel.cancelled() => break,
                    g = daemon.lock() => g,
                };
                guard.handle(req, &cancel).await
            }
            Err(meowoo_helper_proto::ProtoError::VersionMismatch {
                installed,
                expected,
            }) => HelperResponse::VersionMismatch {
                installed,
                expected,
            },
            Err(e) => err("bad_request", e.to_string()),
        };
        if write_control_response(&mut write_half, &resp)
            .await
            .is_err()
        {
            break;
        }
    }
}

#[cfg(unix)]
async fn serve_unix(
    socket_path: PathBuf,
    allow_uid: Option<u32>,
    daemon: Arc<Mutex<HelperDaemon>>,
) -> io::Result<()> {
    daemon.lock().await.reap_orphan_core_on_startup().await;

    if let Some(parent) = socket_path.parent() {
        fs::create_dir_all(parent)?;
    }
    remove_stale_socket_if_socket(&socket_path);

    let (run_dir, api_socket_path, api_target) = { daemon.lock().await.api_proxy_setup() };
    fs::create_dir_all(&run_dir)?;
    {
        use std::os::unix::fs::PermissionsExt as _;
        if let Some(root_dir) = run_dir.parent() {
            let _ = fs::set_permissions(root_dir, fs::Permissions::from_mode(0o755));
        }
        fs::set_permissions(&run_dir, fs::Permissions::from_mode(0o755))?;
    }

    let listener = tokio::net::UnixListener::bind(&socket_path)?;
    let own_uid = own_uid_from_socket(&socket_path);
    grant_socket_access(&socket_path, allow_uid).map_err(io::Error::other)?;

    let peer_auth = Arc::new(PeerAuthPolicy::new(allow_uid, own_uid));
    let cancel = CancellationToken::new();
    let api_proxy_task = api_proxy::spawn_api_proxy(
        api_socket_path.clone(),
        Arc::clone(&peer_auth),
        api_target,
        cancel.clone(),
    )?;

    info!(
        socket = %socket_path.display(),
        api_socket = %api_socket_path.display(),
        allow_uid = ?allow_uid,
        required_team_id = ?peer_auth.required_team_id,
        protocol_version = PROTOCOL_VERSION,
        "meowoo-helper listening"
    );

    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let conn_sem = Arc::new(Semaphore::new(MAX_CONCURRENT_CONTROL_CONNS));

    loop {
        let permit = tokio::select! {
            _ = sigterm.recv() => {
                info!("meowoo-helper received SIGTERM; shutting down core gracefully");
                break;
            }
            _ = tokio::signal::ctrl_c() => {
                info!("meowoo-helper received SIGINT; shutting down core gracefully");
                break;
            }
            res = Arc::clone(&conn_sem).acquire_owned() => match res {
                Ok(p) => p,
                Err(_) => break,
            },
        };

        let (stream, _) = tokio::select! {
            _ = sigterm.recv() => {
                info!("meowoo-helper received SIGTERM; shutting down core gracefully");
                break;
            }
            _ = tokio::signal::ctrl_c() => {
                info!("meowoo-helper received SIGINT; shutting down core gracefully");
                break;
            }
            accepted = listener.accept() => match accepted {
                Ok(pair) => pair,
                Err(e) => {
                    drop(permit);
                    warn!(error = %e, "helper control socket accept failed; backing off");
                    tokio::select! {
                        _ = sigterm.recv() => {
                            info!("meowoo-helper received SIGTERM during accept backoff; shutting down");
                            break;
                        }
                        _ = tokio::signal::ctrl_c() => {
                            info!("meowoo-helper received SIGINT during accept backoff; shutting down");
                            break;
                        }
                        _ = tokio::time::sleep(ACCEPT_ERROR_BACKOFF) => {}
                    }
                    continue;
                }
            },
        };

        let peer_auth = Arc::clone(&peer_auth);
        let daemon = Arc::clone(&daemon);
        let conn_cancel = cancel.clone();
        tokio::spawn(async move {
            let _permit = permit;
            handle_control_connection(stream, peer_auth, daemon, conn_cancel).await;
        });
    }

    // Cancel all in-flight ApplyCore waits, validators, and API proxy streams immediately so
    // `daemon.lock()` and graceful `stop_core()` complete well within launchd's ExitTimeOut=10s.
    cancel.cancel();
    match tokio::time::timeout(SHUTDOWN_LOCK_WAIT_TIMEOUT, daemon.lock()).await {
        Ok(mut guard) => {
            guard.stop_core().await;
        }
        Err(_) => {
            warn!(
                timeout = ?SHUTDOWN_LOCK_WAIT_TIMEOUT,
                "timed out waiting for daemon lock during shutdown"
            );
        }
    }
    let _ = api_proxy_task.await;
    remove_stale_socket_if_socket(&socket_path);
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

    let opts = match CliOptions::parse(std::env::args_os().skip(1)) {
        Ok(o) => o,
        Err(msg) => {
            eprintln!("meowoo-helper: {msg}");
            std::process::exit(2);
        }
    };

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
            eprintln!("meowoo-helper: {err}");
            std::process::exit(1);
        }
        return;
    }

    let daemon = Arc::new(Mutex::new(HelperDaemon::new(
        opts.root_dir,
        opts.bundled_core,
    )));
    #[cfg(unix)]
    if let Err(e) = serve_unix(opts.socket_path, opts.allow_uid, daemon).await {
        warn!(error = %e, "meowoo-helper exited with error");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;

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
        validate_config_privileged(&ok_script, &home, &cfg, &cancel)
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
        let timeout_err = validate_config_privileged_with_timeout(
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
            tokio::time::sleep(Duration::from_millis(80)).await;
            cancel_trigger.cancel();
        });
        let started = Instant::now();
        let cancel_err = validate_config_privileged_with_timeout(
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
        daemon.core = Some(child);
        *daemon.api_target.write().await = Some(InternalApiTarget {
            socket_path: daemon.dirs.control_sock.clone(),
            secret: "sec".into(),
        });

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if !daemon.refresh_running_state().await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(daemon.core.is_none());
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
            tokio::time::sleep(Duration::from_millis(10)).await;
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
        let parsed = probe_version_privileged(&alpha_script, &cancel)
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
            probe_version_privileged_with_timeout(&hang_script, Duration::from_millis(80), &cancel)
                .await,
            None
        );

        let cancel2 = CancellationToken::new();
        let trigger = cancel2.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            trigger.cancel();
        });
        let started = Instant::now();
        assert_eq!(
            probe_version_privileged_with_timeout(&hang_script, Duration::from_secs(10), &cancel2)
                .await,
            None
        );
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}
