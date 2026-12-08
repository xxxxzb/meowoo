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
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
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

const FORBIDDEN_REMOVAL_ROOTS: &[&str] = &[
    "/",
    "/Library",
    "/Library/LaunchDaemons",
    "/Library/Application Support",
    "/Library/PrivilegedHelperTools",
    "/System",
    "/Users",
    "/Applications",
    "/var",
    "/var/run",
    "/private",
    "/private/var",
    "/private/var/run",
    "/tmp",
    "/usr",
];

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

/// Locates the `meowoo-helper` binary to install:
/// `MEOWOO_HELPER_BINARY` -> `Meowoo.app/Contents/Resources/helper/meowoo-helper` -> sibling of `current_exe`.
#[must_use]
pub fn locate_helper_binary() -> Option<PathBuf> {
    if let Some(env_bin) = std::env::var_os(ENV_HELPER_BINARY)
        && !env_bin.to_string_lossy().trim().is_empty()
    {
        let p = PathBuf::from(env_bin);
        return p.is_file().then_some(p);
    }
    let exe = std::env::current_exe().ok()?;
    if let Some(contents) = exe.parent().and_then(Path::parent) {
        let bundled = contents.join("Resources/helper/meowoo-helper");
        if bundled.is_file() {
            return Some(bundled);
        }
    }
    let sibling = exe.parent()?.join("meowoo-helper");
    sibling.is_file().then_some(sibling)
}

