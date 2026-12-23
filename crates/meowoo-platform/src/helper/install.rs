//! Pure-function LaunchDaemon plist & install/uninstall script builders, macOS native
//! one-time administrator authorization runner (`osascript`), and strict dev/test isolation.
//!
//! Security boundary:
//! - Normal runtime NEVER invokes `sudo`.
//! - Administrator authorization runs ONLY on explicit user-initiated install/repair or uninstall
//!   through macOS's native SecurityAgent dialog (`osascript ... with administrator privileges`).
//! - Every path and argument interpolated into shell scripts is strictly POSIX single-quoted,
//!   plist output is validated via `/usr/bin/plutil -lint`, and install/uninstall actions are logged.

use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{Read as _, Write as _};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use sha2::{Digest as _, Sha256};
use thiserror::Error;
use tracing::{info, warn};

pub const HELPER_LABEL: &str = "app.meowoo.helper";
pub const DEFAULT_HELPER_PLIST_PATH: &str = "/Library/LaunchDaemons/app.meowoo.helper.plist";
pub const DEFAULT_HELPER_BIN_PATH: &str = "/Library/PrivilegedHelperTools/app.meowoo.helper";
pub const DEFAULT_HELPER_SOCKET_PATH: &str = "/var/run/meowoo-helper.sock";
pub const DEFAULT_HELPER_ROOT_DIR: &str = "/Library/Application Support/MeowooHelper";
pub const DEFAULT_HELPER_BUNDLED_CORE_PATH: &str =
    "/Library/Application Support/MeowooHelper/bundled/meow";
pub const ENV_HELPER_SOCKET: &str = "MEOWOO_HELPER_SOCKET";
pub const ENV_HELPER_BINARY: &str = "MEOWOO_HELPER_BINARY";

// Lowercase for case-insensitive macOS APFS matching.
const FORBIDDEN_REMOVAL_ROOTS: &[&str] = &[
    "/",
    "/library",
    "/library/launchdaemons",
    "/library/application support",
    "/library/privilegedhelpertools",
    "/system",
    "/users",
    "/applications",
    "/var",
    "/var/run",
    "/private",
    "/private/var",
    "/private/var/run",
    "/tmp",
    "/private/tmp",
    "/usr",
];

const UID_LOOKUP_TIMEOUT: Duration = Duration::from_secs(2);
static CACHED_EFFECTIVE_UID: OnceLock<u32> = OnceLock::new();

#[derive(Debug, Error)]
pub enum HelperInstallError {
    #[error("无效参数: {0}")]
    InvalidInput(String),
    #[error("未找到 meowoo-helper 可执行文件")]
    HelperBinaryMissing,
    #[error("用户取消了管理员授权")]
    UserCanceled,
    #[error("当前平台不支持 macOS LaunchDaemon 特权助手")]
    UnsupportedPlatform,
    #[error("获取当前用户 UID 失败: {0}")]
    UidLookupFailed(String),
    #[error("执行管理员授权安装脚本失败: {0}")]
    AuthorizationFailed(String),
    #[error("I/O 错误: {0}")]
    Io(#[from] std::io::Error),
}

/// Resolution policy for the privileged helper Unix socket.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HelperEndpointPolicy {
    /// Explicitly overridden via `MEOWOO_HELPER_SOCKET` (used for isolated tests).
    IsolatedOverride(PathBuf),
    /// Production host LaunchDaemon endpoint (`/var/run/meowoo-helper.sock`).
    Production {
        socket_path: PathBuf,
        plist_path: PathBuf,
    },
    /// Disabled to prevent dev or headless verification instances from touching host services.
    DisabledForIsolation { reason: &'static str },
}

impl HelperEndpointPolicy {
    #[must_use]
    pub fn socket_path(&self) -> Option<&Path> {
        match self {
            Self::IsolatedOverride(p) => Some(p.as_path()),
            Self::Production { socket_path, .. } => Some(socket_path.as_path()),
            Self::DisabledForIsolation { .. } => None,
        }
    }

    #[must_use]
    pub fn allows_system_launchd_install(&self) -> bool {
        matches!(self, Self::Production { .. })
    }

    #[must_use]
    pub fn plist_path(&self) -> Option<&Path> {
        match self {
            Self::Production { plist_path, .. } => Some(plist_path.as_path()),
            Self::IsolatedOverride(_) | Self::DisabledForIsolation { .. } => None,
        }
    }
}

/// Resolves which helper socket a Meowoo instance may contact.
///
/// Dev (`MEOWOO_DEV=1`), headless verification, and custom isolated `MEOWOO_DATA_DIR` runs NEVER
/// contact `/var/run/meowoo-helper.sock` unless `MEOWOO_HELPER_SOCKET` is explicitly set.
#[must_use]
pub fn resolve_helper_endpoint(
    env_socket: Option<&OsStr>,
    dev_mode: bool,
    headless_or_live_headless: bool,
    isolated_data_dir: bool,
) -> HelperEndpointPolicy {
    if let Some(raw) = env_socket
        && !raw.to_string_lossy().trim().is_empty()
    {
        return HelperEndpointPolicy::IsolatedOverride(PathBuf::from(raw));
    }
    if dev_mode {
        return HelperEndpointPolicy::DisabledForIsolation {
            reason: "MEOWOO_DEV 模式默认隔离宿主机特权助手",
        };
    }
    if headless_or_live_headless {
        return HelperEndpointPolicy::DisabledForIsolation {
            reason: "无头验证模式默认隔离宿主机特权助手",
        };
    }
    if isolated_data_dir {
        return HelperEndpointPolicy::DisabledForIsolation {
            reason: "自定义隔离数据目录模式默认不连接宿主机特权助手",
        };
    }
    HelperEndpointPolicy::Production {
        socket_path: PathBuf::from(DEFAULT_HELPER_SOCKET_PATH),
        plist_path: PathBuf::from(DEFAULT_HELPER_PLIST_PATH),
    }
}

/// Resolves the helper endpoint from the current process environment.
#[must_use]
pub fn resolve_helper_endpoint_from_env(
    headless: bool,
    isolated_data_dir: bool,
) -> HelperEndpointPolicy {
    let env_socket = std::env::var_os(ENV_HELPER_SOCKET);
    let dev_mode = std::env::var_os("MEOWOO_DEV").is_some();
    let live_headless = std::env::var_os("MEOWOO_LIVE_HEADLESS")
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    resolve_helper_endpoint(
        env_socket.as_deref(),
        dev_mode,
        headless || live_headless,
        isolated_data_dir,
    )
}

#[must_use]
fn is_non_symlink_regular_file(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .ok()
        .is_some_and(|meta| !meta.file_type().is_symlink() && meta.file_type().is_file())
}

#[must_use]
fn locate_helper_binary_with_policy(
    env_bin: Option<&OsStr>,
    current_exe: Option<&Path>,
    allow_env_override: bool,
) -> Option<PathBuf> {
    if allow_env_override
        && let Some(raw) = env_bin
        && !raw.to_string_lossy().trim().is_empty()
    {
        let p = PathBuf::from(raw);
        return is_non_symlink_regular_file(&p).then_some(p);
    }
    let exe = current_exe?;
    if let Some(contents) = exe.parent().and_then(Path::parent) {
        let bundled = contents.join("Resources/helper/meowoo-helper");
        if is_non_symlink_regular_file(&bundled) {
            return Some(bundled);
        }
    }
    let sibling = exe.parent()?.join("meowoo-helper");
    is_non_symlink_regular_file(&sibling).then_some(sibling)
}

/// Locates the `meowoo-helper` binary to install:
/// `MEOWOO_HELPER_BINARY` (debug builds only) -> `Meowoo.app/Contents/Resources/helper/meowoo-helper`
/// -> sibling of `current_exe`, rejecting symlinks on every candidate.
#[must_use]
pub fn locate_helper_binary() -> Option<PathBuf> {
    let env_bin = if cfg!(debug_assertions) {
        std::env::var_os(ENV_HELPER_BINARY)
    } else {
        None
    };
    let exe = std::env::current_exe().ok();
    locate_helper_binary_with_policy(env_bin.as_deref(), exe.as_deref(), cfg!(debug_assertions))
}

/// Returns the current process's effective UID without `unsafe` code, caching the resolved UID
/// in a process-wide [`OnceLock`] after a bounded subprocess lookup.
///
/// # Errors
/// Returns [`HelperInstallError::UidLookupFailed`] if `/usr/bin/id -u` fails, times out, or
/// returns non-numeric output.
pub fn current_effective_uid() -> Result<u32, HelperInstallError> {
    if let Some(&uid) = CACHED_EFFECTIVE_UID.get() {
        return Ok(uid);
    }
    let id_bin = if is_non_symlink_regular_file(Path::new("/usr/bin/id")) {
        "/usr/bin/id"
    } else {
        "id"
    };
    let uid = lookup_uid_with_timeout(id_bin, UID_LOOKUP_TIMEOUT)?;
    let _ = CACHED_EFFECTIVE_UID.set(uid);
    Ok(uid)
}

fn lookup_uid_with_timeout(id_bin: &str, timeout: Duration) -> Result<u32, HelperInstallError> {
    let mut child = Command::new(id_bin)
        .arg("-u")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| HelperInstallError::UidLookupFailed(e.to_string()))?;

    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(HelperInstallError::UidLookupFailed(format!(
                        "{id_bin} -u timed out after {timeout:?}"
                    )));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(HelperInstallError::UidLookupFailed(e.to_string()));
            }
        }
    }

    let out = child
        .wait_with_output()
        .map_err(|e| HelperInstallError::UidLookupFailed(e.to_string()))?;
    if !out.status.success() {
        return Err(HelperInstallError::UidLookupFailed(
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ));
    }
    let raw = String::from_utf8_lossy(&out.stdout);
    raw.trim().parse::<u32>().map_err(|e| {
        HelperInstallError::UidLookupFailed(format!("invalid uid '{}': {e}", raw.trim()))
    })
}

