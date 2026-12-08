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
use std::sync::Arc;
use std::time::{Duration, Instant};

use api_proxy::InternalApiTarget;
use meowoo_core_client::{ControlEndpoint, CoreClient};
use meowoo_core_manager::CoreStore;
use meowoo_core_manager::paths::{AppDirs, atomic_write_private};
use meowoo_core_manager::process::{
    ManagedCore, ensure_secret_file, health_check, validate_config,
};
use meowoo_helper_proto::{
    ALLOWED_LAN_SOURCES, HelperRequest, HelperResponse, HelperStatus, PROTOCOL_VERSION,
    decode_request, encode_response, is_loopback_bind, validate_dns_listen, validate_hosts_section,
};
use meowoo_model::{CompatibilityStatus, CoreVersion};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::sync::{Mutex, RwLock, watch};
use tracing::{debug, info, warn};

const DEFAULT_SOCKET_PATH: &str = "/var/run/meowoo-helper.sock";
const DEFAULT_ROOT_DIR: &str = "/Library/Application Support/MeowooHelper";
const MAX_REQUEST_LINE_BYTES: usize = 8 * 1024 * 1024;
const CONTROL_SOCKET_WAIT_TIMEOUT: Duration = Duration::from_secs(20);
const HEALTH_CHECK_TIMEOUT: Duration = Duration::from_secs(10);

/// Strict top-level YAML allowlist matching `meowoo_core_manager::build_runtime_config`.
/// Every unlisted key (including `geodata`, `geox-url`, `geo-auto-update`, `listeners`,
/// `external-controller*`, `external-ui*`, `secret`, `port`, `socks-port`, `subscriptions`,
/// `tls`, `logbook`, `traffic-ledger`, `ntp`, `profile`, `tunnels`, etc.) is unconditionally rejected.
const ALLOWED_TOP_LEVEL_KEYS: &[&str] = &[
    "mixed-port",
    "mode",
    "log-level",
    "ipv6",
    "allow-lan",
    "bind-address",
    "lan-allowed-ips",
    "dns",
    "hosts",
    "tun",
    "proxies",
    "proxy-groups",
    "proxy-providers",
    "rules",
    "rule-providers",
    "sub-rules",
];

/// In-process built-in Shadowsocks plugins supported by `meow-rs` without spawning external binaries.
const BUILTIN_SS_PLUGINS: &[&str] = &[
    "obfs",
    "simple-obfs",
    "v2ray-plugin",
    "gost-plugin",
    "shadow-tls",
    "restls",
    "jls",
    "kcptun",
    "ech-tls-tunnel",
];