/// Returns the current process's effective UID without `unsafe` code.
///
/// # Errors
/// Returns [`HelperInstallError::UidLookupFailed`] if `/usr/bin/id -u` fails or returns non-numeric output.
pub fn current_effective_uid() -> Result<u32, HelperInstallError> {
    let id_bin = if Path::new("/usr/bin/id").is_file() {
        "/usr/bin/id"
    } else {
        "id"
    };
    let out = Command::new(id_bin)
        .arg("-u")
        .stdin(Stdio::null())
        .output()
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

/// Full specification for generating the one-time privileged install script.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HelperInstallSpec {
    pub source_helper_binary: PathBuf,
    pub source_core_binary: Option<PathBuf>,
    pub source_geodata_files: Vec<PathBuf>,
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

fn ensure_safe_removal_target<'a>(
    path: &'a Path,
    field: &str,
) -> Result<&'a str, HelperInstallError> {
    let s = validate_abs_path(path, field)?;
    let normalized = s.trim_end_matches('/');
    let check = if normalized.is_empty() {
        "/"
    } else {
        normalized
    };
    if FORBIDDEN_REMOVAL_ROOTS.contains(&check) {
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

/// Builds a strictly single-quoted POSIX shell script to install or upgrade `meowoo-helper`
/// as a `root:wheel` LaunchDaemon with `--allow-uid` and `plutil -lint` validation.
///
/// # Errors
/// Returns [`HelperInstallError::InvalidInput`] if any path or label is invalid.
pub fn build_install_script(spec: &HelperInstallSpec) -> Result<String, HelperInstallError> {
    validate_label(&spec.launchd.label)?;
    let src_helper = validate_abs_path(&spec.source_helper_binary, "source_helper_binary")?;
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
    let q_src_helper = shell_single_quote(src_helper)?;
    let q_dst_bin = shell_single_quote(dst_bin)?;
    let q_bin_parent = shell_single_quote(bin_parent_str)?;
    let q_plist_parent = shell_single_quote(plist_parent_str)?;
    let q_plist = shell_single_quote(plist_path)?;
    let q_sock = shell_single_quote(sock_path)?;
    let q_root = shell_single_quote(root_dir)?;
    let q_plist_b64 = shell_single_quote(&plist_b64)?;

    let mut lines = vec![
        "set -eu".to_string(),
        "umask 022".to_string(),
        "HELPER_TMP=''".to_string(),
        "CORE_TMP=''".to_string(),
        "GEO_TMP=''".to_string(),
        "PLIST_TMP=''".to_string(),
        "cleanup_tmp() { [ -n \"$HELPER_TMP\" ] && /bin/rm -f \"$HELPER_TMP\"; [ -n \"$CORE_TMP\" ] && /bin/rm -f \"$CORE_TMP\"; [ -n \"$GEO_TMP\" ] && /bin/rm -f \"$GEO_TMP\"; [ -n \"$PLIST_TMP\" ] && /bin/rm -f \"$PLIST_TMP\"; }".to_string(),
        "trap cleanup_tmp EXIT".to_string(),
        format!("[ -f {q_src_helper} ]"),
        format!(
            "/bin/launchctl bootout {q_service} >/dev/null 2>&1 || /bin/launchctl bootout system {q_plist} >/dev/null 2>&1 || true"
        ),
        format!(
            "for _ in 1 2 3 4 5 6 7 8 9 10; do /bin/launchctl print {q_service} >/dev/null 2>&1 || break; /bin/sleep 0.5; done"
        ),
        format!(
            "/usr/bin/install -d -m 0755 -o root -g wheel {q_bin_parent} {q_plist_parent} {q_root}"
        ),
        format!("HELPER_TMP={q_dst_bin}\".tmp.$$\""),
        format!("/bin/cp -L {q_src_helper} \"$HELPER_TMP\""),
        "/usr/sbin/chown root:wheel \"$HELPER_TMP\"".to_string(),
        "/bin/chmod 0755 \"$HELPER_TMP\"".to_string(),
        format!("/bin/mv -f \"$HELPER_TMP\" {q_dst_bin}"),
    ];

    if let (Some(src_core), Some(dst_core)) = (
        spec.source_core_binary.as_deref(),
        spec.launchd.bundled_core_path.as_deref(),
    ) {
        let src_core_str = validate_abs_path(src_core, "source_core_binary")?;
        let dst_core_str = validate_abs_path(dst_core, "bundled_core_path")?;
        let core_parent = dst_core.parent().ok_or_else(|| {
            HelperInstallError::InvalidInput("bundled_core_path missing parent".into())
        })?;
        let core_parent_str = validate_abs_path(core_parent, "bundled_core_parent")?;
        let q_src_core = shell_single_quote(src_core_str)?;
        let q_dst_core = shell_single_quote(dst_core_str)?;
        let q_core_parent = shell_single_quote(core_parent_str)?;
        lines.push(format!("[ -f {q_src_core} ]"));
        lines.push(format!(
            "/usr/bin/install -d -m 0700 -o root -g wheel {q_core_parent}"
        ));
        lines.push(format!("CORE_TMP={q_dst_core}\".tmp.$$\""));
        lines.push(format!("/bin/cp -L {q_src_core} \"$CORE_TMP\""));
        lines.push("/usr/sbin/chown root:wheel \"$CORE_TMP\"".to_string());
        lines.push("/bin/chmod 0755 \"$CORE_TMP\"".to_string());
        lines.push(format!("/bin/mv -f \"$CORE_TMP\" {q_dst_core}"));
    }

    if !spec.source_geodata_files.is_empty() {
        let helper_home = spec.launchd.root_dir.join("home");
        let helper_home_str = validate_abs_path(&helper_home, "helper_home_dir")?;
        let q_helper_home = shell_single_quote(helper_home_str)?;
        lines.push(format!(
            "/usr/bin/install -d -m 0700 -o root -g wheel {q_helper_home}"
        ));
        for src_geo in &spec.source_geodata_files {
            let src_geo_str = validate_abs_path(src_geo, "source_geodata_file")?;
            let file_name = src_geo
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| {
                    HelperInstallError::InvalidInput(format!(
                        "source_geodata_file missing filename: {}",
                        src_geo.display()
                    ))
                })?;
            if !ALLOWED_SEED_GEODATA_FILES.contains(&file_name) {
                return Err(HelperInstallError::InvalidInput(format!(
                    "disallowed geodata seed filename '{file_name}'"
                )));
            }
            let dst_geo = helper_home.join(file_name);
            let dst_geo_str = validate_abs_path(&dst_geo, "dest_geodata_file")?;
            let q_src_geo = shell_single_quote(src_geo_str)?;
            let q_dst_geo = shell_single_quote(dst_geo_str)?;
            lines.push(format!(
                "if [ -f {q_src_geo} ] && [ ! -L {q_src_geo} ]; then"
            ));
            lines.push(format!("  GEO_TMP={q_dst_geo}\".tmp.$$\""));
            lines.push(format!("  /bin/cp {q_src_geo} \"$GEO_TMP\""));
            lines.push("  /usr/sbin/chown root:wheel \"$GEO_TMP\"".to_string());
            lines.push("  /bin/chmod 0644 \"$GEO_TMP\"".to_string());
            lines.push(format!("  /bin/mv -f \"$GEO_TMP\" {q_dst_geo}"));
            lines.push("  GEO_TMP=''".to_string());
            lines.push("fi".to_string());
        }
    }

    lines.extend([
        format!("PLIST_TMP={q_plist}\".tmp.$$\""),
        format!("printf '%s' {q_plist_b64} | /usr/bin/base64 -D > \"$PLIST_TMP\""),
        "/usr/bin/plutil -lint \"$PLIST_TMP\" >/dev/null".to_string(),
        "/usr/sbin/chown root:wheel \"$PLIST_TMP\"".to_string(),
        "/bin/chmod 0644 \"$PLIST_TMP\"".to_string(),
        format!("/bin/mv -f \"$PLIST_TMP\" {q_plist}"),
        format!("/bin/rm -f {q_sock}"),
        format!("/bin/launchctl enable {q_service} >/dev/null 2>&1 || true"),
        format!("/bin/launchctl bootstrap system {q_plist}"),
        format!("/bin/launchctl kickstart -k {q_service} >/dev/null 2>&1 || true"),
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
            "for _ in 1 2 3 4 5 6 7 8 9 10; do /bin/launchctl print {q_service} >/dev/null 2>&1 || break; /bin/sleep 0.5; done"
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
        let spec = HelperInstallSpec {
            source_helper_binary: req.source_helper_binary.clone(),
            source_core_binary: req.source_core_binary.clone(),
            source_geodata_files: req.source_geodata_files.clone(),
            plist_path: PathBuf::from(DEFAULT_HELPER_PLIST_PATH),
            launchd: HelperLaunchdSpec::production(req.allow_uid, req.source_core_binary.is_some()),
        };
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

    #[test]
    fn install_and_uninstall_scripts_are_quoted_never_use_sudo_and_guard_dangerous_roots() {
        let install_spec = HelperInstallSpec {
            source_helper_binary: PathBuf::from("/tmp/Meowoo's Build/meowoo-helper"),
            source_core_binary: Some(PathBuf::from("/tmp/Meowoo's Build/meow")),
            source_geodata_files: vec![PathBuf::from("/tmp/Meowoo's Build/Country.mmdb")],
            plist_path: PathBuf::from(DEFAULT_HELPER_PLIST_PATH),
            launchd: HelperLaunchdSpec::production(501, true),
        };
        let install_script = build_install_script(&install_spec).expect("build install script");
        assert!(!install_script.contains("sudo"));
        assert!(install_script.contains("'/tmp/Meowoo'\\''s Build/meowoo-helper'"));
        assert!(install_script.contains("'/tmp/Meowoo'\\''s Build/meow'"));
        assert!(install_script.contains("'/tmp/Meowoo'\\''s Build/Country.mmdb'"));
        assert!(
            install_script
                .contains("'/Library/Application Support/MeowooHelper/home/Country.mmdb'")
        );
        assert!(install_script.contains("[ ! -L '/tmp/Meowoo'\\''s Build/Country.mmdb' ]"));
        assert!(install_script.contains("/usr/bin/plutil -lint"));
        assert!(install_script.contains("/usr/sbin/chown root:wheel"));
        assert!(install_script.contains("/bin/launchctl bootstrap system"));
        assert!(install_script.contains("/bin/cp -L"));
        assert!(install_script.contains("trap cleanup_tmp EXIT"));

        // Safety guard: reject non-allowlisted geodata filenames.
        let bad_geo = HelperInstallSpec {
            source_geodata_files: vec![PathBuf::from("/tmp/etc/passwd")],
            ..install_spec
        };
        assert!(build_install_script(&bad_geo).is_err());

        let uninstall_script =
            build_uninstall_script(&HelperUninstallSpec::default()).expect("build uninstall");
        assert!(!uninstall_script.contains("sudo"));
        assert!(uninstall_script.contains("/bin/launchctl bootout"));
        assert!(uninstall_script.contains("'/Library/LaunchDaemons/app.meowoo.helper.plist'"));
        assert!(uninstall_script.contains("'/Library/PrivilegedHelperTools/app.meowoo.helper'"));
        assert!(uninstall_script.contains("'/var/run/meowoo-helper.sock'"));
        assert!(uninstall_script.contains("'/Library/Application Support/MeowooHelper'"));

        // Safety guard: never allow deleting system roots.
        let bad_uninstall = HelperUninstallSpec {
            root_dir: PathBuf::from("/Library"),
            ..HelperUninstallSpec::default()
        };
        assert!(build_uninstall_script(&bad_uninstall).is_err());

        // AppleScript wrapper safely quotes multiline scripts and prompts.
        let osa = build_osascript_admin_source(&install_script, "安装 \"Meowoo\" 特权助手")
            .expect("osascript source");
        assert!(osa.contains("with administrator privileges"));
        assert!(osa.contains("linefeed"));
        assert!(osa.contains("\\\"Meowoo\\\""));
    }

    #[test]
    fn current_uid_lookup_succeeds_and_user_cancel_is_detected() {
        let uid = current_effective_uid().expect("uid lookup");
        assert!(uid < u32::MAX);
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