/// Strictly single-quotes a string for POSIX `/bin/sh`, rejecting embedded NUL bytes.
///
/// # Errors
/// Returns [`HelperInstallError::InvalidInput`] if `input` contains a NUL byte (`\0`).
pub fn shell_single_quote(input: &str) -> Result<String, HelperInstallError> {
    if input.contains('\0') {
        return Err(HelperInstallError::InvalidInput(
            "shell argument contains NUL byte".into(),
        ));
    }
    let mut out = String::with_capacity(input.len() + 2);
    out.push('\'');
    for ch in input.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    Ok(out)
}

/// Escapes XML 1.0 text content, rejecting embedded NUL or illegal XML control characters.
///
/// # Errors
/// Returns [`HelperInstallError::InvalidInput`] if `input` contains NUL or invalid XML control bytes.
pub fn xml_escape(input: &str) -> Result<String, HelperInstallError> {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\t' | '\n' | '\r' => out.push(ch),
            c if c.is_control() => {
                return Err(HelperInstallError::InvalidInput(format!(
                    "XML text contains disallowed control character U+{:04X}",
                    u32::from(c)
                )));
            }
            c => out.push(c),
        }
    }
    Ok(out)
}

/// Encodes an arbitrary UTF-8 string into an AppleScript string expression safe inside `osascript -e`.
///
/// # Errors
/// Returns [`HelperInstallError::InvalidInput`] if `input` contains a NUL byte.
pub fn applescript_quote(input: &str) -> Result<String, HelperInstallError> {
    if input.contains('\0') {
        return Err(HelperInstallError::InvalidInput(
            "AppleScript string contains NUL byte".into(),
        ));
    }
    let mut parts = Vec::new();
    let mut buf = String::new();
    for ch in input.chars() {
        match ch {
            '\\' => buf.push_str("\\\\"),
            '"' => buf.push_str("\\\""),
            '\n' => {
                parts.push(format!("\"{buf}\""));
                buf.clear();
                parts.push("linefeed".into());
            }
            '\r' => {
                parts.push(format!("\"{buf}\""));
                buf.clear();
                parts.push("return".into());
            }
            c => buf.push(c),
        }
    }
    parts.push(format!("\"{buf}\""));
    Ok(parts.join(" & "))
}

/// Constructs the exact AppleScript source for one-time macOS administrator authorization.
///
/// # Errors
/// Returns [`HelperInstallError::InvalidInput`] if `shell_script` or `prompt` contains NUL bytes.
pub fn build_osascript_admin_source(
    shell_script: &str,
    prompt: &str,
) -> Result<String, HelperInstallError> {
    if shell_script.trim().is_empty() {
        return Err(HelperInstallError::InvalidInput(
            "empty shell script".into(),
        ));
    }
    let script_expr = applescript_quote(shell_script)?;
    let prompt_expr = applescript_quote(prompt)?;
    Ok(format!(
        "do shell script ({script_expr}) with administrator privileges with prompt ({prompt_expr})"
    ))
}

/// LaunchDaemon configuration used to render `/Library/LaunchDaemons/app.meowoo.helper.plist`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HelperLaunchdSpec {
    pub label: String,
    pub binary_path: PathBuf,
    pub socket_path: PathBuf,
    pub root_dir: PathBuf,
    pub allow_uid: u32,
    pub bundled_core_path: Option<PathBuf>,
}

impl HelperLaunchdSpec {
    #[must_use]
    pub fn production(allow_uid: u32, with_bundled_core: bool) -> Self {
        Self {
            label: HELPER_LABEL.into(),
            binary_path: PathBuf::from(DEFAULT_HELPER_BIN_PATH),
            socket_path: PathBuf::from(DEFAULT_HELPER_SOCKET_PATH),
            root_dir: PathBuf::from(DEFAULT_HELPER_ROOT_DIR),
            allow_uid,
            bundled_core_path: with_bundled_core
                .then(|| PathBuf::from(DEFAULT_HELPER_BUNDLED_CORE_PATH)),
        }
    }
}

/// Allowlisted GeoIP/GeoSite data files that may be seeded from the user's `home/` directory into
/// `<helper_root>/home/` during one-time privileged helper installation so root `meow` starts
/// immediately without needing an unproxied download when GEOIP/GEOSITE rules are active.
pub const ALLOWED_SEED_GEODATA_FILES: &[&str] =
    &["Country.mmdb", "geoip.dat", "geosite.dat", "ASN.mmdb"];

/// Collects existing, non-symlink regular GeoIP/GeoSite data files from `home_dir`.
#[must_use]
pub fn collect_seed_geodata_files(home_dir: &Path) -> Vec<PathBuf> {
    ALLOWED_SEED_GEODATA_FILES
        .iter()
        .filter_map(|name| {
            let path = home_dir.join(name);
            let meta = fs::symlink_metadata(&path).ok()?;
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return None;
            }
            Some(path)
        })
        .collect()
}

/// Non-symlink regular source file paired with its pre-elevation SHA-256 digest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StagedInstallFile {
    pub source_path: PathBuf,
    pub expected_sha256: String,
}

/// Full specification for generating the one-time privileged install script.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HelperInstallSpec {
    pub source_helper_binary: StagedInstallFile,
    pub source_core_binary: Option<StagedInstallFile>,
    pub source_geodata_files: Vec<StagedInstallFile>,
    pub plist_path: PathBuf,
    pub launchd: HelperLaunchdSpec,
}

/// Full specification for generating the one-time privileged uninstall script.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HelperUninstallSpec {
    pub label: String,
    pub plist_path: PathBuf,
    pub binary_path: PathBuf,
    pub socket_path: PathBuf,
    pub root_dir: PathBuf,
}