#[derive(Clone, Debug, PartialEq, Eq)]
struct CliOptions {
    socket_path: PathBuf,
    root_dir: PathBuf,
    bundled_core: Option<PathBuf>,
    allow_uid: Option<u32>,
    show_version: bool,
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

impl HelperDaemon {
    #[must_use]
    pub fn new(root: PathBuf, bundled_core: Option<PathBuf>) -> Self {
        let mut dirs = AppDirs::from_root(root);
        let internal_dir = dirs.root.join("priv");
        let run_dir = dirs.root.join("run");
        let api_socket_path = run_dir.join("api.sock");
        // Raw `meow` control socket and bearer secret live strictly inside root-only `priv/`
        // (short names keep canonicalized Unix `sun_path` well under macOS's 104-byte limit).
        dirs.control_sock = internal_dir.join("ctl.sock");
        dirs.secret_file = internal_dir.join("secret");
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

    fn refresh_running_state(&mut self) -> bool {
        let exited = match &mut self.core {
            Some(c) => !matches!(c.try_wait(), Ok(None)),
            None => false,
        };
        if exited {
            self.core = None;
            self.running_meta = None;
            self.tun_enabled = false;
        }
        self.core.is_some()
    }

    #[must_use]
    pub fn status(&mut self) -> HelperStatus {
        let running = self.refresh_running_state();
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

    pub async fn handle(&mut self, request: HelperRequest) -> HelperResponse {
        match request {
            HelperRequest::Ping | HelperRequest::Status => HelperResponse::Ok {
                status: self.status(),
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
            } => self.apply_core(&config_yaml, tun_enabled).await,
            HelperRequest::RollbackCore => match self.store.rollback() {
                Ok(_) => {
                    self.core_version = self
                        .store
                        .read_pointer()
                        .ok()
                        .flatten()
                        .map(|ptr| ptr.version);
                    HelperResponse::Ok {
                        status: self.status(),
                    }
                }
                Err(e) => err("rollback_failed", e.to_string()),
            },
            HelperRequest::StopCore => {
                self.stop_core().await;
                HelperResponse::Ok {
                    status: self.status(),
                }
            }
        }
    }

    /// Resolves ONLY trusted helper-managed core binaries (committed `current.json` inside the
    /// helper root, or the explicit non-symlink `--core` binary installed by root). Never reads
    /// untrusted environment variables, `PATH`, symlinks, or user-writable Homebrew directories.
    fn resolve_trusted_core(&self) -> Result<PathBuf, String> {
        if let Some(ptr) = self.store.read_pointer().map_err(|e| e.to_string())? {
            let p = self.store.binary_path_for_version(&ptr.version);
            if let Ok(meta) = fs::symlink_metadata(&p)
                && !meta.file_type().is_symlink()
                && meta.file_type().is_file()
            {
                return Ok(p);
            }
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

    /// Validates archive version/path safety checks and then fails closed before unpacking or
    /// executing any caller-provided payload as `root` (callers must update the root-owned core
    /// through an administrator-authorized helper reinstall/upgrade rather than arbitrary IPC).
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
        match fs::symlink_metadata(archive_path) {
            Ok(meta) if !meta.file_type().is_symlink() && meta.file_type().is_file() => {}
            Ok(_) => {
                return err(
                    "unsafe_archive",
                    format!("refused non-regular archive {}", archive_path.display()),
                );
            }
            Err(e) => {
                return err(
                    "unsafe_archive",
                    format!("stat {}: {e}", archive_path.display()),
                );
            }
        }
        // Fail closed: never trust a caller-supplied SHA-256 or execute unverified payloads as root.
        err(
            "untrusted_archive_origin",
            "refused to unpack or execute unverified caller archive as root; reinstall/upgrade helper with administrator authorization to update the privileged core".into(),
        )
    }

    fn ensure_helper_runtime_layout(&self) -> Result<String, String> {
        self.dirs.ensure_layout().map_err(|e| e.to_string())?;
        fs::create_dir_all(&self.internal_dir).map_err(|e| e.to_string())?;
        fs::create_dir_all(&self.run_dir).map_err(|e| e.to_string())?;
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
        let secret = ensure_secret_file(&self.dirs).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let meta = fs::symlink_metadata(&self.dirs.secret_file)
                .map_err(|e| format!("stat secret {}: {e}", self.dirs.secret_file.display()))?;
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return Err(format!(
                    "refused non-regular secret file {}",
                    self.dirs.secret_file.display()
                ));
            }
            fs::set_permissions(&self.dirs.secret_file, fs::Permissions::from_mode(0o600))
                .map_err(|e| e.to_string())?;
        }
        Ok(secret)
    }

    async fn apply_core(&mut self, config_yaml: &str, tun_enabled: bool) -> HelperResponse {
        let parsed = match verify_privileged_config_value(config_yaml) {
            Ok(v) => v,
            Err(msg) => return err("config_policy_rejected", msg),
        };
        let yaml_tun_enabled = parsed
            .get("tun")
            .and_then(Value::as_object)
            .and_then(|t| t.get("enable"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if yaml_tun_enabled != tun_enabled {
            return err(
                "config_policy_rejected",
                format!(
                    "tun_enabled flag ({tun_enabled}) does not match YAML tun.enable ({yaml_tun_enabled})"
                ),
            );
        }

        let secret = match self.ensure_helper_runtime_layout() {
            Ok(s) => s,
            Err(msg) => return err("layout_failed", msg),
        };
        let binary = match self.resolve_trusted_core() {
            Ok(b) => b,
            Err(msg) => return err("core_missing", msg),
        };

        // Always validate and run `meow` against the helper's own root-only `home_dir`,
        // `priv/ctl.sock`, and `priv/secret` so root never reads/writes/chowns user paths.
        let candidate_path = self.dirs.root.join("config.candidate.yaml");
        if let Err(e) = atomic_write_private(&candidate_path, config_yaml.as_bytes()) {
            return err("write_config_failed", e.to_string());
        }
        let check_res = validate_config(&binary, &self.dirs.home_dir, &candidate_path).await;
        let _ = fs::remove_file(&candidate_path);
        if let Err(e) = check_res {
            return err("config_invalid", e.to_string());
        }

        let mixed_port = parsed
            .get("mixed-port")
            .and_then(Value::as_u64)
            .and_then(|p| u16::try_from(p).ok())
            .filter(|&p| p > 0);
        let desired_meta = RunningCoreMeta {
            binary: binary.clone(),
            mixed_port,
        };

        let control_socket_path = self.dirs.control_sock.clone();

        // Seamless hot-reload path: when the supervised core is already running on the same
        // binary and mixed-port, apply via `PUT /configs?force=true` so TUN toggles and settings
        // changes never drop active ports or WebSocket streams.
        if self.refresh_running_state() && self.running_meta.as_ref() == Some(&desired_meta) {
            let client = CoreClient::new(ControlEndpoint::Unix(control_socket_path), Some(secret));
            if let Err(e) = client.reload_config_yaml(config_yaml).await {
                let msg = e.to_string();
                let code = classify_tun_apply_error(tun_enabled, &msg);
                warn!(code, error = %msg, "helper hot-reload failed; keeping existing core intact");
                return err(code, msg);
            }
            match client.configs().await {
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
            if let Err(e) = atomic_write_private(&self.dirs.config_yaml, config_yaml.as_bytes()) {
                return err("write_config_failed", e.to_string());
            }
            self.tun_enabled = tun_enabled;
            return HelperResponse::Ok {
                status: self.status(),
            };
        }

        // Spawn / restart path: stop any prior core gracefully (SIGTERM -> wait so `meow` cleans
        // up TUN routes & restores macOS DNS), then spawn and verify readiness.
        if self.core.is_some() {
            self.stop_core().await;
            self.restart_count = self.restart_count.saturating_add(1);
        }

        if let Err(e) = atomic_write_private(&self.dirs.config_yaml, config_yaml.as_bytes()) {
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
        )
        .await
        {
            warn!(?mixed_port, tun_enabled, error = %msg, "helper control socket wait failed after spawn");
            child.stop_gracefully().await;
            return err("spawn_failed", msg);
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
        let ready_ver = match mixed_port {
            Some(port) => health_check(&client, port, HEALTH_CHECK_TIMEOUT)
                .await
                .map_err(|e| e.to_string()),
            None => wait_for_api_version(&client, HEALTH_CHECK_TIMEOUT).await,
        };

        let live_version = match ready_ver {
            Ok(v) => v,
            Err(msg) => {
                warn!(?mixed_port, tun_enabled, error = %msg, "helper health check failed after spawn");
                child.stop_gracefully().await;
                return err("health_check_failed", msg);
            }
        };

        let effective_tun = match client.configs().await {
            Ok(cfg) => cfg.tun_enable,
            Err(_) => false,
        };

        self.core = Some(child);
        self.running_meta = Some(desired_meta);
        self.core_version = Some(live_version);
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
            status: self.status(),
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

async fn wait_for_control_socket(
    child: &mut ManagedCore,
    socket_path: &Path,
    timeout: Duration,
) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if socket_path.exists() {
            return Ok(());
        }
        if let Ok(Some(status)) = child.try_wait() {
            return Err(format!("meow exited prematurely ({status})"));
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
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
    verify_privileged_config_value(config_yaml).map(|_| ())
}

fn verify_privileged_config_value(config_yaml: &str) -> Result<Value, String> {
    let parsed: Value =
        serde_saphyr::from_str(config_yaml).map_err(|e| format!("YAML parse error: {e}"))?;
    let Some(map) = parsed.as_object() else {
        return Err("config must be a mapping".into());
    };

    // Strict top-level allowlist: reject every directive outside the exact schema generated by
    // `meowoo_core_manager::build_runtime_config` (blocks `geodata`, `geox-url`, `listeners`,
    // `external-*`, `secret`, `subscriptions`, `tls`, `port`/`socks-port`, `logbook`, `ntp`, etc.).
    for key in map.keys() {
        if !ALLOWED_TOP_LEVEL_KEYS.contains(&key.as_str()) {
            return Err(format!(
                "top-level directive '{key}' is not permitted under privileged helper"
            ));
        }
    }

    if let Some(val) = map.get("mixed-port")
        && !val.is_null()
    {
        let Some(port) = val.as_u64() else {
            return Err("'mixed-port' must be an unsigned integer".into());
        };
        if port > 0 && port < 1024 {
            return Err(format!(
                "privileged port {port} in 'mixed-port' is forbidden under helper"
            ));
        }
        if port > u64::from(u16::MAX) {
            return Err(format!("port {port} in 'mixed-port' out of range"));
        }
    }

    if let Some(mode_val) = map.get("mode")
        && !mode_val.is_null()
    {
        let Some(mode) = mode_val.as_str() else {
            return Err("'mode' must be a string".into());
        };
        if !matches!(
            mode.trim().to_ascii_lowercase().as_str(),
            "rule" | "global" | "direct"
        ) {
            return Err(format!("unsupported mode '{mode}'"));
        }
    }

    if let Some(level_val) = map.get("log-level")
        && !level_val.is_null()
    {
        let Some(level) = level_val.as_str() else {
            return Err("'log-level' must be a string".into());
        };
        if !matches!(
            level.trim().to_ascii_lowercase().as_str(),
            "silent" | "error" | "warning" | "info" | "debug"
        ) {
            return Err(format!("unsupported log-level '{level}'"));
        }
    }

    if let Some(ipv6_val) = map.get("ipv6")
        && !ipv6_val.is_null()
        && !ipv6_val.is_boolean()
    {
        return Err("'ipv6' must be a boolean".into());
    }

    if let Some(tun) = map.get("tun")
        && !tun.is_null()
    {
        let Some(tun_map) = tun.as_object() else {
            return Err("tun section must be a mapping".into());
        };
        if let Some(enable_val) = tun_map.get("enable")
            && !enable_val.is_null()
            && !enable_val.is_boolean()
        {
            return Err("tun.enable must be a boolean".into());
        }
    }

    if let Some(dns) = map.get("dns")
        && !dns.is_null()
    {
        let Some(dns_map) = dns.as_object() else {
            return Err("dns section must be a mapping".into());
        };
        if let Some(nftset) = dns_map.get("nftset")
            && !nftset.is_null()
        {
            return Err("dns.nftset is forbidden under privileged helper".into());
        }
        if let Some(dns_ipv6) = dns_map.get("ipv6")
            && !dns_ipv6.is_null()
            && !dns_ipv6.is_boolean()
        {
            return Err("dns.ipv6 must be a boolean".into());
        }
        if let Some(listen_val) = dns_map.get("listen")
            && !is_empty_yaml_value(listen_val)
        {
            let Some(listen) = listen_val.as_str() else {
                return Err("dns.listen must be a string".into());
            };
            validate_dns_listen(listen)?;
        }
    }

    if let Some(hosts) = map.get("hosts")
        && !hosts.is_null()
    {
        validate_hosts_section(hosts)?;
    }

    if let Some(proxies_val) = map.get("proxies")
        && !proxies_val.is_null()
    {
        let Some(proxies) = proxies_val.as_array() else {
            return Err("proxies must be an array".into());
        };
        for (idx, proxy) in proxies.iter().enumerate() {
            if let Some(obj) = proxy.as_object() {
                if let Some(plugin_val) = obj.get("plugin")
                    && !is_empty_yaml_value(plugin_val)
                {
                    let Some(plugin) = plugin_val.as_str() else {
                        return Err(format!("proxies[{idx}].plugin must be a string"));
                    };
                    if !BUILTIN_SS_PLUGINS.contains(&plugin.trim()) {
                        return Err(format!(
                            "external proxy plugin '{plugin}' in proxies[{idx}] is forbidden under privileged helper"
                        ));
                    }
                }
                if let Some(opts) = obj.get("plugin-opts")
                    && !opts.is_null()
                {
                    validate_plugin_opts_no_file_paths(opts, idx)?;
                }
            }
        }
    }

    for array_key in ["proxy-groups", "rules"] {
        if let Some(val) = map.get(array_key)
            && !val.is_null()
            && !val.is_array()
        {
            return Err(format!("{array_key} must be an array"));
        }
    }

    if let Some(sub_rules) = map.get("sub-rules")
        && !sub_rules.is_null()
        && !sub_rules.is_object()
    {
        return Err("sub-rules must be a mapping".into());
    }

    for section_key in ["proxy-providers", "rule-providers"] {
        if let Some(providers_val) = map.get(section_key)
            && !providers_val.is_null()
        {
            let Some(providers) = providers_val.as_object() else {
                return Err(format!("{section_key} must be a mapping"));
            };
            for (name, entry) in providers {
                validate_provider_name(name, section_key)?;
                let Some(entry_map) = entry.as_object() else {
                    return Err(format!("{section_key}.{name} must be a mapping"));
                };
                if section_key == "proxy-providers"
                    && let Some(ext_val) = entry_map.get("allow-external-plugin")
                    && !ext_val.is_null()
                {
                    match ext_val.as_bool() {
                        Some(false) => {}
                        _ => {
                            return Err(format!(
                                "{section_key}.{name}.allow-external-plugin must be false or omitted under privileged helper"
                            ));
                        }
                    }
                }
                if let Some(path_val) = entry_map.get("path")
                    && !path_val.is_null()
                {
                    let Some(path_str) = path_val.as_str() else {
                        return Err(format!("{section_key}.{name}.path must be a string"));
                    };
                    validate_relative_provider_path(path_str, section_key, name)?;
                }
            }
        }
    }

    if let Some(allowed_val) = map.get("lan-allowed-ips")
        && !allowed_val.is_null()
    {
        let Some(allowed) = allowed_val.as_array() else {
            return Err("lan-allowed-ips must be an array".into());
        };
        for item in allowed {
            let Some(cidr) = item.as_str() else {
                return Err("lan-allowed-ips entries must be strings".into());
            };
            if !ALLOWED_LAN_SOURCES.contains(&cidr) {
                return Err(format!(
                    "CIDR '{cidr}' is outside the helper's permitted private LAN ranges"
                ));
            }
        }
    }

    let allow_lan = match map.get("allow-lan") {
        Some(v) if !v.is_null() => v
            .as_bool()
            .ok_or_else(|| "'allow-lan' must be a boolean".to_string())?,
        _ => false,
    };
    if allow_lan {
        let Some(allowed) = map.get("lan-allowed-ips").and_then(Value::as_array) else {
            return Err("allow-lan requires explicit lan-allowed-ips allowlist".into());
        };
        if allowed.is_empty() {
            return Err("lan-allowed-ips must not be empty when allow-lan is enabled".into());
        }
        if let Some(bind_val) = map.get("bind-address")
            && !bind_val.is_null()
        {
            let Some(bind) = bind_val.as_str() else {
                return Err("'bind-address' must be a string".into());
            };
            let trimmed = bind.trim();
            if !trimmed.is_empty()
                && !matches!(trimmed, "*" | "0.0.0.0" | "::")
                && !is_loopback_bind(trimmed)
            {
                return Err(format!(
                    "unsupported bind-address '{trimmed}' when allow-lan is true"
                ));
            }
        }
    } else if let Some(bind_val) = map.get("bind-address")
        && !bind_val.is_null()
    {
        let Some(bind) = bind_val.as_str() else {
            return Err("'bind-address' must be a string".into());
        };
        let trimmed = bind.trim();
        if !trimmed.is_empty() && !is_loopback_bind(trimmed) {
            return Err(format!(
                "non-loopback bind-address '{trimmed}' is forbidden when allow-lan is false"
            ));
        }
    }

    Ok(parsed)
}

fn validate_plugin_opts_no_file_paths(opts: &Value, proxy_idx: usize) -> Result<(), String> {
    let check_pem_val = |key: &str, val: &str| -> Result<(), String> {
        let trimmed = val.trim();
        if !trimmed.is_empty() && !trimmed.starts_with("-----BEGIN ") {
            return Err(format!(
                "proxies[{proxy_idx}].plugin-opts.{key} file paths are forbidden under privileged helper; only inline PEM is permitted"
            ));
        }
        Ok(())
    };
    match opts {
        Value::Object(map) => {
            for (k, v) in map {
                if matches!(
                    k.trim().to_ascii_lowercase().as_str(),
                    "certificate" | "private-key" | "private_key" | "cert" | "key"
                ) && !v.is_null()
                {
                    let Some(s) = v.as_str() else {
                        return Err(format!(
                            "proxies[{proxy_idx}].plugin-opts.{k} must be an inline PEM string"
                        ));
                    };
                    check_pem_val(k, s)?;
                }
            }
            Ok(())
        }
        Value::String(raw) => {
            for part in raw.split(';') {
                if let Some((k, v)) = part.split_once('=')
                    && matches!(
                        k.trim().to_ascii_lowercase().as_str(),
                        "certificate" | "private-key" | "private_key" | "cert" | "key"
                    )
                {
                    check_pem_val(k.trim(), v)?;
                }
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn validate_provider_name(name: &str, section: &str) -> Result<(), String> {
    if name.trim().is_empty()
        || name.contains('\0')
        || name.contains('/')
        || name.contains('\\')
        || name.contains("..")
    {
        return Err(format!(
            "{section} provider name '{name}' contains forbidden path characters"
        ));
    }
    Ok(())
}

fn validate_relative_provider_path(raw: &str, section: &str, name: &str) -> Result<(), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.contains('\0')
        || trimmed.starts_with('/')
        || trimmed.starts_with('~')
        || trimmed.starts_with('\\')
    {
        return Err(format!(
            "{section}.{name}.path '{raw}' must be a relative path inside helper home_dir"
        ));
    }
    let path = Path::new(trimmed);
    if path.is_absolute()
        || path.components().any(|c| {
            matches!(
                c,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return Err(format!(
            "{section}.{name}.path '{raw}' escapes helper home_dir"
        ));
    }
    Ok(())
}

fn is_empty_yaml_value(val: &Value) -> bool {
    match val {
        Value::Null => true,
        Value::String(s) => s.trim().is_empty(),
        Value::Array(a) => a.is_empty(),
        _ => false,
    }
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
async fn serve_unix(
    socket_path: PathBuf,
    allow_uid: Option<u32>,
    daemon: Arc<Mutex<HelperDaemon>>,
) -> io::Result<()> {
    if let Some(parent) = socket_path.parent() {
        fs::create_dir_all(parent)?;
    }
    {
        use std::os::unix::fs::FileTypeExt as _;
        if let Ok(meta) = fs::symlink_metadata(&socket_path)
            && meta.file_type().is_socket()
        {
            let _ = fs::remove_file(&socket_path);
        }
    }

    let (run_dir, api_socket_path, api_target) = { daemon.lock().await.api_proxy_setup() };
    fs::create_dir_all(&run_dir)?;
    {
        use std::os::unix::fs::PermissionsExt as _;
        if let Some(root_dir) = run_dir.parent() {
            let _ = fs::set_permissions(root_dir, fs::Permissions::from_mode(0o755));
        }
        fs::set_permissions(&run_dir, fs::Permissions::from_mode(0o755))?;
    }
    let (proxy_shutdown_tx, proxy_shutdown_rx) = watch::channel(false);
    let api_proxy_task = api_proxy::spawn_api_proxy(
        api_socket_path.clone(),
        allow_uid,
        api_target,
        proxy_shutdown_rx,
    )?;

    let listener = tokio::net::UnixListener::bind(&socket_path)?;
    let own_uid = own_uid_from_socket(&socket_path);
    grant_socket_access(&socket_path, allow_uid).map_err(io::Error::other)?;

    info!(
        socket = %socket_path.display(),
        api_socket = %api_socket_path.display(),
        allow_uid = ?allow_uid,
        protocol_version = PROTOCOL_VERSION,
        "meowoo-helper listening"
    );

    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;

    loop {
        tokio::select! {
            _ = sigterm.recv() => {
                info!("meowoo-helper received SIGTERM; shutting down core gracefully");
                break;
            }
            _ = tokio::signal::ctrl_c() => {
                info!("meowoo-helper received SIGINT; shutting down core gracefully");
                break;
            }
            accepted = listener.accept() => {
                let (mut stream, _) = accepted?;
                let peer_uid = stream.peer_cred().ok().map(|c| c.uid());
                let authorized = peer_uid
                    .is_some_and(|uid| is_peer_uid_authorized(uid, allow_uid, own_uid));
                if !authorized {
                    warn!(
                        peer_uid = ?peer_uid,
                        allow_uid = ?allow_uid,
                        "rejected unauthorized unix socket peer"
                    );
                    let resp = err(
                        "unauthorized",
                        format!("peer UID {peer_uid:?} is not authorized"),
                    );
                    if let Ok(encoded) = encode_response(&resp) {
                        let _ = stream.write_all(&encoded).await;
                        let _ = stream.flush().await;
                    }
                    continue;
                }

                let daemon = Arc::clone(&daemon);
                tokio::spawn(async move {
                    let (read_half, mut write_half) = stream.into_split();
                    let mut reader = BufReader::new(read_half);
                    let mut line = Vec::new();
                    while let Ok(n) = read_bounded_line(&mut reader, &mut line, MAX_REQUEST_LINE_BYTES).await {
                        if n == 0 {
                            break;
                        }
                        let resp = match decode_request(&line) {
                            Ok(req) => daemon.lock().await.handle(req).await,
                            Err(meowoo_helper_proto::ProtoError::VersionMismatch {
                                installed,
                                expected,
                            }) => HelperResponse::VersionMismatch {
                                installed,
                                expected,
                            },
                            Err(e) => err("bad_request", e.to_string()),
                        };
                        if let Ok(encoded) = encode_response(&resp)
                            && write_half.write_all(&encoded).await.is_err()
                        {
                            break;
                        }
                    }
                });
            }
        }
    }

    daemon.lock().await.stop_core().await;
    let _ = proxy_shutdown_tx.send(true);
    let _ = api_proxy_task.await;
    {
        use std::os::unix::fs::FileTypeExt as _;
        if let Ok(meta) = fs::symlink_metadata(&socket_path)
            && meta.file_type().is_socket()
        {
            let _ = fs::remove_file(&socket_path);
        }
    }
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
                "rule-providers:\n  ok:\n    type: http\n    path: ./rules/direct.yaml\n"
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
    async fn helper_rejects_symlink_archive_low_version_untrusted_archive_and_symlink_core() {
        let tmp = tempfile::tempdir().unwrap();
        let mut daemon = HelperDaemon::new(tmp.path().join("root"), None);

        let resp = daemon
            .handle(HelperRequest::InstallCoreArchive {
                version: "0.29.0".into(),
                archive_path: "/nonexistent.tar.gz".into(),
                expected_sha256: "00".into(),
                proxy_port: None,
            })
            .await;
        assert!(matches!(resp, HelperResponse::Error { ref code, .. } if code == "version_floor"));

        let target = tmp.path().join("real.tar.gz");
        fs::write(&target, b"hello").unwrap();

        #[cfg(unix)]
        {
            let link = tmp.path().join("sym.tar.gz");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            let resp = daemon
                .handle(HelperRequest::InstallCoreArchive {
                    version: "0.30.0".into(),
                    archive_path: link.to_string_lossy().into(),
                    expected_sha256: meowoo_core_manager::compute_sha256_hex(b"hello"),
                    proxy_port: None,
                })
                .await;
            assert!(
                matches!(resp, HelperResponse::Error { ref code, .. } if code == "unsafe_archive")
            );

            // Symlink `--core` must also be refused by resolve_trusted_core.
            let core_real = tmp.path().join("meow-real");
            fs::write(&core_real, b"bin").unwrap();
            let core_link = tmp.path().join("meow-link");
            std::os::unix::fs::symlink(&core_real, &core_link).unwrap();
            let sym_daemon = HelperDaemon::new(tmp.path().join("sym-root"), Some(core_link));
            assert!(sym_daemon.resolve_trusted_core().is_err());
        }

        // Even a regular archive with caller-matched SHA-256 MUST fail closed without unpack/exec.
        let untrusted = daemon
            .handle(HelperRequest::InstallCoreArchive {
                version: "0.30.9".into(),
                archive_path: target.to_string_lossy().into(),
                expected_sha256: meowoo_core_manager::compute_sha256_hex(b"hello"),
                proxy_port: None,
            })
            .await;
        assert!(
            matches!(untrusted, HelperResponse::Error { ref code, .. } if code == "untrusted_archive_origin")
        );
    }
}
