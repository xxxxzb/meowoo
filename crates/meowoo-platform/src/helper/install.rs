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
use std::fmt::{Display, Write as _};
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crate::util;
use HelperInstallError::InvalidInput;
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

type InstallResult<T> = Result<T, HelperInstallError>;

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
            Self::IsolatedOverride(socket_path) | Self::Production { socket_path, .. } => {
                Some(socket_path)
            }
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
    if let Some(path) = override_path(env_socket) {
        return HelperEndpointPolicy::IsolatedOverride(path);
    }
    let reason = if dev_mode {
        "MEOWOO_DEV 模式默认隔离宿主机特权助手"
    } else if headless_or_live_headless {
        "无头验证模式默认隔离宿主机特权助手"
    } else if isolated_data_dir {
        "自定义隔离数据目录模式默认不连接宿主机特权助手"
    } else {
        return HelperEndpointPolicy::Production {
            socket_path: DEFAULT_HELPER_SOCKET_PATH.into(),
            plist_path: DEFAULT_HELPER_PLIST_PATH.into(),
        };
    };
    HelperEndpointPolicy::DisabledForIsolation { reason }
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

fn override_path(raw: Option<&OsStr>) -> Option<PathBuf> {
    raw.filter(|s| !s.to_string_lossy().trim().is_empty())
        .map(PathBuf::from)
}

fn regular_candidate(path: PathBuf) -> Option<PathBuf> {
    util::regular_file_id(&path).ok()?.map(|_| path)
}

#[must_use]
fn locate_helper_binary_with_policy(
    env_bin: Option<&OsStr>,
    current_exe: Option<&Path>,
    allow_env_override: bool,
) -> Option<PathBuf> {
    if allow_env_override && let Some(path) = override_path(env_bin) {
        return regular_candidate(path);
    }
    let dir = current_exe?.parent()?;
    dir.parent()
        .and_then(|p| regular_candidate(p.join("Resources/helper/meowoo-helper")))
        .or_else(|| regular_candidate(dir.join("meowoo-helper")))
}

/// Locates the `meowoo-helper` binary to install:
/// `MEOWOO_HELPER_BINARY` (debug builds only) -> `Meowoo.app/Contents/Resources/helper/meowoo-helper`
/// -> sibling of `current_exe`, rejecting symlinks on every candidate.
#[must_use]
pub fn locate_helper_binary() -> Option<PathBuf> {
    let env_bin = cfg!(debug_assertions)
        .then(|| std::env::var_os(ENV_HELPER_BINARY))
        .flatten();
    let exe = std::env::current_exe().ok();
    locate_helper_binary_with_policy(env_bin.as_deref(), exe.as_deref(), cfg!(debug_assertions))
}

/// Returns the current process's effective UID without `unsafe` code, caching the resolved UID
/// in a process-wide [`std::sync::OnceLock`] after a bounded subprocess lookup.
///
/// # Errors
/// Returns [`HelperInstallError::UidLookupFailed`] if `/usr/bin/id -u` fails, times out, or
/// returns non-numeric output.
pub fn current_effective_uid() -> InstallResult<u32> {
    util::current_effective_uid(UID_LOOKUP_TIMEOUT)
        .map_err(|e| HelperInstallError::UidLookupFailed(e.to_string()))
}

fn require_input(valid: bool, message: impl Display) -> InstallResult<()> {
    valid
        .then_some(())
        .ok_or_else(|| InvalidInput(message.to_string()))
}

/// Strictly single-quotes a string for POSIX `/bin/sh`, rejecting embedded NUL bytes.
///
/// # Errors
/// Returns [`HelperInstallError::InvalidInput`] if `input` contains a NUL byte (`\0`).
pub fn shell_single_quote(input: &str) -> InstallResult<String> {
    require_input(!input.contains('\0'), "shell argument contains NUL byte")?;
    let mut out = String::with_capacity(input.len() + 2);
    out.push('\'');
    for part in input.split_inclusive('\'') {
        out.push_str(part);
        if part.ends_with('\'') {
            out.push_str("\\''");
        }
    }
    out.push('\'');
    Ok(out)
}

/// Escapes XML 1.0 text content, rejecting embedded NUL or illegal XML control characters.
///
/// # Errors
/// Returns [`HelperInstallError::InvalidInput`] if `input` contains NUL or invalid XML control bytes.
pub fn xml_escape(input: &str) -> InstallResult<String> {
    util::xml_escape(input).map_err(|e| InvalidInput(e.to_string()))
}