impl Default for HelperUninstallSpec {
    fn default() -> Self {
        Self {
            label: HELPER_LABEL.into(),
            plist_path: PathBuf::from(DEFAULT_HELPER_PLIST_PATH),
            binary_path: PathBuf::from(DEFAULT_HELPER_BIN_PATH),
            socket_path: PathBuf::from(DEFAULT_HELPER_SOCKET_PATH),
            root_dir: PathBuf::from(DEFAULT_HELPER_ROOT_DIR),
        }
    }
}

fn validate_label(label: &str) -> Result<(), HelperInstallError> {
    if label.is_empty()
        || !label
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
    {
        return Err(HelperInstallError::InvalidInput(format!(
            "invalid LaunchDaemon label '{label}'"
        )));
    }
    Ok(())
}

fn validate_abs_path<'a>(path: &'a Path, field: &str) -> Result<&'a str, HelperInstallError> {
    if !path.is_absolute() {
        return Err(HelperInstallError::InvalidInput(format!(
            "{field} must be an absolute path: {}",
            path.display()
        )));
    }
    for comp in path.components() {
        if matches!(comp, Component::ParentDir) {
            return Err(HelperInstallError::InvalidInput(format!(
                "{field} must not contain '..': {}",
                path.display()
            )));
        }
    }
    let s = path
        .to_str()
        .ok_or_else(|| HelperInstallError::InvalidInput(format!("{field} must be valid UTF-8")))?;
    if s.contains('\0') {
        return Err(HelperInstallError::InvalidInput(format!(
            "{field} contains NUL byte"
        )));
    }
    Ok(s)
}

fn validate_sha256_hex(raw: &str, field: &str) -> Result<String, HelperInstallError> {
    let trimmed = raw.trim();
    if trimmed.len() != 64 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(HelperInstallError::InvalidInput(format!(
            "{field} must be a 64-character hex SHA-256 digest"
        )));
    }
    Ok(trimmed.to_ascii_lowercase())
}

fn hash_regular_non_symlink_file(path: &Path, field: &str) -> Result<String, HelperInstallError> {
    let _ = validate_abs_path(path, field)?;
    let lstat = fs::symlink_metadata(path).map_err(|e| {
        HelperInstallError::InvalidInput(format!("failed to stat {field} {}: {e}", path.display()))
    })?;
    if lstat.file_type().is_symlink() || !lstat.file_type().is_file() {
        return Err(HelperInstallError::InvalidInput(format!(
            "refusing symlink or non-regular file for {field}: {}",
            path.display()
        )));
    }
    let mut file = File::open(path)?;
    let fstat = file.metadata()?;
    if !fstat.is_file() {
        return Err(HelperInstallError::InvalidInput(format!(
            "refusing non-regular open file for {field}: {}",
            path.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if fstat.dev() != lstat.dev() || fstat.ino() != lstat.ino() {
            return Err(HelperInstallError::InvalidInput(format!(
                "concurrent file replacement detected while hashing {field}: {}",
                path.display()
            )));
        }
    }

    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Rejects symlinks and pre-computes SHA-256 digests for the helper binary, optional core binary,
/// and optional seed geodata files BEFORE requesting macOS administrator privileges.
///
/// # Errors
/// Returns [`HelperInstallError::InvalidInput`] or [`HelperInstallError::Io`] if any source file
/// is missing, is a symlink/non-regular file, or has a disallowed geodata filename.
pub fn prepare_install_spec(
    req: &HelperInstallRequest,
) -> Result<HelperInstallSpec, HelperInstallError> {
    let helper_sha =
        hash_regular_non_symlink_file(&req.source_helper_binary, "source_helper_binary")?;
    let source_helper_binary = StagedInstallFile {
        source_path: req.source_helper_binary.clone(),
        expected_sha256: helper_sha,
    };

    let source_core_binary = match req.source_core_binary.as_deref() {
        Some(core_path) => {
            let core_sha = hash_regular_non_symlink_file(core_path, "source_core_binary")?;
            Some(StagedInstallFile {
                source_path: core_path.to_path_buf(),
                expected_sha256: core_sha,
            })
        }
        None => None,
    };

    let mut source_geodata_files = Vec::with_capacity(req.source_geodata_files.len());
    for geo_path in &req.source_geodata_files {
        let file_name = geo_path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| {
                HelperInstallError::InvalidInput(format!(
                    "source_geodata_file missing filename: {}",
                    geo_path.display()
                ))
            })?;
        if !ALLOWED_SEED_GEODATA_FILES.contains(&file_name) {
            return Err(HelperInstallError::InvalidInput(format!(
                "disallowed geodata seed filename '{file_name}'"
            )));
        }
        let geo_sha = hash_regular_non_symlink_file(geo_path, "source_geodata_file")?;
        source_geodata_files.push(StagedInstallFile {
            source_path: geo_path.clone(),
            expected_sha256: geo_sha,
        });
    }

    Ok(HelperInstallSpec {
        source_helper_binary,
        source_core_binary: source_core_binary.clone(),
        source_geodata_files,
        plist_path: PathBuf::from(DEFAULT_HELPER_PLIST_PATH),
        launchd: HelperLaunchdSpec::production(req.allow_uid, source_core_binary.is_some()),
    })
}

fn ensure_safe_removal_target<'a>(
    path: &'a Path,
    field: &str,
) -> Result<&'a str, HelperInstallError> {
    let s = validate_abs_path(path, field)?;
    let mut segments = Vec::new();
    for comp in path.components() {
        match comp {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(seg) => {
                if let Some(seg_str) = seg.to_str()
                    && !seg_str.is_empty()
                {
                    segments.push(seg_str);
                }
            }
            Component::ParentDir | Component::Prefix(_) => {
                return Err(HelperInstallError::InvalidInput(format!(
                    "{field} contains forbidden path component: {}",
                    path.display()
                )));
            }
        }
    }
    let canonical = if segments.is_empty() {
        "/".into()
    } else {
        format!("/{}", segments.join("/"))
    };
    if FORBIDDEN_REMOVAL_ROOTS.contains(&canonical.to_ascii_lowercase().as_str()) {
        return Err(HelperInstallError::InvalidInput(format!(
            "refusing unsafe removal target for {field}: {s}"
        )));
    }
    Ok(s)
}

/// Renders a valid macOS LaunchDaemon XML plist for `meowoo-helper` (passes `plutil -lint`).
///
/// # Errors
/// Returns [`HelperInstallError::InvalidInput`] if any path or label fails validation.
pub fn render_launchd_plist(spec: &HelperLaunchdSpec) -> Result<String, HelperInstallError> {
    validate_label(&spec.label)?;
    let bin = validate_abs_path(&spec.binary_path, "binary_path")?;
    let sock = validate_abs_path(&spec.socket_path, "socket_path")?;
    let root = validate_abs_path(&spec.root_dir, "root_dir")?;

    let stdout_log = spec.root_dir.join("helper.stdout.log");
    let stderr_log = spec.root_dir.join("helper.stderr.log");
    let stdout_str = validate_abs_path(&stdout_log, "stdout_log")?;
    let stderr_str = validate_abs_path(&stderr_log, "stderr_log")?;

    let mut args = vec![
        bin.to_string(),
        "--socket".into(),
        sock.to_string(),
        "--root".into(),
        root.to_string(),
        "--allow-uid".into(),
        spec.allow_uid.to_string(),
    ];
    if let Some(core_path) = &spec.bundled_core_path {
        let core_str = validate_abs_path(core_path, "bundled_core_path")?;
        args.push("--core".into());
        args.push(core_str.to_string());
    }

    let mut arg_lines = String::new();
    for arg in &args {
        let escaped = xml_escape(arg)?;
        arg_lines.push_str(&format!("    <string>{escaped}</string>\n"));
    }

    let label_xml = xml_escape(&spec.label)?;
    let stdout_xml = xml_escape(stdout_str)?;
    let stderr_xml = xml_escape(stderr_str)?;

    Ok(format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{label_xml}</string>
  <key>ProgramArguments</key>
  <array>
{arg_lines}  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
  <key>ExitTimeOut</key>
  <integer>10</integer>
  <key>StandardOutPath</key>
  <string>{stdout_xml}</string>
  <key>StandardErrorPath</key>
  <string>{stderr_xml}</string>
</dict>
</plist>
"#
    ))
}