/// Encodes an arbitrary UTF-8 string into an AppleScript string expression safe inside `osascript -e`.
///
/// # Errors
/// Returns [`HelperInstallError::InvalidInput`] if `input` contains a NUL byte.
pub fn applescript_quote(input: &str) -> InstallResult<String> {
    require_input(
        !input.contains('\0'),
        "AppleScript string contains NUL byte",
    )?;
    Ok(util::double_quoted(input))
}

/// Constructs the exact AppleScript source for one-time macOS administrator authorization.
///
/// # Errors
/// Returns [`HelperInstallError::InvalidInput`] if `shell_script` or `prompt` contains NUL bytes.
pub fn build_osascript_admin_source(shell_script: &str, prompt: &str) -> InstallResult<String> {
    require_input(!shell_script.trim().is_empty(), "empty shell script")?;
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
        .filter_map(|name| regular_candidate(home_dir.join(name)))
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

fn validate_label(label: &str) -> InstallResult<()> {
    let allowed = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_');
    require_input(
        !label.is_empty() && label.chars().all(allowed),
        format_args!("invalid LaunchDaemon label '{label}'"),
    )
}

fn validate_abs_path<'a>(path: &'a Path, field: &str) -> InstallResult<&'a str> {
    util::validate_absolute_path(path, field)
        .map_err(|reason| InvalidInput(format!("{reason}: {}", path.display())))?;
    let s = path
        .to_str()
        .ok_or_else(|| InvalidInput(format!("{field} must be valid UTF-8")))?;
    require_input(!s.contains('\0'), format_args!("{field} contains NUL byte"))?;
    Ok(s)
}

fn quote_path(path: &Path, field: &str) -> InstallResult<String> {
    shell_single_quote(validate_abs_path(path, field)?)
}

fn quote_sha256(raw: &str, field: &str) -> InstallResult<String> {
    let trimmed = raw.trim();
    require_input(
        util::valid_sha256(trimmed),
        format_args!("{field}.expected_sha256 must be a 64-character hex SHA-256 digest"),
    )?;
    let mut quoted = shell_single_quote(trimmed)?;
    quoted.make_ascii_lowercase();
    Ok(quoted)
}

fn stage_source(path: &Path, field: &str) -> InstallResult<StagedInstallFile> {
    let display = validate_abs_path(path, field)?;
    let expected_id = util::regular_file_id(path)
        .map_err(|e| InvalidInput(format!("failed to stat {field} {display}: {e}")))?
        .ok_or_else(|| {
            InvalidInput(format!(
                "refusing symlink or non-regular file for {field}: {display}"
            ))
        })?;
    let (mut file, opened_id) = util::open_file_no_follow(path)?;
    require_input(
        opened_id == expected_id,
        format_args!("concurrent file replacement detected while hashing {field}: {display}"),
    )?;

    Ok(StagedInstallFile {
        source_path: path.to_owned(),
        expected_sha256: util::sha256_file(&mut file)?.1,
    })
}

fn geodata_name(path: &Path) -> InstallResult<&str> {
    let display = path.display();
    let name = util::file_name(path)
        .ok_or_else(|| InvalidInput(format!("source_geodata_file missing filename: {display}")))?;
    require_input(
        ALLOWED_SEED_GEODATA_FILES.contains(&name),
        format_args!("disallowed geodata seed filename '{name}'"),
    )?;
    Ok(name)
}

/// Rejects symlinks and pre-computes SHA-256 digests for the helper binary, optional core binary,
/// and optional seed geodata files BEFORE requesting macOS administrator privileges.
///
/// # Errors
/// Returns [`HelperInstallError::InvalidInput`] or [`HelperInstallError::Io`] if any source file
/// is missing, is a symlink/non-regular file, or has a disallowed geodata filename.
pub fn prepare_install_spec(req: &HelperInstallRequest) -> InstallResult<HelperInstallSpec> {
    let source_helper_binary = stage_source(&req.source_helper_binary, "source_helper_binary")?;
    let source_core_binary = req
        .source_core_binary
        .as_deref()
        .map(|path| stage_source(path, "source_core_binary"))
        .transpose()?;
    let mut source_geodata_files = Vec::with_capacity(req.source_geodata_files.len());
    for path in &req.source_geodata_files {
        geodata_name(path)?;
        source_geodata_files.push(stage_source(path, "source_geodata_file")?);
    }
    Ok(HelperInstallSpec {
        launchd: HelperLaunchdSpec::production(req.allow_uid, source_core_binary.is_some()),
        source_helper_binary,
        source_core_binary,
        source_geodata_files,
        plist_path: PathBuf::from(DEFAULT_HELPER_PLIST_PATH),
    })
}

fn ensure_safe_removal_target<'a>(path: &'a Path, field: &str) -> InstallResult<&'a str> {
    let s = validate_abs_path(path, field)?;
    require_input(
        !matches!(path.components().next(), Some(Component::Prefix(_))),
        format_args!("{field} contains forbidden path component: {s}"),
    )?;
    let canonical = s.to_ascii_lowercase();
    let forbidden = FORBIDDEN_REMOVAL_ROOTS
        .iter()
        .any(|root| Path::new(&canonical) == Path::new(root));
    require_input(
        !forbidden,
        format_args!("refusing unsafe removal target for {field}: {s}"),
    )?;
    Ok(s)
}

/// Renders a valid macOS LaunchDaemon XML plist for `meowoo-helper` (passes `plutil -lint`).
///
/// # Errors
/// Returns [`HelperInstallError::InvalidInput`] if any path or label fails validation.
pub fn render_launchd_plist(spec: &HelperLaunchdSpec) -> InstallResult<String> {
    validate_label(&spec.label)?;
    render_plist(spec, daemon_paths(spec)?)
}

fn daemon_paths(spec: &HelperLaunchdSpec) -> InstallResult<[&str; 3]> {
    Ok([
        validate_abs_path(&spec.binary_path, "binary_path")?,
        validate_abs_path(&spec.socket_path, "socket_path")?,
        validate_abs_path(&spec.root_dir, "root_dir")?,
    ])
}

fn render_plist(spec: &HelperLaunchdSpec, [bin, sock, root]: [&str; 3]) -> InstallResult<String> {
    let uid = spec.allow_uid.to_string();
    let mut args = vec![bin, "--socket", sock, "--root", root, "--allow-uid", &uid];
    if let Some(core) = &spec.bundled_core_path {
        args.extend(["--core", validate_abs_path(core, "bundled_core_path")?]);
    }
    let log = |name, field| xml_escape(validate_abs_path(&spec.root_dir.join(name), field)?);
    let stdout_xml = log("helper.stdout.log", "stdout_log")?;
    let stderr_xml = log("helper.stderr.log", "stderr_log")?;
    let extra = format!(
        r#"  <key>KeepAlive</key>
  <true/>
  <key>ExitTimeOut</key>
  <integer>10</integer>
  <key>StandardOutPath</key>
  <string>{stdout_xml}</string>
  <key>StandardErrorPath</key>
  <string>{stderr_xml}</string>
"#
    );
    util::launchd_plist(&spec.label, &args, &extra).map_err(|e| InvalidInput(e.to_string()))
}

#[derive(Default)]
struct InstallPlan {
    prepare: String,
    install: String,
    restore: String,
}