fn push_verified_stage_copy_lines(
    lines: &mut Vec<String>,
    src: &str,
    expected_sha: &str,
    stage_name: &str,
    dst: &str,
    mode: &str,
) -> Result<String, HelperInstallError> {
    let q_src = shell_single_quote(src)?;
    let q_sha = shell_single_quote(expected_sha)?;
    let q_dst = shell_single_quote(dst)?;
    let stage_file = format!("\"$STAGE_DIR/{stage_name}\"");
    lines.push(format!("[ ! -L {q_src} ] && [ -f {q_src} ]"));
    lines.push(format!("/bin/cp -P {q_src} {stage_file}"));
    lines.push(format!("[ ! -L {stage_file} ] && [ -f {stage_file} ]"));
    lines.push(format!(
        "ACTUAL_SHA=$(/usr/bin/shasum -a 256 {stage_file} | /usr/bin/awk '{{print $1}}')"
    ));
    lines.push(format!("[ \"$ACTUAL_SHA\" = {q_sha} ]"));
    lines.push(format!("/usr/sbin/chown root:wheel {stage_file}"));
    lines.push(format!("/bin/chmod {mode} {stage_file}"));
    Ok(format!("/bin/mv -f {stage_file} {q_dst}"))
}

fn backup_install_file(
    prepare: &mut Vec<String>,
    restore: &mut Vec<String>,
    path: &str,
    name: &str,
) -> Result<(), HelperInstallError> {
    let dst = shell_single_quote(path)?;
    let backup = format!(r#""$STAGE_DIR/old-{name}""#);
    prepare.push(format!(r#"[ ! -L {dst} ]"#));
    prepare.push(format!(
        r#"if [ -e {dst} ]; then [ -f {dst} ]; /bin/cp -pP {dst} {backup}; fi"#
    ));
    restore.push(format!(
        r#"if [ -f {backup} ]; then /bin/mv -f {backup} {dst}; else /bin/rm -f {dst}; fi"#
    ));
    Ok(())
}

/// Builds a strictly single-quoted POSIX shell script to install or upgrade `meowoo-helper`
/// as a `root:wheel` LaunchDaemon with `--allow-uid`, SHA-256 verification inside a root-owned
/// `0700` staging directory, and `plutil -lint` validation.
///
/// # Errors
/// Returns [`HelperInstallError::InvalidInput`] if any path, digest, or label is invalid.
pub fn build_install_script(spec: &HelperInstallSpec) -> Result<String, HelperInstallError> {
    validate_label(&spec.launchd.label)?;
    let src_helper = validate_abs_path(
        &spec.source_helper_binary.source_path,
        "source_helper_binary",
    )?;
    let helper_sha = validate_sha256_hex(
        &spec.source_helper_binary.expected_sha256,
        "source_helper_binary.expected_sha256",
    )?;
    let plist_path = validate_abs_path(&spec.plist_path, "plist_path")?;
    let dst_bin = validate_abs_path(&spec.launchd.binary_path, "binary_path")?;
    let sock_path = validate_abs_path(&spec.launchd.socket_path, "socket_path")?;
    let root_dir = validate_abs_path(&spec.launchd.root_dir, "root_dir")?;

    let bin_parent = spec
        .launchd
        .binary_path
        .parent()
        .ok_or_else(|| HelperInstallError::InvalidInput("binary_path missing parent".into()))?;
    let bin_parent_str = validate_abs_path(bin_parent, "binary_parent")?;

    let plist_parent = spec
        .plist_path
        .parent()
        .ok_or_else(|| HelperInstallError::InvalidInput("plist_path missing parent".into()))?;
    let plist_parent_str = validate_abs_path(plist_parent, "plist_parent")?;

    let plist_xml = render_launchd_plist(&spec.launchd)?;
    let plist_b64 = STANDARD.encode(plist_xml.as_bytes());

    let service_target = format!("system/{}", spec.launchd.label);
    let q_service = shell_single_quote(&service_target)?;
    let q_bin_parent = shell_single_quote(bin_parent_str)?;
    let q_plist_parent = shell_single_quote(plist_parent_str)?;
    let q_plist = shell_single_quote(plist_path)?;
    let q_sock = shell_single_quote(sock_path)?;
    let q_bin = shell_single_quote(dst_bin)?;
    let q_root = shell_single_quote(root_dir)?;
    let q_plist_b64 = shell_single_quote(&plist_b64)?;
    let stage_template = format!("{root_dir}/.install-stage.XXXXXX");
    let q_stage_template = shell_single_quote(&stage_template)?;

    let mut lines = vec![
        "set -eu".to_string(),
        "umask 077".to_string(),
        "STAGE_DIR=''".to_string(),
        "SWAPPING=0".into(),
        r#"cleanup_tmp() {
    rc=$?
    trap - EXIT
    set +e
    if [ "$SWAPPING" = 1 ]; then restore_install; fi
    if [ -n "$STAGE_DIR" ]; then /bin/rm -rf "$STAGE_DIR"; fi
    exit "$rc"
}"#
        .into(),
        "trap cleanup_tmp EXIT".to_string(),
        format!(
            "/usr/bin/install -d -m 0755 -o root -g wheel {q_bin_parent} {q_plist_parent} {q_root}"
        ),
        format!("STAGE_DIR=$(/usr/bin/mktemp -d {q_stage_template})"),
        "/usr/sbin/chown root:wheel \"$STAGE_DIR\"".to_string(),
        "/bin/chmod 0700 \"$STAGE_DIR\"".to_string(),
    ];

    let mut restore = Vec::new();
    backup_install_file(&mut lines, &mut restore, dst_bin, "helper")?;
    backup_install_file(&mut lines, &mut restore, plist_path, "plist")?;
    let mut install = vec![push_verified_stage_copy_lines(
        &mut lines,
        src_helper,
        &helper_sha,
        "helper.bin",
        dst_bin,
        "0755",
    )?];

    if let (Some(src_core), Some(dst_core)) = (
        spec.source_core_binary.as_ref(),
        spec.launchd.bundled_core_path.as_deref(),
    ) {
        let src_core_str = validate_abs_path(&src_core.source_path, "source_core_binary")?;
        let core_sha = validate_sha256_hex(
            &src_core.expected_sha256,
            "source_core_binary.expected_sha256",
        )?;
        let dst_core_str = validate_abs_path(dst_core, "bundled_core_path")?;
        let core_parent = dst_core.parent().ok_or_else(|| {
            HelperInstallError::InvalidInput("bundled_core_path missing parent".into())
        })?;
        let core_parent_str = validate_abs_path(core_parent, "bundled_core_parent")?;
        let q_core_parent = shell_single_quote(core_parent_str)?;
        lines.push(format!(
            "/usr/bin/install -d -m 0700 -o root -g wheel {q_core_parent}"
        ));
        let pointer = format!("{root_dir}/current.json");
        let old_pointer = format!("{core_parent_str}/current.previous.json");
        let previous = format!("{dst_core_str}.previous");
        backup_install_file(&mut lines, &mut restore, dst_core_str, "core")?;
        backup_install_file(&mut lines, &mut restore, &pointer, "pointer")?;
        let pointer = shell_single_quote(&pointer)?;
        for (name, target) in [("core", &previous), ("pointer", &old_pointer)] {
            backup_install_file(&mut lines, &mut restore, target, &format!("prev-{name}"))?;
            let target = shell_single_quote(target)?;
            lines.push(format!(
                r#"if [ -f "$STAGE_DIR/old-{name}" ]; then /bin/ln "$STAGE_DIR/old-{name}" "$STAGE_DIR/prev-{name}"; fi"#
            ));
            install.push(format!(
                r#"if [ -f "$STAGE_DIR/prev-{name}" ]; then /bin/mv -f "$STAGE_DIR/prev-{name}" {target}; else /bin/rm -f {target}; fi"#
            ));
        }
        install.push(format!("/bin/rm -f {pointer}"));
        install.push(push_verified_stage_copy_lines(
            &mut lines,
            src_core_str,
            &core_sha,
            "core.bin",
            dst_core_str,
            "0755",
        )?);
    }

    if !spec.source_geodata_files.is_empty() {
        let helper_home = spec.launchd.root_dir.join("home");
        let helper_home_str = validate_abs_path(&helper_home, "helper_home_dir")?;
        let q_helper_home = shell_single_quote(helper_home_str)?;
        lines.push(format!(
            "/usr/bin/install -d -m 0700 -o root -g wheel {q_helper_home}"
        ));
        for (idx, src_geo) in spec.source_geodata_files.iter().enumerate() {
            let src_geo_str = validate_abs_path(&src_geo.source_path, "source_geodata_file")?;
            let geo_sha = validate_sha256_hex(
                &src_geo.expected_sha256,
                "source_geodata_file.expected_sha256",
            )?;
            let file_name = src_geo
                .source_path
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| {
                    HelperInstallError::InvalidInput(format!(
                        "source_geodata_file missing filename: {}",
                        src_geo.source_path.display()
                    ))
                })?;
            if !ALLOWED_SEED_GEODATA_FILES.contains(&file_name) {
                return Err(HelperInstallError::InvalidInput(format!(
                    "disallowed geodata seed filename '{file_name}'"
                )));
            }
            let dst_geo = helper_home.join(file_name);
            let dst_geo_str = validate_abs_path(&dst_geo, "dest_geodata_file")?;
            backup_install_file(&mut lines, &mut restore, dst_geo_str, &format!("geo-{idx}"))?;
            install.push(push_verified_stage_copy_lines(
                &mut lines,
                src_geo_str,
                &geo_sha,
                &format!("geo-{idx}.dat"),
                dst_geo_str,
                "0644",
            )?);
        }
    }

    lines.extend([
        format!("printf '%s' {q_plist_b64} | /usr/bin/base64 -D > \"$STAGE_DIR/launchd.plist\""),
        "/usr/bin/plutil -lint \"$STAGE_DIR/launchd.plist\" >/dev/null".to_string(),
        "/usr/sbin/chown root:wheel \"$STAGE_DIR/launchd.plist\"".to_string(),
        "/bin/chmod 0644 \"$STAGE_DIR/launchd.plist\"".to_string(),
        "stop_service() {".into(),
        format!(
            "/bin/launchctl bootout {q_service} >/dev/null 2>&1 || /bin/launchctl bootout system {q_plist} >/dev/null 2>&1 || true"
        ),
        // Quick probes for a clean exit, with 13s total for launchd's 10s ExitTimeOut.
        format!(
            "for delay in 0.05 0.10 0.15 0.20; do /bin/launchctl print {q_service} >/dev/null 2>&1 || return 0; /bin/sleep \"$delay\"; done"
        ),
        format!(
            "i=0; while [ \"$i\" -lt 25 ]; do /bin/launchctl print {q_service} >/dev/null 2>&1 || return 0; /bin/sleep 0.5; i=$((i + 1)); done; return 1"
        ),
        "}".into(),
        "restore_install() {".into(),
        "stop_service".into(),
        restore.join("\n"),
        format!("if [ -f {q_plist} ]; then /bin/launchctl bootstrap system {q_plist}; fi"),
        "}".into(),
        "stop_service".into(),
        "SWAPPING=1".into(),
    ]);
    lines.extend(install);
    lines.extend([
        format!("/bin/mv -f \"$STAGE_DIR/launchd.plist\" {q_plist}"),
        format!("/bin/rm -f {q_sock}"),
        format!("/bin/launchctl enable {q_service} >/dev/null 2>&1 || true"),
        format!("/bin/launchctl bootstrap system {q_plist}"),
        format!("{q_bin} --wait-ready --socket {q_sock}"),
        "SWAPPING=0".into(),
        "printf '%s\\n' 'meowoo-helper installed'".to_string(),
    ]);

    Ok(lines.join("\n"))
}

/// Builds a strictly single-quoted POSIX shell script to `launchctl bootout` and remove the
/// `meowoo-helper` plist, binary, Unix socket, and helper data directory.
///
/// # Errors
/// Returns [`HelperInstallError::InvalidInput`] if any path is invalid or points to a system root.
pub fn build_uninstall_script(spec: &HelperUninstallSpec) -> Result<String, HelperInstallError> {
    validate_label(&spec.label)?;
    let plist_path = ensure_safe_removal_target(&spec.plist_path, "plist_path")?;
    let bin_path = ensure_safe_removal_target(&spec.binary_path, "binary_path")?;
    let sock_path = ensure_safe_removal_target(&spec.socket_path, "socket_path")?;
    let root_dir = ensure_safe_removal_target(&spec.root_dir, "root_dir")?;

    let service_target = format!("system/{}", spec.label);
    let q_service = shell_single_quote(&service_target)?;
    let q_plist = shell_single_quote(plist_path)?;
    let q_bin = shell_single_quote(bin_path)?;
    let q_sock = shell_single_quote(sock_path)?;
    let q_root = shell_single_quote(root_dir)?;

    let lines = [
        "set -eu".to_string(),
        format!(
            "/bin/launchctl bootout {q_service} >/dev/null 2>&1 || /bin/launchctl bootout system {q_plist} >/dev/null 2>&1 || true"
        ),
        format!(
            "i=0; while [ \"$i\" -lt 26 ]; do /bin/launchctl print {q_service} >/dev/null 2>&1 || break; /bin/sleep 0.5; i=$((i + 1)); done"
        ),
        format!("/bin/launchctl disable {q_service} >/dev/null 2>&1 || true"),
        format!("/bin/rm -f {q_plist} {q_bin} {q_sock}"),
        format!("/bin/rm -rf {q_root}"),
        "printf '%s\\n' 'meowoo-helper uninstalled'".to_string(),
    ];

    Ok(lines.join("\n"))
}

/// Executes a controlled shell script via macOS native administrator authorization (`osascript`),
/// logging the action and outcome without ever calling `sudo`.
///
/// # Errors
/// Returns [`HelperInstallError::UserCanceled`] if the user cancels the dialog, or
/// [`HelperInstallError::AuthorizationFailed`] on execution failure.
pub fn run_authorized_shell_script(
    action: &str,
    shell_script: &str,
    prompt: &str,
    log_file: Option<&Path>,
) -> Result<String, HelperInstallError> {
    if !cfg!(target_os = "macos") {
        return Err(HelperInstallError::UnsupportedPlatform);
    }

    let osascript_source = build_osascript_admin_source(shell_script, prompt)?;
    info!(
        action,
        script_bytes = shell_script.len(),
        "requesting one-time macOS administrator authorization for meowoo-helper"
    );
    append_install_log(
        log_file,
        &format!("START action={action} script_bytes={}", shell_script.len()),
    );

    let out = Command::new("/usr/bin/osascript")
        .arg("-e")
        .arg(&osascript_source)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()?;

    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();

    if out.status.success() {
        info!(action, "macOS administrator authorization succeeded");
        append_install_log(log_file, &format!("OK action={action} stdout={stdout}"));
        return Ok(stdout);
    }

    if is_osascript_user_cancel(&stderr) {
        info!(action, "user canceled macOS administrator authorization");
        append_install_log(log_file, &format!("CANCELED action={action}"));
        return Err(HelperInstallError::UserCanceled);
    }

    warn!(action, stderr = %stderr, "macOS administrator authorization failed");
    append_install_log(log_file, &format!("ERR action={action} stderr={stderr}"));
    let detail = if stderr.is_empty() {
        format!("osascript exited with status {}", out.status)
    } else {
        stderr
    };
    Err(HelperInstallError::AuthorizationFailed(detail))
}

fn is_osascript_user_cancel(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("user canceled") || lower.contains("(-128)") || stderr.contains("用户已取消")
}

fn append_install_log(log_file: Option<&Path>, line: &str) {
    let Some(path) = log_file else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "[{ts}] {line}");
    }
}

/// Request payload for installing or upgrading `meowoo-helper`.
#[derive(Clone, Debug)]
pub struct HelperInstallRequest {
    pub source_helper_binary: PathBuf,
    pub source_core_binary: Option<PathBuf>,
    pub source_geodata_files: Vec<PathBuf>,
    pub allow_uid: u32,
    pub log_file: Option<PathBuf>,
}

/// Platform abstraction for installing and uninstalling the privileged LaunchDaemon.
pub trait HelperServiceInstaller: Send + Sync {
    fn install(&self, req: &HelperInstallRequest) -> Result<(), HelperInstallError>;
    fn uninstall(&self, log_file: Option<&Path>) -> Result<(), HelperInstallError>;
}

/// Production macOS installer using one-time native `osascript` administrator authorization.
#[derive(Clone, Copy, Debug, Default)]
pub struct MacHelperInstaller;

impl HelperServiceInstaller for MacHelperInstaller {
    fn install(&self, req: &HelperInstallRequest) -> Result<(), HelperInstallError> {
        let spec = prepare_install_spec(req)?;
        let script = build_install_script(&spec)?;
        run_authorized_shell_script(
            "install_helper",
            &script,
            "Meowoo 需要一次管理员授权以安装特权助手（meowoo-helper），用于托管 TUN 模式虚拟网卡与内核。",
            req.log_file.as_deref(),
        )?;
        Ok(())
    }