enum Artifact<'a> {
    Helper(&'a StagedInstallFile),
    Core(&'a StagedInstallFile),
    Geodata(usize, &'a StagedInstallFile),
}

impl InstallPlan {
    fn backup(&mut self, path: &str, name: impl Display) -> InstallResult<String> {
        let dst = shell_single_quote(path)?;
        let backup = format_args!(r#""$STAGE_DIR/old-{name}""#);
        let _ = write!(
            self.prepare,
            r#"[ ! -L {dst} ]
if [ -e {dst} ]; then [ -f {dst} ]; /bin/cp -pP {dst} {backup}; fi
"#
        );
        replace_or_remove(&mut self.restore, backup, &dst);
        Ok(dst)
    }

    fn keep_previous(&mut self, path: &str, name: &str) -> InstallResult<()> {
        let dst = self.backup(path, format_args!("prev-{name}"))?;
        let old = format_args!(r#""$STAGE_DIR/old-{name}""#);
        let previous = format_args!(r#""$STAGE_DIR/prev-{name}""#);
        let _ = writeln!(
            self.prepare,
            "if [ -f {old} ]; then /bin/ln {old} {previous}; fi"
        );
        replace_or_remove(&mut self.install, previous, &dst);
        Ok(())
    }

    fn private_dir(&mut self, path: &Path, field: &str) -> InstallResult<()> {
        let dir = quote_path(path, field)?;
        let _ = writeln!(
            self.prepare,
            "/usr/bin/install -d -m 0700 -o root -g wheel {dir}"
        );
        Ok(())
    }

    fn stage(&mut self, artifact: Artifact<'_>, dst: &str) -> InstallResult<()> {
        let geo_name;
        let (source, field, name, mode) = match artifact {
            Artifact::Helper(src) => (src, "source_helper_binary", "helper.bin", "0755"),
            Artifact::Core(src) => (src, "source_core_binary", "core.bin", "0755"),
            Artifact::Geodata(index, src) => {
                geo_name = format!("geo-{index}.dat");
                (src, "source_geodata_file", geo_name.as_str(), "0644")
            }
        };
        let src = quote_path(&source.source_path, field)?;
        let sha = quote_sha256(&source.expected_sha256, field)?;
        let file = format_args!(r#""$STAGE_DIR/{name}""#);
        let _ = write!(
            self.prepare,
            r#"[ ! -L {src} ] && [ -f {src} ] || exit 1
/bin/cp -P {src} {file}
[ ! -L {file} ] && [ -f {file} ] || exit 1
ACTUAL_SHA=$(/usr/bin/shasum -a 256 {file} | /usr/bin/awk '{{print $1}}')
[ "$ACTUAL_SHA" = {sha} ]
/usr/sbin/chown root:wheel {file}
/bin/chmod {mode} {file}
"#
        );
        let _ = writeln!(self.install, "/bin/mv -f {file} {dst}");
        Ok(())
    }
}

fn replace_or_remove(script: &mut String, file: impl Display, dst: &str) {
    let _ = writeln!(
        script,
        "if [ -f {file} ]; then /bin/mv -f {file} {dst}; else /bin/rm -f {dst}; fi"
    );
}

fn bootout(service: &str, plist: &str) -> String {
    format!(
        "/bin/launchctl bootout {service} >/dev/null 2>&1 || /bin/launchctl bootout system {plist} >/dev/null 2>&1 || true"
    )
}

/// Builds a strictly single-quoted POSIX shell script to install or upgrade `meowoo-helper`
/// as a `root:wheel` LaunchDaemon with `--allow-uid`, SHA-256 verification inside a root-owned
/// `0700` staging directory, and `plutil -lint` validation.
///
/// # Errors
/// Returns [`HelperInstallError::InvalidInput`] if any path, digest, or label is invalid.
pub fn build_install_script(spec: &HelperInstallSpec) -> InstallResult<String> {
    let daemon = &spec.launchd;
    validate_label(&daemon.label)?;
    let plist_path = validate_abs_path(&spec.plist_path, "plist_path")?;
    let paths @ [dst_bin, socket, root_dir] = daemon_paths(daemon)?;
    let sock = shell_single_quote(socket)?;
    let root = shell_single_quote(root_dir)?;
    fn parent<'a>(path: &'a Path, field: &str) -> InstallResult<&'a Path> {
        path.parent()
            .ok_or_else(|| InvalidInput(format!("{field} missing parent")))
    }
    let quote_parent = |path: &Path, field| quote_path(parent(path, field)?, field);
    let bin_parent = quote_parent(&daemon.binary_path, "binary_path")?;
    let plist_parent = quote_parent(&spec.plist_path, "plist_path")?;
    let plist_xml = render_plist(daemon, paths)?;
    let plist_b64 = shell_single_quote(&STANDARD.encode(plist_xml))?;
    let service = shell_single_quote(&format!("system/{}", daemon.label))?;
    let template = shell_single_quote(&format!("{root_dir}/.install-stage.XXXXXX"))?;

    let mut plan = InstallPlan::default();
    let bin = plan.backup(dst_bin, "helper")?;
    let plist = plan.backup(plist_path, "plist")?;
    plan.stage(Artifact::Helper(&spec.source_helper_binary), &bin)?;

    if let (Some(src), Some(dst)) = (&spec.source_core_binary, &daemon.bundled_core_path) {
        let core_path = validate_abs_path(dst, "bundled_core_path")?;
        let dir = parent(dst, "bundled_core_path")?;
        plan.private_dir(dir, "bundled_core_parent")?;
        let core = plan.backup(core_path, "core")?;
        let pointer = plan.backup(&format!("{root_dir}/current.json"), "pointer")?;
        plan.keep_previous(&format!("{core_path}.previous"), "core")?;
        plan.keep_previous(
            &format!("{}/current.previous.json", dir.display()),
            "pointer",
        )?;
        let _ = writeln!(plan.install, "/bin/rm -f {pointer}");
        plan.stage(Artifact::Core(src), &core)?;
    }

    if !spec.source_geodata_files.is_empty() {
        let home = daemon.root_dir.join("home");
        plan.private_dir(&home, "helper_home_dir")?;
        for (idx, src) in spec.source_geodata_files.iter().enumerate() {
            let path = home.join(geodata_name(&src.source_path)?);
            let path = validate_abs_path(&path, "dest_geodata_file")?;
            let dst = plan.backup(path, format_args!("geo-{idx}"))?;
            plan.stage(Artifact::Geodata(idx, src), &dst)?;
        }
    }
    let stop = bootout(&service, &plist);
    // Quick probes for a clean exit, with 13s total for launchd's 10s ExitTimeOut.
    Ok(format!(
        r#"set -eu
umask 077
STAGE_DIR=''
SWAPPING=0
cleanup_tmp() {{
    rc=$?
    trap - EXIT
    set +e
    if [ "$SWAPPING" = 1 ]; then restore_install; fi
    if [ -n "$STAGE_DIR" ]; then /bin/rm -rf "$STAGE_DIR"; fi
    exit "$rc"
}}
trap cleanup_tmp EXIT
/usr/bin/install -d -m 0755 -o root -g wheel {bin_parent} {plist_parent} {root}
STAGE_DIR=$(/usr/bin/mktemp -d {template})
/usr/sbin/chown root:wheel "$STAGE_DIR"
/bin/chmod 0700 "$STAGE_DIR"
{prepare}
printf '%s' {plist_b64} | /usr/bin/base64 -D > "$STAGE_DIR/launchd.plist"
/usr/bin/plutil -lint "$STAGE_DIR/launchd.plist" >/dev/null
/usr/sbin/chown root:wheel "$STAGE_DIR/launchd.plist"
/bin/chmod 0644 "$STAGE_DIR/launchd.plist"
stop_service() {{
{stop}
    for delay in 0.05 0.10 0.15 0.20; do
        /bin/launchctl print {service} >/dev/null 2>&1 || return 0
        /bin/sleep "$delay"
    done
    i=0
    while [ "$i" -lt 25 ]; do
        /bin/launchctl print {service} >/dev/null 2>&1 || return 0
        /bin/sleep 0.5
        i=$((i + 1))
    done
    return 1
}}
restore_install() {{
stop_service
{restore}
if [ -f {plist} ]; then /bin/launchctl bootstrap system {plist}; fi
}}
stop_service
SWAPPING=1
{install}
/bin/mv -f "$STAGE_DIR/launchd.plist" {plist}
/bin/rm -f {sock}
/bin/launchctl enable {service} >/dev/null 2>&1 || true
/bin/launchctl bootstrap system {plist}
{bin} --wait-ready --socket {sock}
SWAPPING=0
printf '%s\n' 'meowoo-helper installed'"#,
        prepare = plan.prepare,
        restore = plan.restore,
        install = plan.install
    ))
}

/// Builds a strictly single-quoted POSIX shell script to `launchctl bootout` and remove the
/// `meowoo-helper` plist, binary, Unix socket, and helper data directory.
///
/// # Errors
/// Returns [`HelperInstallError::InvalidInput`] if any path is invalid or points to a system root.
pub fn build_uninstall_script(spec: &HelperUninstallSpec) -> InstallResult<String> {
    validate_label(&spec.label)?;
    let target = |path: &Path, field| shell_single_quote(ensure_safe_removal_target(path, field)?);
    let plist = target(&spec.plist_path, "plist_path")?;
    let bin = target(&spec.binary_path, "binary_path")?;
    let sock = target(&spec.socket_path, "socket_path")?;
    let root = target(&spec.root_dir, "root_dir")?;
    let service = shell_single_quote(&format!("system/{}", spec.label))?;
    let stop = bootout(&service, &plist);
    Ok(format!(
        r#"set -eu
{stop}
i=0
while [ "$i" -lt 26 ]; do
    /bin/launchctl print {service} >/dev/null 2>&1 || break
    /bin/sleep 0.5
    i=$((i + 1))
done
/bin/launchctl disable {service} >/dev/null 2>&1 || true
/bin/rm -f {plist} {bin} {sock}
/bin/rm -rf {root}
printf '%s\n' 'meowoo-helper uninstalled'"#
    ))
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
) -> InstallResult<String> {
    if !cfg!(target_os = "macos") {
        return Err(HelperInstallError::UnsupportedPlatform);
    }

    let source = build_osascript_admin_source(shell_script, prompt)?;
    let script_bytes = shell_script.len();
    info!(
        action,
        script_bytes, "requesting one-time macOS administrator authorization for meowoo-helper"
    );
    let log = install_log(log_file);
    log(format_args!(
        "START action={action} script_bytes={script_bytes}"
    ));

    let out = Command::new("/usr/bin/osascript")
        .arg("-e")
        .arg(source)
        .output()?;
    let bytes = util::checked_stdout(out, "osascript exited with status").map_err(|stderr| {
        if is_osascript_user_cancel(&stderr) {
            info!(action, "user canceled macOS administrator authorization");
            log(format_args!("CANCELED action={action}"));
            return HelperInstallError::UserCanceled;
        }
        warn!(action, %stderr, "macOS administrator authorization failed");
        log(format_args!("ERR action={action} stderr={stderr}"));
        HelperInstallError::AuthorizationFailed(stderr)
    })?;
    let stdout = String::from_utf8_lossy(&bytes).trim().to_owned();
    info!(action, "macOS administrator authorization succeeded");
    log(format_args!("OK action={action} stdout={stdout}"));
    Ok(stdout)
}

fn install_log(log_file: Option<&Path>) -> impl Fn(std::fmt::Arguments<'_>) + '_ {
    move |line| {
        let Some(path) = log_file else { return };
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let ts = util::unix_time().as_secs();
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
            let record = format!("[{ts}] {line}\n");
            let _ = f.write_all(record.as_bytes());
        }
    }
}

fn is_osascript_user_cancel(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("user canceled") || lower.contains("(-128)") || stderr.contains("用户已取消")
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
    fn install(&self, req: &HelperInstallRequest) -> InstallResult<()>;
    fn uninstall(&self, log_file: Option<&Path>) -> InstallResult<()>;
}

/// Production macOS installer using one-time native `osascript` administrator authorization.
#[derive(Clone, Copy, Debug, Default)]
pub struct MacHelperInstaller;

impl HelperServiceInstaller for MacHelperInstaller {
    fn install(&self, req: &HelperInstallRequest) -> InstallResult<()> {
        let script = build_install_script(&prepare_install_spec(req)?)?;
        run_authorized_shell_script(
            "install_helper",
            &script,
            "Meowoo 需要一次管理员授权以安装特权助手（meowoo-helper），用于托管 TUN 模式虚拟网卡与内核。",
            req.log_file.as_deref(),
        ).map(drop)
    }

    fn uninstall(&self, log_file: Option<&Path>) -> InstallResult<()> {
        let script = build_uninstall_script(&HelperUninstallSpec::default())?;
        run_authorized_shell_script(
            "uninstall_helper",
            &script,
            "Meowoo 需要一次管理员授权以停止并移除特权助手（meowoo-helper）及其系统配置。",
            log_file,
        )
        .map(drop)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]
    use sha2::{Digest as _, Sha256};

    use super::*;

    #[test]
    fn install_log_appends_timestamped_results_only_when_configured() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("nested/install.log");
        let log = install_log(Some(&file));
        install_log(None)(format_args!("SKIP"));
        assert!(!file.exists());
        let messages = [
            "START action=repair script_bytes=66",
            "ERR action=repair stderr=拒绝",
        ];
        for message in messages {
            log(format_args!("{message}"));
        }
        let text = fs::read_to_string(file.as_path()).unwrap();
        assert!(text.ends_with('\n'));
        let entries: Vec<_> = text
            .lines()
            .map(|line| {
                let (time, message) = line.strip_prefix('[').unwrap().split_once("] ").unwrap();
                assert!(time.parse::<u64>().is_ok());
                message
            })
            .collect();
        assert_eq!(entries, messages);
    }

    #[cfg(unix)]
    #[test]
    fn overrides_preserve_original_bytes_and_never_override_isolation_when_blank() {
        use std::os::unix::ffi::OsStrExt as _;
        let raw = OsStr::from_bytes(b" /mock/\xff ");
        let policy = resolve_helper_endpoint(Some(raw), true, true, true);
        assert_eq!(policy.socket_path().unwrap().as_os_str(), raw);
        assert!(!policy.allows_system_launchd_install());
        let blank = OsStr::new(" \t\n");
        assert!(
            resolve_helper_endpoint(Some(blank), false, true, false)
                .socket_path()
                .is_none()
        );
        assert_eq!(override_path(Some(blank)), None);
    }

    #[test]
    fn script_embeds_exact_validated_daemon_and_rejects_bad_destination_paths() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("A&B's <helper>");
        let mut spec = HelperInstallSpec {
            source_helper_binary: StagedInstallFile {
                source_path: dir.path().join("input"),
                expected_sha256: "a".repeat(64),
            },
            source_core_binary: None,
            source_geodata_files: vec![],
            plist_path: dir.path().join("helper.plist"),
            launchd: HelperLaunchdSpec {
                binary_path: root.join("helper"),
                socket_path: root.join("api.sock"),
                root_dir: root,
                ..HelperLaunchdSpec::production(501, false)
            },
        };
        let xml = render_launchd_plist(&spec.launchd).unwrap();
        let script = build_install_script(&spec).unwrap();
        assert!(xml.contains("A&amp;B&apos;s &lt;helper&gt;"));
        assert!(script.contains(&format!("'{}'", STANDARD.encode(xml))));
        for path in [
            &spec.launchd.binary_path,
            &spec.launchd.socket_path,
            &spec.launchd.root_dir,
        ] {
            assert!(script.contains(&shell_single_quote(path.to_str().unwrap()).unwrap()));
        }
        for bad in ["relative", "/a/../b", "/a\0b", "/a\x01b"] {
            spec.launchd.socket_path = bad.into();
            assert!(matches!(
                render_launchd_plist(&spec.launchd),
                Err(InvalidInput(_))
            ));
            assert!(matches!(build_install_script(&spec), Err(InvalidInput(_))));
        }
    }

    #[test]
    fn shell_single_quote_neutralizes_metacharacters_and_rejects_nul() {
        assert_eq!(shell_single_quote("plain").unwrap(), "'plain'");
        assert_eq!(
            shell_single_quote("/Applications/Meowoo's App/$(rm -rf /) `id` \"x\"").unwrap(),
            "'/Applications/Meowoo'\\''s App/$(rm -rf /) `id` \"x\"'"
        );
        assert!(shell_single_quote("bad\0path").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn installation_input_errors_keep_the_rejected_field_and_reason() {
        for (result, reason) in [
            (validate_label("a/b"), "invalid LaunchDaemon label 'a/b'"),
            (
                validate_abs_path(Path::new("/a\0b"), "binary_path").map(drop),
                "binary_path contains NUL byte",
            ),
            (
                ensure_safe_removal_target(Path::new("/LiBrArY/"), "root_dir").map(drop),
                "refusing unsafe removal target for root_dir: /LiBrArY/",
            ),
            (
                geodata_name(Path::new("other.dat")).map(drop),
                "disallowed geodata seed filename 'other.dat'",
            ),
            (
                quote_sha256("bad", "core").map(drop),
                "core.expected_sha256 must be a 64-character hex SHA-256 digest",
            ),
        ] {
            assert!(
                matches!(result, Err(InvalidInput(ref msg)) if msg == reason),
                "{result:?}"
            );
        }
    }

    #[test]
    fn shell_quotes_round_trip_adjacent_quotes_and_multiline_paths() {
        for value in ["", "'", "a''b'", "中\n文'目录", "a; '$HOME' && *"] {
            let quoted = shell_single_quote(value).unwrap();
            let output = Command::new("/bin/sh")
                .args(["-c", &format!("printf '%s' {quoted}")])
                .output()
                .unwrap();
            assert!(output.status.success());
            assert_eq!(output.stdout, value.as_bytes());
        }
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

        let osa = build_osascript_admin_source(&install_script, "安装 \"Meowoo\" 特权助手")
            .expect("osascript source");
        assert!(osa.contains("with administrator privileges"));
        assert!(osa.contains("linefeed"));
        assert!(osa.contains("\\\"Meowoo\\\""));
    }

    #[test]
    fn helper_candidates_fall_back_only_when_no_override_is_selected() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("MacOS");
        let resource = tmp.path().join("Resources/helper/meowoo-helper");
        fs::create_dir(&bin).unwrap();
        fs::create_dir_all(&resource).unwrap();
        let sibling = bin.join("meowoo-helper");
        fs::write(&sibling, "sibling").unwrap();
        let exe = bin.join("meowoo");
        let locate = |env| locate_helper_binary_with_policy(env, Some(&exe), true);
        assert_eq!(locate(None).as_deref(), Some(sibling.as_path()));
        assert_eq!(
            locate(Some(OsStr::new("  "))).as_deref(),
            Some(sibling.as_path())
        );
        assert_eq!(locate(Some(resource.as_os_str())), None);
        fs::remove_dir(&resource).unwrap();
        fs::write(&resource, "bundled").unwrap();
        assert_eq!(locate(None).as_deref(), Some(resource.as_path()));
        assert_eq!(
            locate(Some(sibling.as_os_str())).as_deref(),
            Some(sibling.as_path())
        );
    }

    #[test]
    fn script_normalizes_each_digest_without_changing_artifact_order_or_mode() {
        let source = |name, hex: &str| StagedInstallFile {
            source_path: Path::new("/example").join(name),
            expected_sha256: format!(" \t{}\n", hex.repeat(64)),
        };
        let spec = HelperInstallSpec {
            source_helper_binary: source("helper", "A"),
            source_core_binary: Some(source("meow", "B")),
            source_geodata_files: vec![source("ASN.mmdb", "C"), source("geoip.dat", "D")],
            plist_path: DEFAULT_HELPER_PLIST_PATH.into(),
            launchd: HelperLaunchdSpec::production(501, true),
        };
        let script = build_install_script(&spec).unwrap();
        let (prepare, swap) = script.split_once("\nSWAPPING=1\n").unwrap();
        let mut remaining = prepare;
        let mut moves = swap;
        for (name, digest, mode) in [
            ("helper.bin", "a", "0755"),
            ("core.bin", "b", "0755"),
            ("geo-0.dat", "c", "0644"),
            ("geo-1.dat", "d", "0644"),
        ] {
            let file = format!("\"$STAGE_DIR/{name}\"");
            remaining = remaining
                .split_once(&format!("[ \"$ACTUAL_SHA\" = '{}' ]", digest.repeat(64)))
                .unwrap()
                .1;
            remaining = remaining
                .split_once(&format!(
                    "/usr/sbin/chown root:wheel {file}\n/bin/chmod {mode} {file}"
                ))
                .unwrap()
                .1;
            moves = moves.split_once(&format!("/bin/mv -f {file} ")).unwrap().1;
        }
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
    fn install_sources_keep_stat_and_file_type_errors_separate_and_check_geodata_names_first() {
        let tmp = tempfile::tempdir().unwrap();
        let helper = tmp.path().join("helper");
        let mut request = HelperInstallRequest {
            source_helper_binary: helper.clone(),
            source_core_binary: Some(tmp.path().to_owned()),
            source_geodata_files: vec![tmp.path().join("unknown.dat")],
            allow_uid: 501,
            log_file: None,
        };
        let failure = |req: &HelperInstallRequest| match prepare_install_spec(req) {
            Err(InvalidInput(reason)) => reason,
            result => panic!("unexpected result: {result:?}"),
        };
        assert!(failure(&request).starts_with("failed to stat source_helper_binary "));
        fs::write(&helper, "test").unwrap();
        assert!(
            failure(&request)
                .starts_with("refusing symlink or non-regular file for source_core_binary: ")
        );
        request.source_core_binary = None;
        assert_eq!(
            failure(&request),
            "disallowed geodata seed filename 'unknown.dat'"
        );
        request.source_geodata_files = vec![tmp.path().join("ASN.mmdb")];
        assert!(failure(&request).starts_with("failed to stat source_geodata_file "));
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
            let mut plan = InstallPlan::default();
            plan.stage(
                Artifact::Helper(&StagedInstallFile {
                    source_path: source.to_owned(),
                    expected_sha256: sha.into(),
                }),
                &shell_single_quote(&dest.to_string_lossy()).unwrap(),
            )
            .unwrap();
            for line in plan.prepare.lines().chain(plan.install.lines()) {
                if !line.starts_with("/usr/sbin/chown ") {
                    lines.push(line.to_owned());
                }
            }
            Command::new("/bin/sh")
                .current_dir(dir.path())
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
        fs::write(&src, b"original-helper").unwrap();
        assert!(!run_snippet(&sym, &expected_sha, &dst).success());
        assert!(!dst.is_symlink());
        assert_eq!(fs::read(&dst).unwrap(), b"original-helper");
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

    #[test]
    fn removal_roots_reject_repeated_separators_dot_and_case_variants() {
        for root in FORBIDDEN_REMOVAL_ROOTS {
            let alias = format!("{}/./", root.to_ascii_uppercase().replace('/', "//"));
            assert!(
                ensure_safe_removal_target(Path::new(&alias), "root").is_err(),
                "{alias}"
            );
        }
        assert!(
            ensure_safe_removal_target(Path::new("/Library/Example/../System"), "root").is_err()
        );
        assert!(ensure_safe_removal_target(Path::new(DEFAULT_HELPER_ROOT_DIR), "root").is_ok());
    }
}