    fn uninstall(&self, log_file: Option<&Path>) -> Result<(), HelperInstallError> {
        let spec = HelperUninstallSpec::default();
        let script = build_uninstall_script(&spec)?;
        run_authorized_shell_script(
            "uninstall_helper",
            &script,
            "Meowoo 需要一次管理员授权以停止并移除特权助手（meowoo-helper）及其系统配置。",
            log_file,
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;

    #[test]
    fn shell_single_quote_neutralizes_metacharacters_and_rejects_nul() {
        assert_eq!(shell_single_quote("plain").unwrap(), "'plain'");
        assert_eq!(
            shell_single_quote("/Applications/Meowoo's App/$(rm -rf /) `id` \"x\"").unwrap(),
            "'/Applications/Meowoo'\\''s App/$(rm -rf /) `id` \"x\"'"
        );
        assert!(shell_single_quote("bad\0path").is_err());
    }

    #[test]
    fn endpoint_policy_strictly_isolates_dev_headless_and_custom_data_dir() {
        assert!(matches!(
            resolve_helper_endpoint(None, true, false, false),
            HelperEndpointPolicy::DisabledForIsolation { .. }
        ));
        assert!(matches!(
            resolve_helper_endpoint(None, false, true, false),
            HelperEndpointPolicy::DisabledForIsolation { .. }
        ));
        assert!(matches!(
            resolve_helper_endpoint(None, false, false, true),
            HelperEndpointPolicy::DisabledForIsolation { .. }
        ));
        assert_eq!(
            resolve_helper_endpoint(Some(OsStr::new("/tmp/test-helper.sock")), true, true, true),
            HelperEndpointPolicy::IsolatedOverride(PathBuf::from("/tmp/test-helper.sock"))
        );
        assert_eq!(
            resolve_helper_endpoint(None, false, false, false),
            HelperEndpointPolicy::Production {
                socket_path: PathBuf::from(DEFAULT_HELPER_SOCKET_PATH),
                plist_path: PathBuf::from(DEFAULT_HELPER_PLIST_PATH),
            }
        );
        assert_eq!(
            resolve_helper_endpoint(Some(OsStr::new("   ")), true, false, false),
            HelperEndpointPolicy::DisabledForIsolation {
                reason: "MEOWOO_DEV 模式默认隔离宿主机特权助手",
            }
        );
    }

    #[test]
    fn launchd_plist_renders_allow_uid_escapes_xml_and_passes_plutil_lint() {
        let spec = HelperLaunchdSpec {
            label: HELPER_LABEL.into(),
            binary_path: PathBuf::from(DEFAULT_HELPER_BIN_PATH),
            socket_path: PathBuf::from(DEFAULT_HELPER_SOCKET_PATH),
            root_dir: PathBuf::from("/Library/Application Support/Meowoo & Helper's Dir"),
            allow_uid: 501,
            bundled_core_path: Some(PathBuf::from(DEFAULT_HELPER_BUNDLED_CORE_PATH)),
        };
        let plist = render_launchd_plist(&spec).expect("render plist");
        assert!(plist.contains("<string>app.meowoo.helper</string>"));
        assert!(plist.contains("<string>--allow-uid</string>"));
        assert!(plist.contains("<string>501</string>"));
        assert!(plist.contains("<string>--core</string>"));
        assert!(plist.contains("Meowoo &amp; Helper&apos;s Dir"));

        #[cfg(target_os = "macos")]
        {
            let tmp = tempfile::tempdir().expect("tempdir");
            let plist_file = tmp.path().join("app.meowoo.helper.plist");
            fs::write(&plist_file, &plist).expect("write plist");
            let out = Command::new("/usr/bin/plutil")
                .arg("-lint")
                .arg(&plist_file)
                .output()
                .expect("run plutil -lint");
            assert!(
                out.status.success(),
                "plutil -lint failed: stdout={} stderr={}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn install_script_restores_files_and_restarts_previous_helper_if_bootstrap_fails() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path();
        let root = base.join("helper root");
        let bundled = root.join("bundled");
        std::fs::create_dir_all(&bundled).unwrap();
        std::fs::create_dir_all(root.join("home")).unwrap();
        let req = HelperInstallRequest {
            source_helper_binary: base.join("new-helper"),
            source_core_binary: Some(base.join("new-core")),
            source_geodata_files: vec![base.join("Country.mmdb")],
            allow_uid: 501,
            log_file: None,
        };
        std::fs::write(
            &req.source_helper_binary,
            r#"#!/bin/sh
            [ "$1" = --wait-ready ] && [ "$2" = --socket ] || exit 2
            exit "$PROBE_RESULT"
        "#,
        )
        .unwrap();
        std::fs::write(req.source_core_binary.as_ref().unwrap(), "candidate core").unwrap();
        std::fs::write(&req.source_geodata_files[0], "candidate geo").unwrap();
        let mut spec = prepare_install_spec(&req).unwrap();
        spec.launchd = HelperLaunchdSpec {
            label: "test.meowoo.isolated".into(),
            binary_path: base.join("helper"),
            socket_path: base.join("helper.sock"),
            root_dir: root.clone(),
            allow_uid: 501,
            bundled_core_path: Some(bundled.join("meow")),
        };
        spec.plist_path = base.join("helper.plist");
        let files = [
            (spec.launchd.binary_path.clone(), "old helper"),
            (spec.plist_path.clone(), "old plist"),
            (bundled.join("meow"), "old core"),
            (root.join("current.json"), "old pointer"),
            (bundled.join("meow.previous"), "older core"),
            (bundled.join("current.previous.json"), "older pointer"),
            (root.join("home/Country.mmdb"), "old geo"),
        ];
        for (path, content) in &files {
            std::fs::write(path, content).unwrap();
        }
        let script = build_install_script(&spec)
            .unwrap()
            .replace("/bin/launchctl", "mock_service")
            .replace(
                "/usr/bin/install -d -m 0755 -o root -g wheel",
                "/bin/mkdir -p",
            )
            .replace(
                "/usr/bin/install -d -m 0700 -o root -g wheel",
                "/bin/mkdir -p",
            )
            .lines()
            .filter(|l| !l.starts_with("/usr/sbin/chown "))
            .collect::<Vec<_>>()
            .join("\n");
        for forbidden in [
            "launchctl",
            "chown",
            "/usr/bin/install",
            "/Library/",
            "/var/run/",
        ] {
            assert!(!script.contains(forbidden));
        }
        let run = |fail, probe_result| {
            let mock = r#"mock_service() {
                case "$1" in
                    print) return 1 ;;
                    bootstrap)
                        if [ "$FAIL_ONCE" = 1 ]; then FAIL_ONCE=0; return 17; fi
                        /bin/cp "$3" started.plist ;;
                esac
            }"#;
            Command::new("/bin/sh")
                .current_dir(base)
                .env("FAIL_ONCE", if fail { "1" } else { "0" })
                .env("PROBE_RESULT", probe_result)
                .arg("-c")
                .arg(format!("{mock}\n{script}"))
                .output()
                .unwrap()
        };
        for (fail, probe, expected) in [(true, "0", 17), (false, "23", 23)] {
            let failure = run(fail, probe);
            assert_eq!(failure.status.code(), Some(expected), "{failure:?}");
            assert_eq!(
                std::fs::read_to_string(base.join("started.plist")).unwrap(),
                "old plist"
            );
            for (path, content) in &files {
                assert_eq!(std::fs::read_to_string(path).unwrap(), *content);
            }
        }
        let success = run(false, "0");
        assert!(success.status.success(), "{success:?}");
        assert_eq!(
            std::fs::read_to_string(bundled.join("meow")).unwrap(),
            "candidate core"
        );
        assert_eq!(
            std::fs::read_to_string(bundled.join("meow.previous")).unwrap(),
            "old core"
        );
        assert_eq!(
            std::fs::read_to_string(bundled.join("current.previous.json")).unwrap(),
            "old pointer"
        );
        assert!(!root.join("current.json").exists());
    }

    #[test]
    fn install_and_uninstall_scripts_are_quoted_verify_sha256_never_use_sudo_or_cp_l() {
        let helper_sha = "a".repeat(64);
        let core_sha = "b".repeat(64);
        let geo_sha = "c".repeat(64);
        let install_spec = HelperInstallSpec {
            source_helper_binary: StagedInstallFile {
                source_path: PathBuf::from("/tmp/Meowoo's Build/meowoo-helper"),
                expected_sha256: helper_sha.clone(),
            },
            source_core_binary: Some(StagedInstallFile {
                source_path: PathBuf::from("/tmp/Meowoo's Build/meow"),
                expected_sha256: core_sha.clone(),
            }),
            source_geodata_files: vec![StagedInstallFile {
                source_path: PathBuf::from("/tmp/Meowoo's Build/Country.mmdb"),
                expected_sha256: geo_sha.clone(),
            }],
            plist_path: PathBuf::from(DEFAULT_HELPER_PLIST_PATH),
            launchd: HelperLaunchdSpec::production(501, true),
        };
        let install_script = build_install_script(&install_spec).expect("build install script");
        assert!(!install_script.contains("sudo"));
        assert!(!install_script.contains("/bin/cp -L"));
        assert!(!install_script.contains("kickstart"));
        assert!(install_script.contains("/bin/cp -P"));
        assert!(install_script.contains("/usr/bin/mktemp -d"));
        assert!(install_script.contains("/bin/chmod 0700 \"$STAGE_DIR\""));
        assert!(install_script.contains("/usr/bin/shasum -a 256"));
        assert!(install_script.contains(&format!("'{helper_sha}'")));
        assert!(install_script.contains(&format!("'{core_sha}'")));
        assert!(install_script.contains(&format!("'{geo_sha}'")));
        assert!(install_script.contains("'/tmp/Meowoo'\\''s Build/meowoo-helper'"));
        assert!(install_script.contains("'/tmp/Meowoo'\\''s Build/meow'"));
        assert!(install_script.contains("'/tmp/Meowoo'\\''s Build/Country.mmdb'"));
        assert!(
            install_script
                .contains("'/Library/Application Support/MeowooHelper/home/Country.mmdb'")
        );
        assert!(install_script.contains("[ ! -L '/tmp/Meowoo'\\''s Build/meowoo-helper' ]"));
        assert!(install_script.contains("[ ! -L '/tmp/Meowoo'\\''s Build/Country.mmdb' ]"));
        assert!(install_script.contains("for delay in 0.05 0.10 0.15 0.20"));
        assert!(install_script.contains("-lt 25"));
        assert!(install_script.contains("/usr/bin/plutil -lint"));
        assert!(install_script.contains("/usr/sbin/chown root:wheel"));
        assert!(install_script.contains("/bin/launchctl bootstrap system"));
        assert!(install_script.contains("trap cleanup_tmp EXIT"));
        let stop = install_script.find("/bin/launchctl bootout").unwrap();
        let backup = install_script.find("old-core").unwrap();
        assert!(install_script.rfind("/usr/bin/shasum").unwrap() < stop);
        assert!(install_script.find("/usr/bin/plutil -lint").unwrap() < stop);
        assert!(
            backup < stop
                && stop
                    < install_script
                        .find(r#"/bin/mv -f "$STAGE_DIR/core.bin""#)
                        .unwrap()
        );
        assert!(install_script.contains("current.previous.json"));

        #[cfg(unix)]
        {
            let sh_check = Command::new("/bin/sh")
                .arg("-n")
                .arg("-c")
                .arg(&install_script)
                .status()
                .expect("run sh -n on install script");
            assert!(sh_check.success(), "install script failed /bin/sh -n");
        }

        let bad_sha = HelperInstallSpec {
            source_helper_binary: StagedInstallFile {
                source_path: PathBuf::from("/tmp/meowoo-helper"),
                expected_sha256: "not-a-sha256".into(),
            },
            ..install_spec.clone()
        };
        assert!(build_install_script(&bad_sha).is_err());

        let bad_geo = HelperInstallSpec {
            source_geodata_files: vec![StagedInstallFile {
                source_path: PathBuf::from("/tmp/etc/passwd"),
                expected_sha256: geo_sha,
            }],
            ..install_spec
        };
        assert!(build_install_script(&bad_geo).is_err());

        let uninstall_script =
            build_uninstall_script(&HelperUninstallSpec::default()).expect("build uninstall");
        assert!(!uninstall_script.contains("sudo"));
        assert!(uninstall_script.contains("/bin/launchctl bootout"));
        assert!(uninstall_script.contains("-lt 26"));
        assert!(uninstall_script.contains("'/Library/LaunchDaemons/app.meowoo.helper.plist'"));
        assert!(uninstall_script.contains("'/Library/PrivilegedHelperTools/app.meowoo.helper'"));
        assert!(uninstall_script.contains("'/var/run/meowoo-helper.sock'"));
        assert!(uninstall_script.contains("'/Library/Application Support/MeowooHelper'"));

        #[cfg(unix)]
        {
            let sh_check = Command::new("/bin/sh")
                .arg("-n")
                .arg("-c")
                .arg(&uninstall_script)
                .status()
                .expect("run sh -n on uninstall script");
            assert!(sh_check.success(), "uninstall script failed /bin/sh -n");
        }

        for bad_root in [
            "/",
            "//",
            "/Library",
            "//Library",
            "/Library/.",
            "/library",
            "/LIBRARY/Application Support/",
            "/Library/./LaunchDaemons",
            "/private/tmp",
            "/PRIVATE/VAR/RUN/.",
        ] {
            let bad_uninstall = HelperUninstallSpec {
                root_dir: PathBuf::from(bad_root),
                ..HelperUninstallSpec::default()
            };
            assert!(
                build_uninstall_script(&bad_uninstall).is_err(),
                "dangerous root '{bad_root}' must be rejected"
            );
        }

        // AppleScript wrapper safely quotes multiline scripts and prompts.
        let osa = build_osascript_admin_source(&install_script, "安装 \"Meowoo\" 特权助手")
            .expect("osascript source");
        assert!(osa.contains("with administrator privileges"));
        assert!(osa.contains("linefeed"));
        assert!(osa.contains("\\\"Meowoo\\\""));
    }

    #[test]
    fn locate_helper_binary_disables_env_in_release_and_rejects_symlinks() {
        let dir = tempfile::tempdir().expect("tempdir");
        let app_contents = dir.path().join("Meowoo.app/Contents");
        let exe_dir = app_contents.join("MacOS");
        let helper_dir = app_contents.join("Resources/helper");
        fs::create_dir_all(&exe_dir).unwrap();
        fs::create_dir_all(&helper_dir).unwrap();
        let fake_exe = exe_dir.join("meowoo");
        let bundled_helper = helper_dir.join("meowoo-helper");
        let env_helper = dir.path().join("env-helper");
        fs::write(&fake_exe, b"exe").unwrap();
        fs::write(&bundled_helper, b"bundled").unwrap();
        fs::write(&env_helper, b"env").unwrap();

        assert_eq!(
            locate_helper_binary_with_policy(Some(env_helper.as_os_str()), Some(&fake_exe), false,),
            Some(bundled_helper.clone())
        );

        assert_eq!(
            locate_helper_binary_with_policy(Some(env_helper.as_os_str()), Some(&fake_exe), true),
            Some(env_helper.clone())
        );

        #[cfg(unix)]
        {
            let sym_env = dir.path().join("sym-env-helper");
            std::os::unix::fs::symlink(&env_helper, &sym_env).unwrap();
            assert_eq!(
                locate_helper_binary_with_policy(Some(sym_env.as_os_str()), Some(&fake_exe), true),
                None,
                "symlink env override must be rejected"
            );

            fs::remove_file(&bundled_helper).unwrap();
            std::os::unix::fs::symlink(&env_helper, &bundled_helper).unwrap();
            assert_eq!(
                locate_helper_binary_with_policy(None, Some(&fake_exe), false),
                None,
                "symlink bundled helper must be rejected"
            );
        }
    }

    #[test]
    fn prepare_install_spec_computes_sha256_and_rejects_symlinks() {
        let dir = tempfile::tempdir().expect("tempdir");
        let helper = dir.path().join("meowoo-helper");
        let core = dir.path().join("meow");
        let mmdb = dir.path().join("Country.mmdb");
        fs::write(&helper, b"helper-bytes").unwrap();
        fs::write(&core, b"core-bytes").unwrap();
        fs::write(&mmdb, b"mmdb-bytes").unwrap();

        let req = HelperInstallRequest {
            source_helper_binary: helper.clone(),
            source_core_binary: Some(core.clone()),
            source_geodata_files: vec![mmdb.clone()],
            allow_uid: 501,
            log_file: None,
        };
        let spec = prepare_install_spec(&req).expect("prepare spec");
        assert_eq!(
            spec.source_helper_binary.expected_sha256,
            hex::encode(Sha256::digest(b"helper-bytes"))
        );
        assert_eq!(
            spec.source_core_binary
                .as_ref()
                .expect("core")
                .expected_sha256,
            hex::encode(Sha256::digest(b"core-bytes"))
        );
        assert_eq!(
            spec.source_geodata_files[0].expected_sha256,
            hex::encode(Sha256::digest(b"mmdb-bytes"))
        );

        #[cfg(unix)]
        {
            let sym_helper = dir.path().join("sym-helper");
            std::os::unix::fs::symlink(&helper, &sym_helper).unwrap();
            assert!(
                prepare_install_spec(&HelperInstallRequest {
                    source_helper_binary: sym_helper,
                    ..req.clone()
                })
                .is_err(),
                "symlink helper binary must be rejected"
            );

            let sym_core = dir.path().join("sym-core");
            std::os::unix::fs::symlink(&core, &sym_core).unwrap();
            assert!(
                prepare_install_spec(&HelperInstallRequest {
                    source_core_binary: Some(sym_core),
                    ..req.clone()
                })
                .is_err(),
                "symlink core binary must be rejected"
            );

            let geo_dir = dir.path().join("geo");
            fs::create_dir_all(&geo_dir).unwrap();
            let sym_mmdb = geo_dir.join("Country.mmdb");
            std::os::unix::fs::symlink(&mmdb, &sym_mmdb).unwrap();
            assert!(
                prepare_install_spec(&HelperInstallRequest {
                    source_geodata_files: vec![sym_mmdb],
                    ..req
                })
                .is_err(),
                "symlink geodata file must be rejected"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn staged_copy_shell_snippet_rejects_tampered_file_and_symlink_swap() {
        let dir = tempfile::tempdir().expect("tempdir");
        let src = dir.path().join("payload.bin");
        let dst = dir.path().join("installed.bin");
        fs::write(&src, b"original-helper").unwrap();
        let expected_sha = hex::encode(Sha256::digest(b"original-helper"));

        let run_snippet = |source: &Path, sha: &str, dest: &Path| {
            let stage_tmpl = dir.path().join(".stage.XXXXXX");
            let q_tmpl = shell_single_quote(&stage_tmpl.to_string_lossy()).unwrap();
            let mut lines = vec![
                "set -eu".to_string(),
                format!("STAGE_DIR=$(/usr/bin/mktemp -d {q_tmpl})"),
                "trap '/bin/rm -rf \"$STAGE_DIR\"' EXIT".to_string(),
                "/bin/chmod 0700 \"$STAGE_DIR\"".to_string(),
            ];
            let mut copy_lines = Vec::new();
            let install = push_verified_stage_copy_lines(
                &mut copy_lines,
                &source.to_string_lossy(),
                sha,
                "item",
                &dest.to_string_lossy(),
                "0755",
            )
            .unwrap();
            copy_lines.push(install);
            for line in copy_lines {
                if !line.starts_with("/usr/sbin/chown ") {
                    lines.push(line);
                }
            }
            Command::new("/bin/sh")
                .arg("-c")
                .arg(lines.join("\n"))
                .status()
                .expect("run staged copy snippet")
        };

        assert!(run_snippet(&src, &expected_sha, &dst).success());
        assert_eq!(fs::read(&dst).unwrap(), b"original-helper");

        fs::write(&src, b"trojan-helper").unwrap();
        assert!(!run_snippet(&src, &expected_sha, &dst).success());
        assert_eq!(fs::read(&dst).unwrap(), b"original-helper");

        let sym = dir.path().join("sym.bin");
        std::os::unix::fs::symlink(&src, &sym).unwrap();
        assert!(!run_snippet(&sym, &expected_sha, &dst).success());
    }

    #[test]
    fn current_uid_lookup_succeeds_is_cached_and_user_cancel_is_detected() {
        let uid1 = current_effective_uid().expect("uid lookup 1");
        let uid2 = current_effective_uid().expect("uid lookup 2 (cached)");
        assert_eq!(uid1, uid2);
        assert!(uid1 < u32::MAX);
        assert!(is_osascript_user_cancel(
            "execution error: User canceled. (-128)"
        ));
        assert!(is_osascript_user_cancel("用户已取消。 (-128)"));
        assert!(!is_osascript_user_cancel("permission denied"));
    }

    #[test]
    fn collect_seed_geodata_files_filters_allowlist_and_skips_symlinks() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mmdb = dir.path().join("Country.mmdb");
        let extra = dir.path().join("other.db");
        fs::write(&mmdb, b"mmdb-bytes").expect("write mmdb");
        fs::write(&extra, b"other-bytes").expect("write other");

        #[cfg(unix)]
        {
            let link = dir.path().join("geosite.dat");
            std::os::unix::fs::symlink(&mmdb, &link).expect("symlink geosite.dat");
        }

        let collected = collect_seed_geodata_files(dir.path());
        assert_eq!(collected, vec![mmdb]);
    }
}
