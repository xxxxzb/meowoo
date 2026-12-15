//! Safe macOS system proxy controller:
//! - Automatically replaces dead local loopback leftovers when the user enables Meowoo's system proxy.
//! - Surfaces explicit conflicts (active local listener, remote proxy, or PAC Auto-Config) for user confirmation.
//! - Disables PAC Auto-Config when taking over so `inspect(active_port)` stably reports `Ours`.
//! - Only modifies or clears proxies that still point at Meowoo's own loopback port.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::io::ErrorKind;
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::process::Command;
use std::sync::Mutex;
use std::time::Duration;

use meowoo_model::{
    DEFAULT_SYSTEM_PROXY_BYPASS, PAC_AUTO_CONFIG_ENDPOINT, SystemProxyConflictKind,
    SystemProxyState,
};
use serde_json::Value;
use thiserror::Error;
use tracing::debug;

use crate::util::run_command_with_timeout;

/// Short timeout for probing whether a local loopback proxy port still has an active listener.
const LOOPBACK_PROBE_TIMEOUT: Duration = Duration::from_millis(120);
const SYSPROXY_COMMAND_TIMEOUT: Duration = Duration::from_secs(5);
const NETWORKSETUP_BIN: &str = "/usr/sbin/networksetup";
const SCUTIL_BIN: &str = "/usr/sbin/scutil";
const PLUTIL_BIN: &str = "/usr/bin/plutil";

#[derive(Debug, Error)]
pub enum SystemProxyError {
    #[error("OS command failed: {0}")]
    Command(String),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProxyEndpoint {
    pub enabled: bool,
    pub host: String,
    pub port: u16,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OsProxySnapshot {
    pub http: ProxyEndpoint,
    pub https: ProxyEndpoint,
    pub socks: ProxyEndpoint,
    pub auto_config: bool,
}

impl OsProxySnapshot {
    #[must_use]
    pub fn classify(&self, our_port: u16) -> SystemProxyState {
        if self.auto_config {
            return SystemProxyState::OtherApp {
                endpoint: PAC_AUTO_CONFIG_ENDPOINT.into(),
            };
        }
        if let Some(other) = self.foreign_endpoints(our_port).into_iter().next() {
            return SystemProxyState::OtherApp {
                endpoint: format_host_port(&other.host, other.port),
            };
        }
        if is_our_endpoint(&self.http, our_port)
            || is_our_endpoint(&self.https, our_port)
            || is_our_endpoint(&self.socks, our_port)
        {
            SystemProxyState::Ours { port: our_port }
        } else {
            SystemProxyState::Off
        }
    }

    fn foreign_endpoints(&self, our_port: u16) -> Vec<&ProxyEndpoint> {
        [&self.http, &self.https, &self.socks]
            .into_iter()
            .filter(|ep| ep.enabled && !is_our_endpoint(ep, our_port))
            .collect()
    }
}

fn is_our_endpoint(ep: &ProxyEndpoint, our_port: u16) -> bool {
    ep.enabled && matches!(ep.host.as_str(), "127.0.0.1" | "localhost") && ep.port == our_port
}

fn format_host_port(host: &str, port: u16) -> String {
    let trimmed = host.trim();
    if trimmed.contains(':') && !(trimmed.starts_with('[') && trimmed.ends_with(']')) {
        format!("[{trimmed}]:{port}")
    } else {
        format!("{trimmed}:{port}")
    }
}

/// Returns whether `host` refers to the local loopback interface (`127.0.0.0/8`, `::1`, or `localhost`).
#[must_use]
pub fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim();
    if trimmed.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    unbracketed
        .parse::<IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
}

/// Probes whether a local loopback `host:port` currently has an active TCP listener.
///
/// Fails closed (`true`) on ambiguous errors such as timeouts so we never silently overwrite
/// a slow or filtered listener without user confirmation.
#[must_use]
pub fn probe_loopback_endpoint_alive(host: &str, port: u16, timeout: Duration) -> bool {
    if port == 0 {
        return false;
    }
    let trimmed = host.trim();
    let addrs: Vec<SocketAddr> = if trimmed.eq_ignore_ascii_case("localhost") {
        vec![
            SocketAddr::from(([127, 0, 0, 1], port)),
            SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], port)),
        ]
    } else {
        let unbracketed = trimmed
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(trimmed);
        match unbracketed.parse::<IpAddr>() {
            Ok(ip) if ip.is_loopback() => vec![SocketAddr::new(ip, port)],
            _ => return true,
        }
    };

    for addr in addrs {
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(stream) => {
                drop(stream);
                return true;
            }
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::ConnectionRefused
                        | ErrorKind::AddrNotAvailable
                        | ErrorKind::NetworkUnreachable
                ) => {}
            Err(_) => return true,
        }
    }
    false
}

/// Parses `scutil --proxy` output into an [`OsProxySnapshot`].
///
/// Tracks `{` / `}` nesting depth and only reads depth-1 top-level keys so nested
/// `Scoped` / `__SCOPED__` dictionaries never overwrite global proxy settings.
#[must_use]
pub fn parse_scutil_proxy(output: &str) -> OsProxySnapshot {
    let mut kv: HashMap<&str, &str> = HashMap::new();
    let mut depth: usize = 0;
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with('}') {
            let closes = trimmed.bytes().take_while(|&b| b == b'}').count();
            depth = depth.saturating_sub(closes);
            if trimmed.ends_with('{') {
                depth = depth.saturating_add(1);
            }
            continue;
        }
        if trimmed.ends_with('{') {
            depth = depth.saturating_add(1);
            continue;
        }
        if depth == 1
            && let Some((k, v)) = trimmed.split_once(" : ")
        {
            kv.insert(k.trim(), v.trim());
        }
    }
    let ep = |prefix: &str| {
        let en = kv.get(format!("{prefix}Enable").as_str()).copied() == Some("1");
        let host = kv
            .get(format!("{prefix}Proxy").as_str())
            .copied()
            .unwrap_or("")
            .to_string();
        let port = kv
            .get(format!("{prefix}Port").as_str())
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(0);
        ProxyEndpoint {
            enabled: en,
            host,
            port,
        }
    };
    OsProxySnapshot {
        http: ep("HTTP"),
        https: ep("HTTPS"),
        socks: ep("SOCKS"),
        auto_config: kv.get("ProxyAutoConfigEnable").copied() == Some("1"),
    }
}

/// Result of attempting to enable Meowoo's system proxy with automatic stale-loopback recovery.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EnableSystemProxyOutcome {
    /// Enabled cleanly when the proxy was off or already pointing at Meowoo.
    Enabled(SystemProxyState),
    /// Previous proxy pointed solely to dead local loopback endpoint(s) and was replaced automatically.
    ReplacedStale {
        state: SystemProxyState,
        stale_endpoint: String,
    },
    /// Another active local proxy, remote proxy, or PAC Auto-Config is active and requires confirmation.
    Conflict {
        endpoint: String,
        kind: SystemProxyConflictKind,
    },
}

/// Result of toggling Meowoo's system proxy from the UI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToggleSystemProxyOutcome {
    /// Disabled because the system proxy was pointing at Meowoo.
    Disabled(SystemProxyState),
    /// Enabled cleanly when previously off.
    Enabled(SystemProxyState),
    /// Replaced stale dead local loopback leftover(s) automatically.
    ReplacedStale {
        state: SystemProxyState,
        stale_endpoint: String,
    },
    /// Encountered an active local listener, remote endpoint, or PAC Auto-Config; confirmation needed.
    Conflict {
        endpoint: String,
        kind: SystemProxyConflictKind,
    },
}

pub trait SystemProxyBackend: Send + Sync {
    fn current(&self) -> Result<OsProxySnapshot, SystemProxyError>;
    fn set(&self, host: &str, port: u16, bypass: &[&str]) -> Result<(), SystemProxyError>;
    fn clear(&self, our_port: u16) -> Result<(), SystemProxyError>;

    fn enable_checked(
        &self,
        port: u16,
        bypass: &[&str],
    ) -> Result<Option<(String, SystemProxyConflictKind)>, SystemProxyError> {
        self.set("127.0.0.1", port, bypass)?;
        Ok(None)
    }

    fn update_owned(
        &self,
        old_port: u16,
        new_port: Option<u16>,
        new_bypass: Option<&[&str]>,
    ) -> Result<SystemProxyState, SystemProxyError> {
        let snapshot = self.current()?;
        if !snapshot.classify(old_port).is_ours() {
            return Ok(snapshot.classify(new_port.unwrap_or(old_port)));
        }
        if let Some(port) = new_port {
            let bypass = new_bypass.unwrap_or(DEFAULT_SYSTEM_PROXY_BYPASS);
            self.set("127.0.0.1", port, bypass)?;
            Ok(SystemProxyState::Ours { port })
        } else {
            self.clear(old_port)?;
            Ok(SystemProxyState::Off)
        }
    }

    /// Returns whether a local loopback `host:port` is actively accepting TCP connections.
    fn is_loopback_endpoint_alive(&self, host: &str, port: u16) -> bool {
        probe_loopback_endpoint_alive(host, port, LOOPBACK_PROBE_TIMEOUT)
    }
}

pub struct SystemProxyService<B: SystemProxyBackend> {
    backend: B,
}

impl<B: SystemProxyBackend> SystemProxyService<B> {
    #[must_use]
    pub fn new(backend: B) -> Self {
        Self { backend }
    }

    #[must_use]
    pub fn backend(&self) -> &B {
        &self.backend
    }

    pub fn inspect(&self, our_port: u16) -> Result<SystemProxyState, SystemProxyError> {
        Ok(self.backend.current()?.classify(our_port))
    }

    /// Enables Meowoo's system proxy with default bypass domains.
    pub fn enable(&self, our_port: u16) -> Result<EnableSystemProxyOutcome, SystemProxyError> {
        self.enable_with_bypass(our_port, DEFAULT_SYSTEM_PROXY_BYPASS)
    }

    /// Enables Meowoo's system proxy with explicit bypass domains, automatically replacing dead
    /// local loopback leftovers and reporting a structured conflict on active/remote/PAC proxies.
    pub fn enable_with_bypass(
        &self,
        our_port: u16,
        bypass: &[&str],
    ) -> Result<EnableSystemProxyOutcome, SystemProxyError> {
        let snapshot = self.backend.current()?;
        self.enable_from_snapshot(&snapshot, our_port, bypass)
    }

    /// Toggles Meowoo's system proxy using default bypass domains.
    pub fn toggle(&self, our_port: u16) -> Result<ToggleSystemProxyOutcome, SystemProxyError> {
        self.toggle_with_bypass(our_port, DEFAULT_SYSTEM_PROXY_BYPASS)
    }

    /// Toggles Meowoo's system proxy with explicit bypass domains and re-reads restored settings.
    pub fn toggle_with_bypass(
        &self,
        our_port: u16,
        bypass: &[&str],
    ) -> Result<ToggleSystemProxyOutcome, SystemProxyError> {
        let snapshot = self.backend.current()?;
        if snapshot.classify(our_port).is_ours() {
            self.backend.clear(our_port)?;
            return Ok(ToggleSystemProxyOutcome::Disabled(self.inspect(our_port)?));
        }
        match self.enable_from_snapshot(&snapshot, our_port, bypass)? {
            EnableSystemProxyOutcome::Enabled(state) => {
                Ok(ToggleSystemProxyOutcome::Enabled(state))
            }
            EnableSystemProxyOutcome::ReplacedStale {
                state,
                stale_endpoint,
            } => Ok(ToggleSystemProxyOutcome::ReplacedStale {
                state,
                stale_endpoint,
            }),
            EnableSystemProxyOutcome::Conflict { endpoint, kind } => {
                Ok(ToggleSystemProxyOutcome::Conflict { endpoint, kind })
            }
        }
    }

    /// Unconditionally overwrites the macOS system proxy (including disabling PAC Auto-Config)
    /// using default bypass domains after explicit user confirmation.
    pub fn force_takeover(&self, our_port: u16) -> Result<SystemProxyState, SystemProxyError> {
        self.force_takeover_with_bypass(our_port, DEFAULT_SYSTEM_PROXY_BYPASS)
    }

    /// Unconditionally overwrites the macOS system proxy with explicit bypass domains.
    pub fn force_takeover_with_bypass(
        &self,
        our_port: u16,
        bypass: &[&str],
    ) -> Result<SystemProxyState, SystemProxyError> {
        self.backend.set("127.0.0.1", our_port, bypass)?;
        Ok(SystemProxyState::Ours { port: our_port })
    }

    /// Disables the system proxy ONLY if it currently points at `our_port`.
    pub fn disable_if_ours(&self, our_port: u16) -> Result<SystemProxyState, SystemProxyError> {
        self.backend.update_owned(our_port, None, None)
    }

    /// Updates the system proxy port ONLY if it currently points at `old_port`.
    pub fn follow_port(
        &self,
        old_port: u16,
        new_port: u16,
    ) -> Result<SystemProxyState, SystemProxyError> {
        self.backend.update_owned(old_port, Some(new_port), None)
    }

    /// Updates the system proxy port and bypass domains ONLY if currently pointing at `old_port`.
    pub fn follow_port_with_bypass(
        &self,
        old_port: u16,
        new_port: u16,
        bypass: &[&str],
    ) -> Result<SystemProxyState, SystemProxyError> {
        self.backend
            .update_owned(old_port, Some(new_port), Some(bypass))
    }

    /// Hot-updates bypass domains ONLY on services currently owned exclusively by Meowoo at `our_port`.
    pub fn update_bypass_if_ours(
        &self,
        our_port: u16,
        bypass: &[&str],
    ) -> Result<SystemProxyState, SystemProxyError> {
        self.backend
            .update_owned(our_port, Some(our_port), Some(bypass))
    }

    fn enable_from_snapshot(
        &self,
        snapshot: &OsProxySnapshot,
        our_port: u16,
        bypass: &[&str],
    ) -> Result<EnableSystemProxyOutcome, SystemProxyError> {
        let conflict = Self::find_blocking_conflict(&self.backend, snapshot, our_port);
        if let Some((endpoint, kind)) = conflict {
            return Ok(EnableSystemProxyOutcome::Conflict { endpoint, kind });
        }
        if let Some((endpoint, kind)) = self.backend.enable_checked(our_port, bypass)? {
            return Ok(EnableSystemProxyOutcome::Conflict { endpoint, kind });
        }
        match snapshot.classify(our_port) {
            SystemProxyState::Off | SystemProxyState::Ours { .. } => {
                Ok(EnableSystemProxyOutcome::Enabled(SystemProxyState::Ours {
                    port: our_port,
                }))
            }
            SystemProxyState::OtherApp { endpoint } => {
                Ok(EnableSystemProxyOutcome::ReplacedStale {
                    state: SystemProxyState::Ours { port: our_port },
                    stale_endpoint: endpoint,
                })
            }
        }
    }

    fn find_blocking_conflict(
        backend: &B,
        snapshot: &OsProxySnapshot,
        our_port: u16,
    ) -> Option<(String, SystemProxyConflictKind)> {
        if snapshot.auto_config {
            return Some((
                PAC_AUTO_CONFIG_ENDPOINT.into(),
                SystemProxyConflictKind::PacAutoConfig,
            ));
        }

        let foreign = snapshot.foreign_endpoints(our_port);
        for ep in &foreign {
            if !is_loopback_host(&ep.host) {
                return Some((
                    format_host_port(&ep.host, ep.port),
                    SystemProxyConflictKind::RemoteProxy,
                ));
            }
        }

        let mut probed = HashSet::new();
        for ep in foreign {
            let key = (ep.host.trim().to_ascii_lowercase(), ep.port);
            if !probed.insert(key) {
                continue;
            }
            if ep.port != 0 && backend.is_loopback_endpoint_alive(&ep.host, ep.port) {
                return Some((
                    format_host_port(&ep.host, ep.port),
                    SystemProxyConflictKind::ActiveLocalProxy,
                ));
            }
        }

        None
    }
}

const SYSTEM_PREFERENCES_PLIST_PATH: &str =
    "/Library/Preferences/SystemConfiguration/preferences.plist";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ServiceProxySnapshot {
    http: ProxyEndpoint,
    https: ProxyEndpoint,
    socks: ProxyEndpoint,
    auto_config: bool,
    pac_url: String,
    bypass_domains: Vec<String>,
}

fn read_plist_bool(obj: &serde_json::Map<String, Value>, key: &str) -> bool {
    match obj.get(key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().is_some_and(|v| v != 0),
        _ => false,
    }
}

fn read_plist_str(obj: &serde_json::Map<String, Value>, key: &str) -> String {
    obj.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string()
}

fn read_plist_port(obj: &serde_json::Map<String, Value>, key: &str) -> u16 {
    obj.get(key)
        .and_then(Value::as_u64)
        .and_then(|v| u16::try_from(v).ok())
        .unwrap_or(0)
}

fn read_plist_endpoint(obj: &serde_json::Map<String, Value>, prefix: &str) -> ProxyEndpoint {
    ProxyEndpoint {
        enabled: read_plist_bool(obj, &format!("{prefix}Enable")),
        host: read_plist_str(obj, &format!("{prefix}Proxy")),
        port: read_plist_port(obj, &format!("{prefix}Port")),
    }
}

fn active_set_service_ids(root: &serde_json::Map<String, Value>) -> Option<HashSet<String>> {
    let current_set = root.get("CurrentSet")?.as_str()?.trim();
    let set_id = current_set
        .strip_prefix("/Sets/")
        .unwrap_or_else(|| current_set.trim_start_matches('/'));
    if set_id.is_empty() {
        return None;
    }
    let service_map = root
        .get("Sets")?
        .as_object()?
        .get(set_id)?
        .as_object()?
        .get("Network")?
        .as_object()?
        .get("Service")?
        .as_object()?;

    let mut ids = HashSet::with_capacity(service_map.len());
    for (svc_key, val) in service_map {
        let linked = val
            .as_object()
            .and_then(|obj| obj.get("__LINK__"))
            .and_then(Value::as_str)
            .and_then(|link| link.strip_prefix("/NetworkServices/"));
        ids.insert(linked.unwrap_or(svc_key.as_str()).to_string());
    }
    Some(ids)
}

fn parse_preferences_plist_json(json_str: &str) -> HashMap<String, ServiceProxySnapshot> {
    let Ok(Value::Object(root)) = serde_json::from_str::<Value>(json_str) else {
        return HashMap::new();
    };
    let Some(Value::Object(services)) = root.get("NetworkServices") else {
        return HashMap::new();
    };
    let active_ids = active_set_service_ids(&root);

    let mut out = HashMap::new();
    let mut duplicates = HashSet::new();
    for (svc_id, entry) in services {
        if let Some(ids) = &active_ids
            && !ids.contains(svc_id)
        {
            continue;
        }
        let Some(svc_obj) = entry.as_object() else {
            continue;
        };
        if read_plist_bool(svc_obj, "__INACTIVE__") {
            continue;
        }
        let Some(name) = svc_obj
            .get("UserDefinedName")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|n| !n.is_empty())
        else {
            continue;
        };
        if duplicates.contains(name) {
            continue;
        }
        if out.contains_key(name) {
            out.remove(name);
            duplicates.insert(name.to_string());
            continue;
        }

        let snap = svc_obj
            .get("Proxies")
            .and_then(Value::as_object)
            .map(|proxies| {
                let bypass_domains = proxies
                    .get("ExceptionsList")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                ServiceProxySnapshot {
                    http: read_plist_endpoint(proxies, "HTTP"),
                    https: read_plist_endpoint(proxies, "HTTPS"),
                    socks: read_plist_endpoint(proxies, "SOCKS"),
                    auto_config: read_plist_bool(proxies, "ProxyAutoConfigEnable"),
                    pac_url: read_plist_str(proxies, "ProxyAutoConfigURLString"),
                    bypass_domains,
                }
            })
            .unwrap_or_default();
        out.insert(name.to_string(), snap);
    }
    out
}

fn endpoint_matches_target(ep: &ProxyEndpoint, host: &str, port: u16) -> bool {
    ep.enabled && ep.host == host && ep.port == port
}

fn bypass_domains_match(existing: &[String], desired: &[&str]) -> bool {
    existing.len() == desired.len() && existing.iter().zip(desired).all(|(a, b)| a == b)
}

fn build_bypass_command(svc: &str, bypass: &[&str]) -> Vec<String> {
    let mut args = vec!["-setproxybypassdomains".to_string(), svc.to_string()];
    if bypass.is_empty() {
        args.push("Empty".to_string());
    } else {
        args.extend(bypass.iter().map(|d| (*d).to_string()));
    }
    args
}

/// Runs per-service command lists in parallel across distinct network services while keeping
/// commands for each individual service strictly sequential to prevent macOS SCPreferences
/// lost-update races within a single service's Proxies dictionary.
///
/// If any service fails during the parallel pass (for example due to transient macOS
/// `SCPreferencesLock` contention across services), all parallel workers finish first so the
/// database lock is released, and failed services are retried once serially to prevent partial
/// half-applied proxy state.
fn execute_service_command_plans<F>(
    plans: Vec<Vec<Vec<String>>>,
    runner: &F,
) -> Result<(), SystemProxyError>
where
    F: Fn(&[String]) -> Result<(), SystemProxyError> + Sync,
{
    let active: Vec<Vec<Vec<String>>> = plans.into_iter().filter(|p| !p.is_empty()).collect();
    match active.len() {
        0 => Ok(()),
        1 => {
            for cmd in &active[0] {
                runner(cmd)?;
            }
            Ok(())
        }
        _ => {
            let mut failed_indices: Vec<usize> = std::thread::scope(|scope| {
                let handles: Vec<_> = active
                    .iter()
                    .map(|cmds| {
                        scope.spawn(move || -> Result<(), SystemProxyError> {
                            for cmd in cmds {
                                runner(cmd)?;
                            }
                            Ok(())
                        })
                    })
                    .collect();

                let mut failed = Vec::new();
                for (idx, handle) in handles.into_iter().enumerate() {
                    match handle.join() {
                        Ok(Ok(())) => {}
                        Ok(Err(_)) | Err(_) => failed.push(idx),
                    }
                }
                failed
            });

            if failed_indices.is_empty() {
                return Ok(());
            }

            // Serial fallback pass after all concurrent writers have exited cleanly.
            failed_indices.sort_unstable();
            let mut first_err: Option<SystemProxyError> = None;
            for idx in failed_indices {
                for cmd in &active[idx] {
                    if let Err(err) = runner(cmd) {
                        if first_err.is_none() {
                            first_err = Some(err);
                        }
                        break;
                    }
                }
            }
            match first_err {
                Some(err) => Err(err),
                None => Ok(()),
            }
        }
    }
}

struct ServiceChangePlan<'a> {
    services: Vec<String>,
    snapshots: HashMap<String, ServiceProxySnapshot>,
    old_port: u16,
    new_port: Option<u16>,
    new_bypass: Option<&'a [&'a str]>,
    /// Attempted bypass list from a failed `take_over` or `follow_port_with_bypass`, so partial
    /// writes are recognized as Meowoo-owned during rollback and restored to pre-takeover originals.
    rollback_bypass: Option<&'a [&'a str]>,
    rollback: Option<(u16, &'a HashMap<String, ServiceProxySnapshot>)>,
    restore_partial_write: bool,
}

#[derive(Default, Debug)]
struct MacProxyTracking {
    originals: HashMap<String, ServiceProxySnapshot>,
    applied_bypass: HashMap<String, Vec<String>>,
}

#[derive(Default, Debug)]
pub(crate) struct MacSystemProxy {
    tracking: Mutex<MacProxyTracking>,
}

impl MacSystemProxy {
    fn enabled_network_services() -> Result<Vec<String>, SystemProxyError> {
        let out = run_command_with_timeout(
            Command::new(NETWORKSETUP_BIN).arg("-listallnetworkservices"),
            None,
            SYSPROXY_COMMAND_TIMEOUT,
        )
        .map_err(|e| SystemProxyError::Command(e.to_string()))?;
        if !out.status.success() {
            return Err(SystemProxyError::Command(
                String::from_utf8_lossy(&out.stderr).trim().to_string(),
            ));
        }
        let services = String::from_utf8_lossy(&out.stdout)
            .lines()
            .skip(1)
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('*'))
            .map(String::from)
            .collect();
        Ok(services)
    }

    fn read_service_proxy_snapshots() -> HashMap<String, ServiceProxySnapshot> {
        let out = match run_command_with_timeout(
            Command::new(PLUTIL_BIN).args([
                "-convert",
                "json",
                "-o",
                "-",
                SYSTEM_PREFERENCES_PLIST_PATH,
            ]),
            None,
            SYSPROXY_COMMAND_TIMEOUT,
        ) {
            Ok(out) if out.status.success() => out,
            Ok(out) => {
                debug!(
                    stderr = %String::from_utf8_lossy(&out.stderr).trim(),
                    "plutil failed to read preferences.plist"
                );
                return HashMap::new();
            }
            Err(err) => {
                debug!(
                    error = %err,
                    "failed to spawn plutil"
                );
                return HashMap::new();
            }
        };
        parse_preferences_plist_json(&String::from_utf8_lossy(&out.stdout))
    }

    fn load_services_and_snapshots()
    -> Result<(Vec<String>, HashMap<String, ServiceProxySnapshot>), SystemProxyError> {
        std::thread::scope(|scope| {
            let snap_handle = scope.spawn(Self::read_service_proxy_snapshots);
            let services = Self::enabled_network_services()?;
            let snapshots = snap_handle.join().unwrap_or_default();
            Ok((services, snapshots))
        })
    }

    fn run_networksetup(args: &[String]) -> Result<(), SystemProxyError> {
        let out = run_command_with_timeout(
            Command::new(NETWORKSETUP_BIN).args(args),
            None,
            SYSPROXY_COMMAND_TIMEOUT,
        )
        .map_err(|e| SystemProxyError::Command(e.to_string()))?;
        if out.status.success() {
            Ok(())
        } else {
            Err(SystemProxyError::Command(
                String::from_utf8_lossy(&out.stderr).trim().to_string(),
            ))
        }
    }

    fn build_set_commands(svc: &str, host: &str, port: u16, bypass: &[&str]) -> Vec<Vec<String>> {
        let port_s = port.to_string();
        let bypass_args = build_bypass_command(svc, bypass);
        vec![
            // Disable PAC Auto-Config first so `scutil --proxy` stops reporting PAC after takeover.
            vec![
                "-setautoproxystate".to_string(),
                svc.to_string(),
                "off".to_string(),
            ],
            vec![
                "-setwebproxy".to_string(),
                svc.to_string(),
                host.to_string(),
                port_s.clone(),
            ],
            vec![
                "-setsecurewebproxy".to_string(),
                svc.to_string(),
                host.to_string(),
                port_s.clone(),
            ],
            vec![
                "-setsocksfirewallproxy".to_string(),
                svc.to_string(),
                host.to_string(),
                port_s,
            ],
            bypass_args,
        ]
    }

    fn plan_set_commands(
        svc: &str,
        host: &str,
        port: u16,
        bypass: &[&str],
        current: Option<&ServiceProxySnapshot>,
    ) -> Vec<Vec<String>> {
        let Some(cur) = current else {
            return Self::build_set_commands(svc, host, port, bypass);
        };
        let port_s = port.to_string();
        let mut cmds = Vec::with_capacity(5);
        if cur.auto_config {
            cmds.push(vec![
                "-setautoproxystate".to_string(),
                svc.to_string(),
                "off".to_string(),
            ]);
        }
        if !endpoint_matches_target(&cur.http, host, port) {
            cmds.push(vec![
                "-setwebproxy".to_string(),
                svc.to_string(),
                host.to_string(),
                port_s.clone(),
            ]);
        }
        if !endpoint_matches_target(&cur.https, host, port) {
            cmds.push(vec![
                "-setsecurewebproxy".to_string(),
                svc.to_string(),
                host.to_string(),
                port_s.clone(),
            ]);
        }
        if !endpoint_matches_target(&cur.socks, host, port) {
            cmds.push(vec![
                "-setsocksfirewallproxy".to_string(),
                svc.to_string(),
                host.to_string(),
                port_s,
            ]);
        }
        if !bypass_domains_match(&cur.bypass_domains, bypass) {
            cmds.push(build_bypass_command(svc, bypass));
        }
        cmds
    }

    fn read_service_endpoints(svc: &str) -> Option<ServiceProxySnapshot> {
        let read = |flag: &str| {
            let out = run_command_with_timeout(
                Command::new(NETWORKSETUP_BIN).args([flag, svc]),
                None,
                SYSPROXY_COMMAND_TIMEOUT,
            )
            .ok()?;
            if !out.status.success() {
                return None;
            }
            let text = String::from_utf8(out.stdout).ok()?;
            let field = |name: &str| {
                text.lines()
                    .find_map(|line| line.strip_prefix(name))
                    .map(str::trim)
            };
            match field("Enabled:")? {
                "No" => Some(ProxyEndpoint {
                    enabled: false,
                    host: field("Server:").unwrap_or_default().into(),
                    port: field("Port:")
                        .and_then(|port| port.parse().ok())
                        .unwrap_or_default(),
                }),
                "Yes" => Some(ProxyEndpoint {
                    enabled: true,
                    host: field("Server:")?.to_owned(),
                    port: field("Port:")?.parse().ok()?,
                }),
                _ => None,
            }
        };
        let query = |flag: &str| {
            let output = run_command_with_timeout(
                Command::new(NETWORKSETUP_BIN).args([flag, svc]),
                None,
                SYSPROXY_COMMAND_TIMEOUT,
            )
            .ok()?;
            output
                .status
                .success()
                .then(|| String::from_utf8(output.stdout).ok())
                .flatten()
        };
        let pac = query("-getautoproxyurl")?;
        let auto_config = match pac
            .lines()
            .find_map(|line| line.strip_prefix("Enabled: "))?
            .trim()
        {
            "Yes" => true,
            "No" => false,
            _ => return None,
        };
        let bypass = query("-getproxybypassdomains")?;
        Some(ServiceProxySnapshot {
            http: read("-getwebproxy")?,
            https: read("-getsecurewebproxy")?,
            socks: read("-getsocksfirewallproxy")?,
            auto_config,
            pac_url: pac
                .lines()
                .find_map(|line| line.strip_prefix("URL: "))
                .map(str::trim)
                .filter(|url| *url != "(null)")
                .unwrap_or_default()
                .to_owned(),
            bypass_domains: bypass
                .lines()
                .map(str::trim)
                .filter(|line| {
                    !line.is_empty() && !line.starts_with("There aren't any bypass domains")
                })
                .map(str::to_owned)
                .collect(),
        })
    }

    fn take_over(
        &self,
        host: &str,
        port: u16,
        bypass: &[&str],
        force: bool,
    ) -> Result<Option<(String, SystemProxyConflictKind)>, SystemProxyError> {
        if !cfg!(target_os = "macos") {
            return Ok(None);
        }
        let (services, mut snapshots) = Self::load_services_and_snapshots()?;
        let services = services
            .into_iter()
            .map(|name| {
                let snapshot = snapshots
                    .remove(&name)
                    .or_else(|| Self::read_service_endpoints(&name))
                    .ok_or_else(|| {
                        SystemProxyError::Command(format!("无法读取 {name} 的代理设置，已取消接管"))
                    })?;
                Ok((name, snapshot))
            })
            .collect::<Result<Vec<_>, SystemProxyError>>()?;
        let result =
            self.apply_services(services, host, port, bypass, force, &Self::run_networksetup);
        if let Err(error) = &result
            && let Err(rollback) = self.change_services(port, None, None, Some(bypass), None, true)
        {
            return Err(SystemProxyError::Command(format!(
                "{error}，恢复原代理设置失败：{rollback}"
            )));
        }
        result
    }

    fn apply_services(
        &self,
        services: Vec<(String, ServiceProxySnapshot)>,
        host: &str,
        port: u16,
        bypass: &[&str],
        force: bool,
        runner: &(impl Fn(&[String]) -> Result<(), SystemProxyError> + Sync),
    ) -> Result<Option<(String, SystemProxyConflictKind)>, SystemProxyError> {
        if services.is_empty() {
            return Err(SystemProxyError::Command("没有可用的网络服务".into()));
        }
        if !force {
            for (_, current) in &services {
                let snapshot = OsProxySnapshot {
                    http: current.http.clone(),
                    https: current.https.clone(),
                    socks: current.socks.clone(),
                    auto_config: current.auto_config,
                };
                if let Some(conflict) =
                    SystemProxyService::find_blocking_conflict(self, &snapshot, port)
                {
                    return Ok(Some(conflict));
                }
            }
        }
        let mut tracking = self
            .tracking
            .lock()
            .map_err(|_| SystemProxyError::Command("无法读取原代理设置".into()))?;
        let bypass_owned: Vec<String> = bypass.iter().map(|d| (*d).to_string()).collect();
        let mut plans = Vec::new();
        let mut applied_names = Vec::with_capacity(services.len());
        for (name, mut current) in services {
            plans.push(Self::plan_set_commands(
                &name,
                host,
                port,
                bypass,
                Some(&current),
            ));
            let previous = tracking.originals.get(&name);
            let previous_applied = tracking.applied_bypass.get(&name);
            for (endpoint, prior) in [
                (&mut current.http, previous.map(|saved| &saved.http)),
                (&mut current.https, previous.map(|saved| &saved.https)),
                (&mut current.socks, previous.map(|saved| &saved.socks)),
            ] {
                if is_our_endpoint(endpoint, port) {
                    *endpoint = prior.cloned().unwrap_or_default();
                } else if !force && is_loopback_host(&endpoint.host) {
                    endpoint.enabled = false;
                }
            }
            if let Some(original) = previous {
                if !current.auto_config && current.pac_url == original.pac_url {
                    current.auto_config = original.auto_config;
                }
                let matches_our_bypass = previous_applied
                    .is_some_and(|prev| current.bypass_domains == *prev)
                    || bypass_domains_match(&current.bypass_domains, bypass);
                if matches_our_bypass {
                    current.bypass_domains.clone_from(&original.bypass_domains);
                }
            }
            tracking.originals.insert(name.clone(), current);
            applied_names.push(name);
        }
        execute_service_command_plans(plans, runner)?;
        for name in applied_names {
            tracking.applied_bypass.insert(name, bypass_owned.clone());
        }
        Ok(None)
    }

    fn change_services(
        &self,
        old_port: u16,
        new_port: Option<u16>,
        new_bypass: Option<&[&str]>,
        rollback_bypass: Option<&[&str]>,
        rollback: Option<(u16, &HashMap<String, ServiceProxySnapshot>)>,
        restore_partial_write: bool,
    ) -> Result<(), SystemProxyError> {
        if !cfg!(target_os = "macos") {
            return Ok(());
        }
        let (services, snapshots) = Self::load_services_and_snapshots()?;
        self.change_services_with(
            ServiceChangePlan {
                services,
                snapshots,
                old_port,
                new_port,
                new_bypass,
                rollback_bypass,
                rollback,
                restore_partial_write,
            },
            &Self::read_service_endpoints,
            &Self::run_networksetup,
            &|port, before| {
                self.change_services(
                    old_port,
                    None,
                    None,
                    new_bypass,
                    Some((port, before)),
                    false,
                )
            },
        )
    }

    fn change_services_with<R, F, Rb>(
        &self,
        plan: ServiceChangePlan<'_>,
        fallback_reader: &R,
        runner: &F,
        rollback_runner: &Rb,
    ) -> Result<(), SystemProxyError>
    where
        R: Fn(&str) -> Option<ServiceProxySnapshot>,
        F: Fn(&[String]) -> Result<(), SystemProxyError> + Sync,
        Rb: Fn(u16, &HashMap<String, ServiceProxySnapshot>) -> Result<(), SystemProxyError>,
    {
        let ServiceChangePlan {
            services,
            mut snapshots,
            old_port,
            new_port,
            new_bypass,
            rollback_bypass,
            rollback,
            restore_partial_write,
        } = plan;
        let mut tracking = self
            .tracking
            .lock()
            .map_err(|_| SystemProxyError::Command("无法读取原代理设置".into()))?;
        let enabled_services: HashSet<String> = services.iter().cloned().collect();
        let mut plans = Vec::new();
        let mut processed = Vec::new();
        let mut bypass_updated_services = Vec::new();
        let mut before_move = HashMap::new();
        let mut incomplete = false;
        let is_bypass_only = new_port == Some(old_port) && new_bypass.is_some();

        for name in services {
            let tracked = tracking.originals.contains_key(&name);
            let snapshot_owned_by_us = snapshots.get(&name).is_some_and(|snap| {
                is_our_endpoint(&snap.http, old_port)
                    || is_our_endpoint(&snap.https, old_port)
                    || is_our_endpoint(&snap.socks, old_port)
            });
            if !tracking.originals.is_empty() && !tracked && !snapshot_owned_by_us {
                continue;
            }
            let Some(mut current) = snapshots.remove(&name).or_else(|| fallback_reader(&name))
            else {
                incomplete = true;
                continue;
            };
            if let Some((port, previous)) = rollback
                && let Some(before) = previous.get(&name)
            {
                Self::match_moved_endpoints(&mut current, before, old_port, port);
            }
            let (owned_any, has_foreign_enabled) = Self::service_ownership(&current, old_port);
            if new_port.is_some() && new_bypass.is_some() && owned_any && !has_foreign_enabled {
                bypass_updated_services.push(name.clone());
            }
            plans.push(Self::plan_owned(
                &name,
                &current,
                tracking.originals.get(&name),
                tracking.applied_bypass.get(&name).map(Vec::as_slice),
                rollback_bypass,
                old_port,
                new_port,
                new_bypass,
                restore_partial_write,
            ));
            if new_port.is_some() {
                before_move.insert(name.clone(), current);
            }
            processed.push(name);
        }
        let result = execute_service_command_plans(plans, runner);
        if is_bypass_only && (result.is_err() || incomplete) {
            if let Some(desired) = new_bypass {
                let rollback_plans: Vec<Vec<Vec<String>>> = bypass_updated_services
                    .iter()
                    .filter_map(|name| {
                        let before = before_move.get(name)?;
                        if bypass_domains_match(&before.bypass_domains, desired) {
                            return None;
                        }
                        let refs: Vec<&str> =
                            before.bypass_domains.iter().map(String::as_str).collect();
                        Some(vec![build_bypass_command(name, &refs)])
                    })
                    .collect();
                let _ = execute_service_command_plans(rollback_plans, runner);
            }
            result?;
            return Err(SystemProxyError::Command(
                "部分网络服务的代理归属未知，已撤销绕过列表更新".into(),
            ));
        }
        if let Some(port) = new_port
            && (result.is_err() || incomplete)
        {
            drop(tracking);
            rollback_runner(port, &before_move).map_err(|error| {
                SystemProxyError::Command(format!("端口跟随及恢复原代理设置均失败：{error}"))
            })?;
            return result.and(Err(SystemProxyError::Command(
                "部分网络服务的代理归属未知，已撤销端口跟随".into(),
            )));
        }
        result?;
        if let Some(desired) = new_bypass
            && new_port.is_some()
        {
            let desired_owned: Vec<String> = desired.iter().map(|d| (*d).to_string()).collect();
            for name in bypass_updated_services {
                tracking.applied_bypass.insert(name, desired_owned.clone());
            }
        }
        if new_port.is_none() {
            for name in processed {
                tracking.originals.remove(&name);
                tracking.applied_bypass.remove(&name);
            }
            tracking
                .originals
                .retain(|name, _| enabled_services.contains(name));
            tracking
                .applied_bypass
                .retain(|name, _| enabled_services.contains(name));
        }
        if incomplete {
            return Err(SystemProxyError::Command(
                "部分网络服务的代理归属未知，已跳过这些服务".into(),
            ));
        }
        Ok(())
    }

    fn service_ownership(current: &ServiceProxySnapshot, our_port: u16) -> (bool, bool) {
        let mut owned_any = false;
        let mut has_foreign_enabled = false;
        for endpoint in [&current.http, &current.https, &current.socks] {
            if is_our_endpoint(endpoint, our_port) {
                owned_any = true;
            } else if endpoint.enabled {
                has_foreign_enabled = true;
            }
        }
        (owned_any, has_foreign_enabled)
    }

    fn match_moved_endpoints(
        current: &mut ServiceProxySnapshot,
        before: &ServiceProxySnapshot,
        old_port: u16,
        new_port: u16,
    ) {
        for (endpoint, prior) in [
            (&mut current.http, &before.http),
            (&mut current.https, &before.https),
            (&mut current.socks, &before.socks),
        ] {
            if is_our_endpoint(prior, old_port) && is_our_endpoint(endpoint, new_port) {
                endpoint.port = old_port;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn plan_owned(
        svc: &str,
        current: &ServiceProxySnapshot,
        original: Option<&ServiceProxySnapshot>,
        applied_bypass: Option<&[String]>,
        rollback_bypass: Option<&[&str]>,
        old_port: u16,
        new_port: Option<u16>,
        new_bypass: Option<&[&str]>,
        restore_partial_write: bool,
    ) -> Vec<Vec<String>> {
        if original.is_none() && new_port.is_none() {
            return Self::plan_clear_commands(svc, current, old_port);
        }
        let mut commands = Vec::new();
        let mut owned_any = false;
        let mut has_foreign_enabled = false;
        for (flag, endpoint, prior) in [
            (
                "-setwebproxy",
                &current.http,
                original.map(|item| &item.http),
            ),
            (
                "-setsecurewebproxy",
                &current.https,
                original.map(|item| &item.https),
            ),
            (
                "-setsocksfirewallproxy",
                &current.socks,
                original.map(|item| &item.socks),
            ),
        ] {
            if !is_our_endpoint(endpoint, old_port) {
                if endpoint.enabled {
                    has_foreign_enabled = true;
                }
                continue;
            }
            owned_any = true;
            if let Some(port) = new_port {
                if port != old_port {
                    commands.push(vec![
                        flag.into(),
                        svc.into(),
                        "127.0.0.1".into(),
                        port.to_string(),
                    ]);
                }
                continue;
            }
            if let Some(previous) = prior.filter(|saved| !saved.host.is_empty() && saved.port != 0)
            {
                commands.push(vec![
                    flag.into(),
                    svc.into(),
                    previous.host.clone(),
                    previous.port.to_string(),
                ]);
                if previous.enabled {
                    continue;
                }
            }
            commands.push(vec![format!("{flag}state"), svc.into(), "off".into()]);
        }
        if new_port.is_some() {
            if let Some(desired_bypass) = new_bypass
                && owned_any
                && !has_foreign_enabled
                && !bypass_domains_match(&current.bypass_domains, desired_bypass)
            {
                commands.push(build_bypass_command(svc, desired_bypass));
            }
            return commands;
        }
        // Only restore saved PAC/bypass when rolling back our own partial take_over write
        // or when this service is still owned exclusively by us; never clobber a foreign
        // proxy's settings or re-enable PAC after the user manually disabled all proxies.
        if let Some(original) = original
            && (restore_partial_write || (owned_any && !has_foreign_enabled))
        {
            if original.auto_config && !current.auto_config && current.pac_url == original.pac_url {
                commands.push(vec!["-setautoproxystate".into(), svc.into(), "on".into()]);
            }
            let current_matches_applied = applied_bypass
                .is_some_and(|applied| current.bypass_domains == *applied)
                || rollback_bypass.is_some_and(|attempted| {
                    bypass_domains_match(&current.bypass_domains, attempted)
                });
            if current_matches_applied && current.bypass_domains != original.bypass_domains {
                let orig_refs: Vec<&str> =
                    original.bypass_domains.iter().map(String::as_str).collect();
                commands.push(build_bypass_command(svc, &orig_refs));
            }
        }
        commands
    }

    fn plan_clear_commands(
        svc: &str,
        cur: &ServiceProxySnapshot,
        our_port: u16,
    ) -> Vec<Vec<String>> {
        let mut cmds = Vec::with_capacity(3);
        if is_our_endpoint(&cur.http, our_port) {
            cmds.push(vec![
                "-setwebproxystate".to_string(),
                svc.to_string(),
                "off".to_string(),
            ]);
        }
        if is_our_endpoint(&cur.https, our_port) {
            cmds.push(vec![
                "-setsecurewebproxystate".to_string(),
                svc.to_string(),
                "off".to_string(),
            ]);
        }
        if is_our_endpoint(&cur.socks, our_port) {
            cmds.push(vec![
                "-setsocksfirewallproxystate".to_string(),
                svc.to_string(),
                "off".to_string(),
            ]);
        }
        cmds
    }
}

impl SystemProxyBackend for MacSystemProxy {
    fn current(&self) -> Result<OsProxySnapshot, SystemProxyError> {
        if !cfg!(target_os = "macos") {
            return Ok(OsProxySnapshot::default());
        }
        let out = run_command_with_timeout(
            Command::new(SCUTIL_BIN).arg("--proxy"),
            None,
            SYSPROXY_COMMAND_TIMEOUT,
        )
        .map_err(|e| SystemProxyError::Command(e.to_string()))?;
        if !out.status.success() {
            return Err(SystemProxyError::Command(
                String::from_utf8_lossy(&out.stderr).trim().to_string(),
            ));
        }
        Ok(parse_scutil_proxy(&String::from_utf8_lossy(&out.stdout)))
    }

    fn set(&self, host: &str, port: u16, bypass: &[&str]) -> Result<(), SystemProxyError> {
        self.take_over(host, port, bypass, true).map(|_| ())
    }

    fn enable_checked(
        &self,
        port: u16,
        bypass: &[&str],
    ) -> Result<Option<(String, SystemProxyConflictKind)>, SystemProxyError> {
        self.take_over("127.0.0.1", port, bypass, false)
    }

    fn clear(&self, our_port: u16) -> Result<(), SystemProxyError> {
        self.change_services(our_port, None, None, None, None, false)
    }

    fn update_owned(
        &self,
        old_port: u16,
        new_port: Option<u16>,
        new_bypass: Option<&[&str]>,
    ) -> Result<SystemProxyState, SystemProxyError> {
        self.change_services(old_port, new_port, new_bypass, None, None, false)?;
        Ok(self.current()?.classify(new_port.unwrap_or(old_port)))
    }
}

/// Explicit opt-out environment variable disabling host OS system proxy reads/writes.
///
/// Useful for `MEOWOO_DEV=1` or custom `MEOWOO_DATA_DIR` sessions that want zero host side effects.
pub const ENV_NO_SYSPROXY: &str = "MEOWOO_NO_SYSPROXY";

/// Resolution policy for host OS system proxy integration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SystemProxyPolicy {
    /// Uses the real macOS system proxy (`scutil` / `networksetup` / `plutil`).
    Production,
    /// Uses an isolated in-memory backend; never reads or mutates host OS system proxy settings.
    DisabledForIsolation { reason: &'static str },
}

impl SystemProxyPolicy {
    #[must_use]
    pub fn uses_host_os(&self) -> bool {
        matches!(self, Self::Production)
    }
}

fn env_flag_enabled(raw: Option<&OsStr>) -> bool {
    raw.and_then(OsStr::to_str).is_some_and(|s| {
        let trimmed = s.trim();
        trimmed == "1" || trimmed.eq_ignore_ascii_case("true")
    })
}

/// Resolves whether a Meowoo instance may read or modify the host macOS system proxy.
///
/// Headless verification runs (including `MEOWOO_LIVE_HEADLESS=1`) ALWAYS disable host OS
/// system proxy integration so automated runs can never inspect or turn off the host's proxy.
/// Interactive sessions (such as `MEOWOO_DEV=1` or custom `MEOWOO_DATA_DIR`) can also opt into
/// isolation explicitly by setting `MEOWOO_NO_SYSPROXY=1`.
#[must_use]
pub fn resolve_system_proxy_policy(
    headless_or_live_headless: bool,
    env_no_sysproxy: Option<&OsStr>,
) -> SystemProxyPolicy {
    if headless_or_live_headless {
        return SystemProxyPolicy::DisabledForIsolation {
            reason: "无头验证模式默认隔离宿主机系统代理",
        };
    }
    if env_flag_enabled(env_no_sysproxy) {
        return SystemProxyPolicy::DisabledForIsolation {
            reason: "已通过 MEOWOO_NO_SYSPROXY 禁用宿主机系统代理",
        };
    }
    SystemProxyPolicy::Production
}

/// Resolves the system proxy policy from the current process environment.
#[must_use]
pub fn resolve_system_proxy_policy_from_env(headless: bool) -> SystemProxyPolicy {
    let live_headless = env_flag_enabled(std::env::var_os("MEOWOO_LIVE_HEADLESS").as_deref());
    let env_no_sysproxy = std::env::var_os(ENV_NO_SYSPROXY);
    resolve_system_proxy_policy(headless || live_headless, env_no_sysproxy.as_deref())
}

#[derive(Default, Debug)]
struct InMemoryProxyState {
    snapshot: OsProxySnapshot,
    bypass_domains: Vec<String>,
}

/// Side-effect-free in-memory [`SystemProxyBackend`] for isolated verification and tests.
///
/// Tracks proxy state and applied bypass domains in process memory so startup inspection, periodic
/// polling, UI toggles, hot bypass edits, port changes, and shutdown cleanup stay internally
/// consistent without invoking macOS `scutil`, `networksetup`, or `plutil` or probing host sockets.
#[derive(Default, Debug)]
pub struct InMemorySystemProxy {
    state: Mutex<InMemoryProxyState>,
}

impl InMemorySystemProxy {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_snapshot(snapshot: OsProxySnapshot) -> Self {
        Self {
            state: Mutex::new(InMemoryProxyState {
                snapshot,
                bypass_domains: Vec::new(),
            }),
        }
    }

    #[must_use]
    pub fn bypass_domains(&self) -> Vec<String> {
        self.state
            .lock()
            .map(|guard| guard.bypass_domains.clone())
            .unwrap_or_default()
    }
}

impl SystemProxyBackend for InMemorySystemProxy {
    fn update_owned(
        &self,
        old_port: u16,
        new_port: Option<u16>,
        new_bypass: Option<&[&str]>,
    ) -> Result<SystemProxyState, SystemProxyError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| SystemProxyError::Command("in-memory sysproxy lock poisoned".into()))?;
        let mut owned_any = false;
        let mut has_foreign_enabled = false;
        let OsProxySnapshot {
            http, https, socks, ..
        } = &mut state.snapshot;
        for endpoint in [http, https, socks] {
            if is_our_endpoint(endpoint, old_port) {
                owned_any = true;
                if let Some(port) = new_port {
                    endpoint.port = port;
                } else {
                    *endpoint = ProxyEndpoint::default();
                }
            } else if endpoint.enabled {
                has_foreign_enabled = true;
            }
        }
        if owned_any && !has_foreign_enabled {
            if new_port.is_none() {
                state.bypass_domains.clear();
            } else if let Some(bypass) = new_bypass {
                state.bypass_domains = bypass.iter().map(|d| (*d).to_string()).collect();
            }
        }
        Ok(state.snapshot.classify(new_port.unwrap_or(old_port)))
    }

    fn current(&self) -> Result<OsProxySnapshot, SystemProxyError> {
        Ok(self
            .state
            .lock()
            .map_err(|_| SystemProxyError::Command("in-memory sysproxy lock poisoned".into()))?
            .snapshot
            .clone())
    }

    fn set(&self, host: &str, port: u16, bypass: &[&str]) -> Result<(), SystemProxyError> {
        let ep = ProxyEndpoint {
            enabled: true,
            host: host.to_string(),
            port,
        };
        let mut state = self
            .state
            .lock()
            .map_err(|_| SystemProxyError::Command("in-memory sysproxy lock poisoned".into()))?;
        state.snapshot = OsProxySnapshot {
            http: ep.clone(),
            https: ep.clone(),
            socks: ep,
            auto_config: false,
        };
        state.bypass_domains = bypass.iter().map(|d| (*d).to_string()).collect();
        Ok(())
    }

    fn clear(&self, our_port: u16) -> Result<(), SystemProxyError> {
        self.update_owned(our_port, None, None).map(|_| ())
    }

    fn is_loopback_endpoint_alive(&self, _host: &str, _port: u16) -> bool {
        false
    }
}

#[derive(Debug)]
enum PolicySystemProxyInner {
    /// Real macOS system proxy (`scutil` / `networksetup` / `plutil`).
    Mac(MacSystemProxy),
    /// Isolated in-memory system proxy with zero host OS side effects.
    Isolated(InMemorySystemProxy),
}

/// Runtime [`SystemProxyBackend`] resolved exclusively from a [`SystemProxyPolicy`].
///
/// The underlying host macOS implementation is crate-private so callers outside
/// `meowoo-platform` cannot bypass [`SystemProxyPolicy`] and mutate the host proxy
/// during headless verification or tests:
///
/// ```compile_fail
/// use meowoo_platform::MacSystemProxy;
/// let _ = MacSystemProxy;
/// ```
///
/// ```compile_fail
/// use meowoo_platform::PolicySystemProxy;
/// let _ = PolicySystemProxy::Mac;
/// ```
#[derive(Debug)]
pub struct PolicySystemProxy(PolicySystemProxyInner);

impl PolicySystemProxy {
    #[must_use]
    pub fn from_policy(policy: &SystemProxyPolicy) -> Self {
        match policy {
            SystemProxyPolicy::Production => {
                Self(PolicySystemProxyInner::Mac(MacSystemProxy::default()))
            }
            SystemProxyPolicy::DisabledForIsolation { .. } => {
                Self(PolicySystemProxyInner::Isolated(InMemorySystemProxy::new()))
            }
        }
    }

    #[must_use]
    pub fn uses_host_os(&self) -> bool {
        matches!(self.0, PolicySystemProxyInner::Mac(_))
    }
}

impl SystemProxyBackend for PolicySystemProxy {
    fn enable_checked(
        &self,
        port: u16,
        bypass: &[&str],
    ) -> Result<Option<(String, SystemProxyConflictKind)>, SystemProxyError> {
        match &self.0 {
            PolicySystemProxyInner::Mac(mac) => mac.enable_checked(port, bypass),
            PolicySystemProxyInner::Isolated(mem) => mem.enable_checked(port, bypass),
        }
    }

    fn update_owned(
        &self,
        old_port: u16,
        new_port: Option<u16>,
        new_bypass: Option<&[&str]>,
    ) -> Result<SystemProxyState, SystemProxyError> {
        match &self.0 {
            PolicySystemProxyInner::Mac(mac) => mac.update_owned(old_port, new_port, new_bypass),
            PolicySystemProxyInner::Isolated(mem) => {
                mem.update_owned(old_port, new_port, new_bypass)
            }
        }
    }
    fn current(&self) -> Result<OsProxySnapshot, SystemProxyError> {
        match &self.0 {
            PolicySystemProxyInner::Mac(mac) => mac.current(),
            PolicySystemProxyInner::Isolated(mem) => mem.current(),
        }
    }

    fn set(&self, host: &str, port: u16, bypass: &[&str]) -> Result<(), SystemProxyError> {
        match &self.0 {
            PolicySystemProxyInner::Mac(mac) => mac.set(host, port, bypass),
            PolicySystemProxyInner::Isolated(mem) => mem.set(host, port, bypass),
        }
    }

    fn clear(&self, our_port: u16) -> Result<(), SystemProxyError> {
        match &self.0 {
            PolicySystemProxyInner::Mac(mac) => mac.clear(our_port),
            PolicySystemProxyInner::Isolated(mem) => mem.clear(our_port),
        }
    }

    fn is_loopback_endpoint_alive(&self, host: &str, port: u16) -> bool {
        match &self.0 {
            PolicySystemProxyInner::Mac(mac) => mac.is_loopback_endpoint_alive(host, port),
            PolicySystemProxyInner::Isolated(mem) => mem.is_loopback_endpoint_alive(host, port),
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use std::net::TcpListener;

    use super::*;

    struct FakeBackend {
        snapshot: Mutex<OsProxySnapshot>,
        alive_loopback: HashSet<(String, u16)>,
    }

    impl FakeBackend {
        fn new(snapshot: OsProxySnapshot, alive_loopback: Vec<(&str, u16)>) -> Self {
            Self {
                snapshot: Mutex::new(snapshot),
                alive_loopback: alive_loopback
                    .into_iter()
                    .map(|(h, p)| (h.to_ascii_lowercase(), p))
                    .collect(),
            }
        }

        fn snapshot(&self) -> OsProxySnapshot {
            self.snapshot.lock().expect("lock snapshot").clone()
        }

        fn set_snapshot(&self, next: OsProxySnapshot) {
            *self.snapshot.lock().expect("lock snapshot") = next;
        }
    }

    impl SystemProxyBackend for FakeBackend {
        fn current(&self) -> Result<OsProxySnapshot, SystemProxyError> {
            Ok(self.snapshot())
        }

        fn set(&self, host: &str, port: u16, _bypass: &[&str]) -> Result<(), SystemProxyError> {
            let ep = ProxyEndpoint {
                enabled: true,
                host: host.into(),
                port,
            };
            self.set_snapshot(OsProxySnapshot {
                http: ep.clone(),
                https: ep.clone(),
                socks: ep,
                auto_config: false,
            });
            Ok(())
        }

        fn clear(&self, _our_port: u16) -> Result<(), SystemProxyError> {
            self.set_snapshot(OsProxySnapshot::default());
            Ok(())
        }

        fn is_loopback_endpoint_alive(&self, host: &str, port: u16) -> bool {
            self.alive_loopback
                .contains(&(host.trim().to_ascii_lowercase(), port))
        }
    }

    #[test]
    fn service_conflict_aborts_all_writes_and_takeover_only_restores_unchanged_fields() {
        let backend = MacSystemProxy::default();
        let corporate = ServiceProxySnapshot {
            http: ProxyEndpoint {
                enabled: true,
                host: "corp.example".into(),
                port: 8080,
            },
            auto_config: true,
            pac_url: "https://corp.example/pac".into(),
            bypass_domains: vec!["corp.example".into()],
            ..Default::default()
        };
        let services = vec![
            ("Wi-Fi".into(), ServiceProxySnapshot::default()),
            ("Ethernet".into(), corporate.clone()),
        ];
        let result = backend
            .apply_services(
                services.clone(),
                "127.0.0.1",
                17890,
                DEFAULT_SYSTEM_PROXY_BYPASS,
                false,
                &|_| panic!("unexpected write"),
            )
            .unwrap();
        assert_eq!(
            result,
            Some((
                PAC_AUTO_CONFIG_ENDPOINT.into(),
                SystemProxyConflictKind::PacAutoConfig
            ))
        );
        backend
            .apply_services(
                services,
                "127.0.0.1",
                17890,
                DEFAULT_SYSTEM_PROXY_BYPASS,
                true,
                &|_| Ok(()),
            )
            .unwrap();
        let tracking = backend.tracking.lock().unwrap();
        let original = tracking.originals.get("Ethernet");
        let applied = tracking.applied_bypass.get("Ethernet").map(Vec::as_slice);
        assert_eq!(original, Some(&corporate));
        let mut now = ServiceProxySnapshot {
            http: ProxyEndpoint {
                enabled: true,
                host: "127.0.0.1".into(),
                port: 17890,
            },
            https: ProxyEndpoint {
                enabled: true,
                host: "new.example".into(),
                port: 8081,
            },
            pac_url: corporate.pac_url,
            bypass_domains: DEFAULT_SYSTEM_PROXY_BYPASS
                .iter()
                .map(|item| (*item).to_owned())
                .collect(),
            ..Default::default()
        };
        let follow = MacSystemProxy::plan_owned(
            "Ethernet",
            &now,
            original,
            applied,
            None,
            17890,
            Some(18890),
            None,
            false,
        );
        assert_eq!(
            follow,
            vec![vec!["-setwebproxy", "Ethernet", "127.0.0.1", "18890"]]
        );
        now.http.port = 18890;
        // Mixed ownership (active foreign HTTPS alongside our HTTP): only restore our HTTP
        // endpoint; do NOT re-enable saved PAC or overwrite bypass domains over the foreign proxy.
        let mixed_clear = MacSystemProxy::plan_owned(
            "Ethernet", &now, original, applied, None, 18890, None, None, false,
        );
        assert_eq!(
            mixed_clear,
            vec![vec!["-setwebproxy", "Ethernet", "corp.example", "8080"]]
        );
        // Full foreign takeover (zero endpoints owned by us) with untouched pac_url / bypass:
        // normal clear must emit zero OS mutations.
        let foreign_only = ServiceProxySnapshot {
            http: ProxyEndpoint {
                enabled: true,
                host: "127.0.0.1".into(),
                port: 7897,
            },
            https: ProxyEndpoint {
                enabled: true,
                host: "127.0.0.1".into(),
                port: 7897,
            },
            socks: ProxyEndpoint {
                enabled: true,
                host: "127.0.0.1".into(),
                port: 7897,
            },
            pac_url: now.pac_url.clone(),
            bypass_domains: now.bypass_domains.clone(),
            ..Default::default()
        };
        assert!(
            MacSystemProxy::plan_owned(
                "Ethernet",
                &foreign_only,
                original,
                applied,
                None,
                18890,
                None,
                None,
                false,
            )
            .is_empty()
        );
        // User manually turned off all manual proxies while pac_url / bypass remain unchanged:
        // normal clear must NOT silently re-enable the old PAC.
        let all_disabled = ServiceProxySnapshot {
            pac_url: now.pac_url.clone(),
            bypass_domains: now.bypass_domains.clone(),
            ..Default::default()
        };
        assert!(
            MacSystemProxy::plan_owned(
                "Ethernet",
                &all_disabled,
                original,
                applied,
                None,
                18890,
                None,
                None,
                false,
            )
            .is_empty()
        );
        // Partial take_over write rollback (restore_partial_write = true) still restores PAC &
        // bypass even if no protocol endpoint had been written to our port yet.
        assert_eq!(
            MacSystemProxy::plan_owned(
                "Ethernet",
                &all_disabled,
                original,
                applied,
                None,
                18890,
                None,
                None,
                true,
            ),
            vec![
                vec!["-setautoproxystate", "Ethernet", "on"],
                vec!["-setproxybypassdomains", "Ethernet", "corp.example"],
            ]
        );
        // Exclusively owned by us (no active foreign proxy): restores our endpoint, PAC, and bypass.
        now.https.enabled = false;
        let exclusive_clear = MacSystemProxy::plan_owned(
            "Ethernet", &now, original, applied, None, 18890, None, None, false,
        );
        assert_eq!(
            exclusive_clear,
            vec![
                vec!["-setwebproxy", "Ethernet", "corp.example", "8080"],
                vec!["-setautoproxystate", "Ethernet", "on"],
                vec!["-setproxybypassdomains", "Ethernet", "corp.example"],
            ]
        );
        // If PAC/bypass were changed externally, exclusively owned clear still leaves them alone.
        now.pac_url = "changed".into();
        now.bypass_domains.clear();
        assert_eq!(
            MacSystemProxy::plan_owned(
                "Ethernet", &now, original, applied, None, 18890, None, None, false,
            ),
            vec![vec!["-setwebproxy", "Ethernet", "corp.example", "8080"]]
        );
    }

    #[test]
    fn interrupted_port_move_restores_only_protocols_owned_before_the_move() {
        let endpoint = |port| ProxyEndpoint {
            enabled: true,
            host: "127.0.0.1".to_owned(),
            port,
        };
        let before = ServiceProxySnapshot {
            http: endpoint(17890),
            https: endpoint(18890),
            socks: endpoint(17890),
            ..Default::default()
        };
        let mut current = before.clone();
        current.http.port = 18890;
        MacSystemProxy::match_moved_endpoints(&mut current, &before, 17890, 18890);
        let commands = MacSystemProxy::plan_owned(
            "Wi-Fi", &current, None, None, None, 17890, None, None, false,
        );
        assert_eq!(
            commands,
            vec![
                vec!["-setwebproxystate", "Wi-Fi", "off"],
                vec!["-setsocksfirewallproxystate", "Wi-Fi", "off"],
            ]
        );
    }

    #[test]
    fn mixed_service_cleanup_preserves_foreign_https() {
        let service =
            SystemProxyService::new(InMemorySystemProxy::with_snapshot(OsProxySnapshot {
                http: ProxyEndpoint {
                    enabled: true,
                    host: "127.0.0.1".into(),
                    port: 17890,
                },
                https: ProxyEndpoint {
                    enabled: true,
                    host: "corp.example".into(),
                    port: 8080,
                },
                ..Default::default()
            }));
        assert!(matches!(
            service.disable_if_ours(17890).unwrap(),
            SystemProxyState::OtherApp { .. }
        ));
        let actual = service.backend.current().unwrap();
        assert!(!actual.http.enabled);
        assert_eq!(actual.https.host, "corp.example");
    }

    #[test]
    fn enables_follows_port_and_clears_own_proxy() {
        let svc = SystemProxyService::new(FakeBackend::new(OsProxySnapshot::default(), vec![]));
        assert_eq!(svc.inspect(17890).unwrap(), SystemProxyState::Off);
        assert_eq!(
            svc.enable(17890).unwrap(),
            EnableSystemProxyOutcome::Enabled(SystemProxyState::Ours { port: 17890 })
        );
        let snap = svc.backend.snapshot();
        assert_eq!(snap.http.host, "127.0.0.1");
        assert_eq!(snap.http.port, 17890);
        assert_eq!(snap.https.port, 17890);
        assert_eq!(snap.socks.port, 17890);
        assert!(!snap.auto_config);

        assert_eq!(
            svc.follow_port(17890, 17891).unwrap(),
            SystemProxyState::Ours { port: 17891 }
        );
        assert_eq!(svc.disable_if_ours(17891).unwrap(), SystemProxyState::Off);
    }

    #[test]
    fn dead_loopback_leftover_is_automatically_replaced_on_enable_and_toggle() {
        let scutil_stale = r#"
<dictionary> {
  HTTPEnable : 1
  HTTPPort : 7890
  HTTPProxy : 127.0.0.1
  HTTPSEnable : 1
  HTTPSPort : 7890
  HTTPSProxy : 127.0.0.1
  SOCKSEnable : 1
  SOCKSPort : 7890
  SOCKSProxy : 127.0.0.1
}
"#;
        let parsed = parse_scutil_proxy(scutil_stale);
        let svc = SystemProxyService::new(FakeBackend::new(parsed, vec![]));

        assert_eq!(
            svc.inspect(17890).unwrap(),
            SystemProxyState::OtherApp {
                endpoint: "127.0.0.1:7890".into()
            }
        );

        assert_eq!(
            svc.toggle(17890).unwrap(),
            ToggleSystemProxyOutcome::ReplacedStale {
                state: SystemProxyState::Ours { port: 17890 },
                stale_endpoint: "127.0.0.1:7890".into(),
            }
        );
        let snap = svc.backend.snapshot();
        assert!(snap.http.enabled && snap.http.host == "127.0.0.1" && snap.http.port == 17890);
        assert!(snap.https.enabled && snap.https.host == "127.0.0.1" && snap.https.port == 17890);
        assert!(snap.socks.enabled && snap.socks.host == "127.0.0.1" && snap.socks.port == 17890);
        assert!(!snap.auto_config);
        assert_eq!(
            svc.inspect(17890).unwrap(),
            SystemProxyState::Ours { port: 17890 }
        );
    }

    #[test]
    fn active_local_proxy_reports_conflict_until_explicit_force_takeover() {
        let scutil_active = r#"
<dictionary> {
  HTTPEnable : 1
  HTTPPort : 7897
  HTTPProxy : 127.0.0.1
}
"#;
        let parsed = parse_scutil_proxy(scutil_active);
        let svc = SystemProxyService::new(FakeBackend::new(parsed, vec![("127.0.0.1", 7897)]));

        assert_eq!(
            svc.enable(17890).unwrap(),
            EnableSystemProxyOutcome::Conflict {
                endpoint: "127.0.0.1:7897".into(),
                kind: SystemProxyConflictKind::ActiveLocalProxy,
            }
        );
        // Must leave the active proxy untouched before confirmation.
        assert_eq!(svc.backend.snapshot().http.port, 7897);

        // disable_if_ours and follow_port must never disturb another app's proxy.
        assert_eq!(
            svc.disable_if_ours(17890).unwrap(),
            SystemProxyState::OtherApp {
                endpoint: "127.0.0.1:7897".into()
            }
        );
        assert_eq!(
            svc.follow_port(17890, 17891).unwrap(),
            SystemProxyState::OtherApp {
                endpoint: "127.0.0.1:7897".into()
            }
        );
        assert_eq!(svc.backend.snapshot().http.port, 7897);

        // Explicit confirmation forces takeover.
        assert_eq!(
            svc.force_takeover(17890).unwrap(),
            SystemProxyState::Ours { port: 17890 }
        );
        let snap = svc.backend.snapshot();
        assert_eq!(snap.http.host, "127.0.0.1");
        assert_eq!(snap.http.port, 17890);
        assert_eq!(snap.https.port, 17890);
        assert_eq!(snap.socks.port, 17890);
        assert!(!snap.auto_config);
        assert_eq!(
            svc.inspect(17890).unwrap(),
            SystemProxyState::Ours { port: 17890 }
        );

        // Turning off later clears cleanly to Off without restoring the old app's proxy.
        assert_eq!(svc.disable_if_ours(17890).unwrap(), SystemProxyState::Off);
        assert_eq!(svc.inspect(17890).unwrap(), SystemProxyState::Off);
    }

    #[test]
    fn mixed_dead_http_and_active_https_still_requires_confirmation() {
        let snap = OsProxySnapshot {
            http: ProxyEndpoint {
                enabled: true,
                host: "127.0.0.1".into(),
                port: 7890,
            },
            https: ProxyEndpoint {
                enabled: true,
                host: "127.0.0.1".into(),
                port: 7897,
            },
            socks: ProxyEndpoint::default(),
            auto_config: false,
        };
        let svc = SystemProxyService::new(FakeBackend::new(snap, vec![("127.0.0.1", 7897)]));

        assert_eq!(
            svc.enable(17890).unwrap(),
            EnableSystemProxyOutcome::Conflict {
                endpoint: "127.0.0.1:7897".into(),
                kind: SystemProxyConflictKind::ActiveLocalProxy,
            }
        );
    }

    #[test]
    fn remote_proxy_always_requires_confirmation_and_force_takeover_succeeds() {
        let snap = OsProxySnapshot {
            http: ProxyEndpoint {
                enabled: true,
                host: "10.0.0.5".into(),
                port: 8080,
            },
            ..OsProxySnapshot::default()
        };
        let svc = SystemProxyService::new(FakeBackend::new(snap, vec![]));

        assert_eq!(
            svc.enable(17890).unwrap(),
            EnableSystemProxyOutcome::Conflict {
                endpoint: "10.0.0.5:8080".into(),
                kind: SystemProxyConflictKind::RemoteProxy,
            }
        );
        assert_eq!(svc.backend.snapshot().http.host, "10.0.0.5");

        assert_eq!(
            svc.force_takeover(17890).unwrap(),
            SystemProxyState::Ours { port: 17890 }
        );
        assert_eq!(
            svc.inspect(17890).unwrap(),
            SystemProxyState::Ours { port: 17890 }
        );
    }

    #[test]
    fn pac_auto_config_requires_confirmation_and_force_takeover_clears_pac_flag() {
        let scutil_pac = r#"
<dictionary> {
  ProxyAutoConfigEnable : 1
  ProxyAutoConfigURLString : http://127.0.0.1:9999/proxy.pac
  HTTPEnable : 1
  HTTPPort : 17890
  HTTPProxy : 127.0.0.1
}
"#;
        let parsed = parse_scutil_proxy(scutil_pac);
        assert!(parsed.auto_config);
        let svc = SystemProxyService::new(FakeBackend::new(parsed, vec![]));

        assert_eq!(
            svc.inspect(17890).unwrap(),
            SystemProxyState::OtherApp {
                endpoint: PAC_AUTO_CONFIG_ENDPOINT.into()
            }
        );
        assert_eq!(
            svc.enable(17890).unwrap(),
            EnableSystemProxyOutcome::Conflict {
                endpoint: PAC_AUTO_CONFIG_ENDPOINT.into(),
                kind: SystemProxyConflictKind::PacAutoConfig,
            }
        );
        // follow_port and disable_if_ours must not touch PAC Auto-Config.
        assert_eq!(
            svc.follow_port(17890, 17891).unwrap(),
            SystemProxyState::OtherApp {
                endpoint: PAC_AUTO_CONFIG_ENDPOINT.into()
            }
        );
        assert_eq!(
            svc.disable_if_ours(17890).unwrap(),
            SystemProxyState::OtherApp {
                endpoint: PAC_AUTO_CONFIG_ENDPOINT.into()
            }
        );
        assert!(svc.backend.snapshot().auto_config);

        assert_eq!(
            svc.force_takeover(17890).unwrap(),
            SystemProxyState::Ours { port: 17890 }
        );
        let after = svc.backend.snapshot();
        assert!(
            !after.auto_config,
            "PAC auto_config must be cleared on takeover"
        );
        assert!(after.http.enabled && after.http.host == "127.0.0.1" && after.http.port == 17890);
        assert!(
            after.https.enabled && after.https.host == "127.0.0.1" && after.https.port == 17890
        );
        assert!(
            after.socks.enabled && after.socks.host == "127.0.0.1" && after.socks.port == 17890
        );
        assert_eq!(
            svc.inspect(17890).unwrap(),
            SystemProxyState::Ours { port: 17890 }
        );
    }

    #[test]
    fn takeover_followed_by_external_hijack_never_clears_new_owners_proxy() {
        let svc = SystemProxyService::new(FakeBackend::new(OsProxySnapshot::default(), vec![]));
        assert_eq!(
            svc.force_takeover(17890).unwrap(),
            SystemProxyState::Ours { port: 17890 }
        );

        // Simulate another app taking over after Meowoo took control.
        svc.backend.set_snapshot(OsProxySnapshot {
            http: ProxyEndpoint {
                enabled: true,
                host: "127.0.0.1".into(),
                port: 8888,
            },
            ..OsProxySnapshot::default()
        });

        // Quit/disable must NOT wipe the other app's proxy.
        assert_eq!(
            svc.disable_if_ours(17890).unwrap(),
            SystemProxyState::OtherApp {
                endpoint: "127.0.0.1:8888".into()
            }
        );
        assert_eq!(svc.backend.snapshot().http.port, 8888);
    }

    #[test]
    fn mac_set_commands_disable_pac_and_configure_all_proxy_protocols() {
        let cmds = MacSystemProxy::build_set_commands(
            "Wi-Fi",
            "127.0.0.1",
            17890,
            DEFAULT_SYSTEM_PROXY_BYPASS,
        );
        assert_eq!(cmds[0], vec!["-setautoproxystate", "Wi-Fi", "off"]);
        assert_eq!(cmds[1], vec!["-setwebproxy", "Wi-Fi", "127.0.0.1", "17890"]);
        assert_eq!(
            cmds[2],
            vec!["-setsecurewebproxy", "Wi-Fi", "127.0.0.1", "17890"]
        );
        assert_eq!(
            cmds[3],
            vec!["-setsocksfirewallproxy", "Wi-Fi", "127.0.0.1", "17890"]
        );
        assert_eq!(cmds[4][0], "-setproxybypassdomains");
        assert_eq!(cmds[4][1], "Wi-Fi");
        assert!(cmds[4].iter().any(|a| a == "127.0.0.1"));
    }

    #[test]
    fn mixed_dead_http_and_remote_https_still_requires_confirmation() {
        let snap = OsProxySnapshot {
            http: ProxyEndpoint {
                enabled: true,
                host: "127.0.0.1".into(),
                port: 7890,
            },
            https: ProxyEndpoint {
                enabled: true,
                host: "10.0.0.8".into(),
                port: 8080,
            },
            socks: ProxyEndpoint::default(),
            auto_config: false,
        };
        let svc = SystemProxyService::new(FakeBackend::new(snap, vec![]));

        assert_eq!(
            svc.enable(17890).unwrap(),
            EnableSystemProxyOutcome::Conflict {
                endpoint: "10.0.0.8:8080".into(),
                kind: SystemProxyConflictKind::RemoteProxy,
            }
        );
    }

    #[test]
    fn loopback_host_classification_and_real_loopback_probe_work() {
        assert!(is_loopback_host("127.0.0.1"));
        assert!(is_loopback_host("localhost"));
        assert!(is_loopback_host("LOCALHOST"));
        assert!(is_loopback_host("::1"));
        assert!(is_loopback_host("[::1]"));
        assert!(!is_loopback_host("10.0.0.1"));
        assert!(!is_loopback_host("proxy.example.com"));
        assert!(!is_loopback_host(""));

        // Concurrent tests spawn subprocesses whose brief XNU `posix_spawn` fd-table copy can keep
        // a dropped listener's kernel refcount alive for a few milliseconds until `FD_CLOEXEC` runs.
        let wait_closed = |host: &str, p: u16| {
            let deadline = std::time::Instant::now() + Duration::from_millis(500);
            while probe_loopback_endpoint_alive(host, p, Duration::from_millis(120)) {
                if std::time::Instant::now() >= deadline {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            true
        };

        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind ephemeral loopback");
        let port = listener.local_addr().expect("local addr").port();
        assert!(probe_loopback_endpoint_alive(
            "127.0.0.1",
            port,
            Duration::from_millis(120)
        ));
        assert!(probe_loopback_endpoint_alive(
            "localhost",
            port,
            Duration::from_millis(120)
        ));
        drop(listener);
        assert!(wait_closed("127.0.0.1", port));
        assert!(wait_closed("localhost", port));
        assert!(!probe_loopback_endpoint_alive(
            "127.0.0.1",
            0,
            Duration::from_millis(120)
        ));
        // Non-loopback host must fail closed (true) so it can never be silently overwritten.
        assert!(probe_loopback_endpoint_alive(
            "10.0.0.5",
            8080,
            Duration::from_millis(120)
        ));
        if let Ok(v6_listener) = TcpListener::bind(("::1", 0)) {
            let v6_port = v6_listener.local_addr().expect("v6 local addr").port();
            assert!(probe_loopback_endpoint_alive(
                "[::1]",
                v6_port,
                Duration::from_millis(120)
            ));
            drop(v6_listener);
            assert!(wait_closed("::1", v6_port));
        }
    }

    #[test]
    fn parse_preferences_plist_json_extracts_active_services_and_drops_duplicates_and_inactive() {
        let json = r#"{
            "NetworkServices": {
                "svc-wifi": {
                    "UserDefinedName": "Wi-Fi",
                    "Proxies": {
                        "HTTPEnable": 1,
                        "HTTPProxy": "127.0.0.1",
                        "HTTPPort": 17890,
                        "HTTPSEnable": 0,
                        "HTTPSProxy": "127.0.0.1",
                        "HTTPSPort": 7890,
                        "SOCKSEnable": true,
                        "SOCKSProxy": "127.0.0.1",
                        "SOCKSPort": 17890,
                        "ProxyAutoConfigEnable": 1,
                        "ExceptionsList": ["127.0.0.1", "localhost"]
                    }
                },
                "svc-inactive": {
                    "UserDefinedName": "Old VPN",
                    "__INACTIVE__": 1,
                    "Proxies": {
                        "HTTPEnable": 1,
                        "HTTPProxy": "10.0.0.1",
                        "HTTPPort": 8080
                    }
                },
                "svc-dup-1": {
                    "UserDefinedName": "USB LAN",
                    "Proxies": { "HTTPEnable": 0 }
                },
                "svc-dup-2": {
                    "UserDefinedName": "USB LAN",
                    "Proxies": { "HTTPEnable": 1, "HTTPProxy": "127.0.0.1", "HTTPPort": 7890 }
                }
            }
        }"#;

        let parsed = parse_preferences_plist_json(json);
        assert!(parsed.contains_key("Wi-Fi"));
        assert!(!parsed.contains_key("Old VPN"));
        assert!(
            !parsed.contains_key("USB LAN"),
            "duplicate service names must fall back to full command set"
        );

        let wifi = &parsed["Wi-Fi"];
        assert!(wifi.http.enabled);
        assert_eq!(wifi.http.host, "127.0.0.1");
        assert_eq!(wifi.http.port, 17890);
        assert!(!wifi.https.enabled);
        assert!(wifi.socks.enabled);
        assert!(wifi.auto_config);
        assert_eq!(wifi.bypass_domains, vec!["127.0.0.1", "localhost"]);
    }

    #[test]
    fn plan_set_and_clear_commands_skip_matching_state_and_preserve_pac_first_order() {
        let full_set = MacSystemProxy::plan_set_commands(
            "Wi-Fi",
            "127.0.0.1",
            17890,
            DEFAULT_SYSTEM_PROXY_BYPASS,
            None,
        );
        assert_eq!(full_set.len(), 5);
        assert_eq!(full_set[0][0], "-setautoproxystate");

        // Already matching everything -> 0 commands.
        let ep = ProxyEndpoint {
            enabled: true,
            host: "127.0.0.1".into(),
            port: 17890,
        };
        let matching = ServiceProxySnapshot {
            http: ep.clone(),
            https: ep.clone(),
            socks: ep,
            auto_config: false,
            pac_url: String::new(),
            bypass_domains: DEFAULT_SYSTEM_PROXY_BYPASS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
        };
        assert!(
            MacSystemProxy::plan_set_commands(
                "Wi-Fi",
                "127.0.0.1",
                17890,
                DEFAULT_SYSTEM_PROXY_BYPASS,
                Some(&matching)
            )
            .is_empty()
        );

        // Typical toggle-on: PAC already off and bypass already matches -> only 3 protocol writes.
        let off_same_bypass = ServiceProxySnapshot {
            http: ProxyEndpoint {
                enabled: false,
                host: "127.0.0.1".into(),
                port: 17890,
            },
            https: ProxyEndpoint {
                enabled: false,
                host: "127.0.0.1".into(),
                port: 17890,
            },
            socks: ProxyEndpoint {
                enabled: false,
                host: "127.0.0.1".into(),
                port: 17890,
            },
            auto_config: false,
            pac_url: String::new(),
            bypass_domains: DEFAULT_SYSTEM_PROXY_BYPASS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
        };
        let set_cmds = MacSystemProxy::plan_set_commands(
            "Wi-Fi",
            "127.0.0.1",
            17890,
            DEFAULT_SYSTEM_PROXY_BYPASS,
            Some(&off_same_bypass),
        );
        assert_eq!(
            set_cmds.iter().map(|c| c[0].as_str()).collect::<Vec<_>>(),
            vec![
                "-setwebproxy",
                "-setsecurewebproxy",
                "-setsocksfirewallproxy"
            ]
        );
        assert!(
            MacSystemProxy::plan_clear_commands("Wi-Fi", &off_same_bypass, 17890).is_empty(),
            "already-off service must skip all clear commands"
        );

        // Partial PAC + mismatched HTTPS + mismatched bypass -> PAC off MUST remain first.
        let partial_pac = ServiceProxySnapshot {
            http: ProxyEndpoint {
                enabled: true,
                host: "127.0.0.1".into(),
                port: 17890,
            },
            https: ProxyEndpoint {
                enabled: false,
                host: "127.0.0.1".into(),
                port: 7890,
            },
            socks: ProxyEndpoint {
                enabled: true,
                host: "127.0.0.1".into(),
                port: 17890,
            },
            auto_config: true,
            pac_url: String::new(),
            bypass_domains: vec!["127.0.0.1".into()],
        };
        let pac_cmds = MacSystemProxy::plan_set_commands(
            "Wi-Fi",
            "127.0.0.1",
            17890,
            DEFAULT_SYSTEM_PROXY_BYPASS,
            Some(&partial_pac),
        );
        assert_eq!(
            pac_cmds.iter().map(|c| c[0].as_str()).collect::<Vec<_>>(),
            vec![
                "-setautoproxystate",
                "-setsecurewebproxy",
                "-setproxybypassdomains",
            ]
        );

        let clear_partial = MacSystemProxy::plan_clear_commands("Wi-Fi", &partial_pac, 17890);
        assert_eq!(
            clear_partial
                .iter()
                .map(|c| c[0].as_str())
                .collect::<Vec<_>>(),
            vec!["-setwebproxystate", "-setsocksfirewallproxystate"]
        );
    }

    #[test]
    fn clear_preserves_foreign_services_and_other_loopback_ports() {
        let mut snapshot = ServiceProxySnapshot {
            http: ProxyEndpoint {
                enabled: true,
                host: "corp.example".into(),
                port: 17890,
            },
            https: ProxyEndpoint {
                enabled: true,
                host: "127.0.0.1".into(),
                port: 8080,
            },
            ..Default::default()
        };
        assert!(MacSystemProxy::plan_clear_commands("Ethernet", &snapshot, 17890).is_empty());
        snapshot.socks = ProxyEndpoint {
            enabled: true,
            host: "localhost".into(),
            port: 17890,
        };
        assert_eq!(
            MacSystemProxy::plan_clear_commands("Wi-Fi", &snapshot, 17890),
            vec![vec!["-setsocksfirewallproxystate", "Wi-Fi", "off"]]
        );
    }

    #[test]
    fn execute_service_command_plans_runs_services_in_parallel_and_preserves_per_service_order() {
        use std::sync::Barrier;

        let barrier = Barrier::new(2);
        let log: Mutex<HashMap<String, Vec<String>>> = Mutex::new(HashMap::new());
        let plans = vec![
            vec![
                vec!["step1".into(), "Wi-Fi".into()],
                vec!["step2".into(), "Wi-Fi".into()],
            ],
            vec![],
            vec![
                vec!["step1".into(), "USB LAN".into()],
                vec!["step2".into(), "USB LAN".into()],
            ],
        ];

        execute_service_command_plans(plans, &|args| {
            // Synchronization barrier proves both non-empty services truly run concurrently;
            // sequential execution would deadlock here.
            if args[0] == "step1" {
                barrier.wait();
            }
            log.lock()
                .expect("lock log")
                .entry(args[1].clone())
                .or_default()
                .push(args[0].clone());
            Ok(())
        })
        .expect("parallel plans succeed");

        let recorded = log.lock().expect("lock log");
        assert_eq!(recorded["Wi-Fi"], vec!["step1", "step2"]);
        assert_eq!(recorded["USB LAN"], vec!["step1", "step2"]);

        // Persistent error still propagates after serial fallback retry.
        let err = execute_service_command_plans(
            vec![
                vec![vec!["ok".into(), "Wi-Fi".into()]],
                vec![vec!["fail".into(), "USB LAN".into()]],
            ],
            &|args| {
                if args[0] == "fail" {
                    Err(SystemProxyError::Command("simulated failure".into()))
                } else {
                    Ok(())
                }
            },
        )
        .expect_err("error must propagate");
        assert!(err.to_string().contains("simulated failure"));
    }

    #[test]
    fn execute_service_command_plans_retries_failed_service_serially_after_parallel_contention() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let in_flight = AtomicUsize::new(0);
        let usb_attempts = AtomicUsize::new(0);
        let barrier = std::sync::Barrier::new(2);
        let plans = vec![
            vec![
                vec!["step1".into(), "Wi-Fi".into()],
                vec!["step2".into(), "Wi-Fi".into()],
            ],
            vec![
                vec!["step1".into(), "USB LAN".into()],
                vec!["step2".into(), "USB LAN".into()],
            ],
        ];

        execute_service_command_plans(plans, &|args| {
            let active = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            let res = if args[1] == "USB LAN" && args[0] == "step1" {
                let attempt = usb_attempts.fetch_add(1, Ordering::SeqCst);
                if attempt == 0 {
                    barrier.wait();
                    Err(SystemProxyError::Command(
                        "Unable to commit changes to network database.".into(),
                    ))
                } else {
                    // Serial fallback must run with zero concurrent writers.
                    assert_eq!(
                        active, 1,
                        "serial fallback retry must not overlap with other workers"
                    );
                    Ok(())
                }
            } else {
                if args[1] == "Wi-Fi" && args[0] == "step1" {
                    barrier.wait();
                }
                Ok(())
            };
            in_flight.fetch_sub(1, Ordering::SeqCst);
            res
        })
        .expect("transient contention during parallel pass must recover in serial fallback");
        assert_eq!(usb_attempts.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn system_proxy_policy_isolates_headless_and_explicit_env_opt_out() {
        let headless_default = resolve_system_proxy_policy(true, None);
        assert!(matches!(
            headless_default,
            SystemProxyPolicy::DisabledForIsolation { .. }
        ));
        assert!(!headless_default.uses_host_os());
        assert!(!PolicySystemProxy::from_policy(&headless_default).uses_host_os());

        // Headless isolation cannot be accidentally disabled via MEOWOO_NO_SYSPROXY=0.
        assert!(matches!(
            resolve_system_proxy_policy(true, Some(OsStr::new("0"))),
            SystemProxyPolicy::DisabledForIsolation { .. }
        ));

        for enabled_val in ["1", "true", "TRUE", " 1 ", " True "] {
            let opt_out = resolve_system_proxy_policy(false, Some(OsStr::new(enabled_val)));
            assert!(
                matches!(opt_out, SystemProxyPolicy::DisabledForIsolation { .. }),
                "expected MEOWOO_NO_SYSPROXY={enabled_val:?} to isolate system proxy"
            );
            assert!(!opt_out.uses_host_os());
        }

        for disabled_val in [None, Some(""), Some("   "), Some("0"), Some("false")] {
            let prod = resolve_system_proxy_policy(false, disabled_val.map(OsStr::new));
            assert_eq!(
                prod,
                SystemProxyPolicy::Production,
                "expected MEOWOO_NO_SYSPROXY={disabled_val:?} to keep production backend"
            );
            assert!(prod.uses_host_os());
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let invalid_utf8 = OsStr::from_bytes(&[0xff]);
            assert_eq!(
                resolve_system_proxy_policy(false, Some(invalid_utf8)),
                SystemProxyPolicy::Production
            );
        }
        assert!(PolicySystemProxy::from_policy(&SystemProxyPolicy::Production).uses_host_os());
    }

    #[test]
    fn in_memory_and_isolated_policy_backend_track_state_without_loopback_probe() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind ephemeral loopback");
        let alive_port = listener.local_addr().expect("local addr").port();

        let mem = InMemorySystemProxy::new();
        assert!(
            !mem.is_loopback_endpoint_alive("127.0.0.1", alive_port),
            "InMemorySystemProxy must never probe real host loopback sockets"
        );

        // Even when seeded with an external loopback endpoint whose port is actively listening on
        // the host, InMemorySystemProxy never probes host sockets and treats it as non-blocking.
        let seeded_svc =
            SystemProxyService::new(InMemorySystemProxy::with_snapshot(OsProxySnapshot {
                http: ProxyEndpoint {
                    enabled: true,
                    host: "127.0.0.1".into(),
                    port: alive_port,
                },
                ..OsProxySnapshot::default()
            }));
        assert_eq!(
            seeded_svc.enable(17890).unwrap(),
            EnableSystemProxyOutcome::ReplacedStale {
                state: SystemProxyState::Ours { port: 17890 },
                stale_endpoint: format!("127.0.0.1:{alive_port}"),
            }
        );

        let policy = SystemProxyPolicy::DisabledForIsolation {
            reason: "unit test",
        };
        let driver = PolicySystemProxy::from_policy(&policy);
        assert!(!driver.uses_host_os());
        assert!(
            !driver.is_loopback_endpoint_alive("127.0.0.1", alive_port),
            "PolicySystemProxy::Isolated must forward is_loopback_endpoint_alive without probing"
        );

        let svc = SystemProxyService::new(driver);
        assert_eq!(svc.inspect(17890).unwrap(), SystemProxyState::Off);
        assert_eq!(
            svc.enable(17890).unwrap(),
            EnableSystemProxyOutcome::Enabled(SystemProxyState::Ours { port: 17890 })
        );
        assert_eq!(
            svc.inspect(17890).unwrap(),
            SystemProxyState::Ours { port: 17890 }
        );
        assert_eq!(
            svc.follow_port(17890, 17891).unwrap(),
            SystemProxyState::Ours { port: 17891 }
        );
        assert_eq!(svc.disable_if_ours(17891).unwrap(), SystemProxyState::Off);
        assert_eq!(svc.inspect(17891).unwrap(), SystemProxyState::Off);
        drop(listener);
    }

    #[test]
    fn parse_scutil_proxy_ignores_nested_scoped_dictionaries() {
        let scoped_when_global_off = r#"
<dictionary> {
  ExceptionsList : <array> {
    0 : 127.0.0.1
  }
  HTTPEnable : 0
  ProxyAutoConfigEnable : 0
  Scoped : <dictionary> {
    utun4 : <dictionary> {
      HTTPEnable : 1
      HTTPProxy : 10.0.0.9
      HTTPPort : 9999
      ProxyAutoConfigEnable : 1
    }
  }
  __SCOPED__ : {
    en0 : {
      HTTPSEnable : 1
      HTTPSProxy : 127.0.0.1
      HTTPSPort : 8888
      SOCKSEnable : 1
      SOCKSProxy : 127.0.0.1
      SOCKSPort : 8888
    }
  }
}
"#;
        let snap_off = parse_scutil_proxy(scoped_when_global_off);
        assert_eq!(snap_off.classify(17890), SystemProxyState::Off);
        assert!(!snap_off.http.enabled);
        assert!(!snap_off.https.enabled);
        assert!(!snap_off.socks.enabled);
        assert!(!snap_off.auto_config);

        let scoped_when_global_ours = r#"
<dictionary> {
  HTTPEnable : 1
  HTTPProxy : 127.0.0.1
  HTTPPort : 17890
  Scoped : <dictionary> {
    en1 : <dictionary> {
      HTTPEnable : 1
      HTTPProxy : 192.168.1.5
      HTTPPort : 3128
    }
  }
  HTTPSEnable : 1
  HTTPSProxy : 127.0.0.1
  HTTPSPort : 17890
}
"#;
        let snap_ours = parse_scutil_proxy(scoped_when_global_ours);
        assert_eq!(
            snap_ours.classify(17890),
            SystemProxyState::Ours { port: 17890 }
        );
        assert_eq!(snap_ours.http.host, "127.0.0.1");
        assert_eq!(snap_ours.http.port, 17890);
        assert_eq!(snap_ours.https.port, 17890);
    }

    #[test]
    fn parse_preferences_plist_json_filters_services_by_current_set_across_locations() {
        let json = r#"{
            "CurrentSet": "/Sets/SET-AUTOMATIC",
            "Sets": {
                "SET-AUTOMATIC": {
                    "Network": {
                        "Service": {
                            "SVC-WIFI-AUTO": { "__LINK__": "/NetworkServices/SVC-WIFI-AUTO" },
                            "SVC-LAN-AUTO": { "__LINK__": "/NetworkServices/SVC-LAN-AUTO" }
                        }
                    }
                },
                "SET-OFFICE": {
                    "Network": {
                        "Service": {
                            "SVC-WIFI-OFFICE": { "__LINK__": "/NetworkServices/SVC-WIFI-OFFICE" }
                        }
                    }
                }
            },
            "NetworkServices": {
                "SVC-WIFI-AUTO": {
                    "UserDefinedName": "Wi-Fi",
                    "Proxies": {
                        "HTTPEnable": 1,
                        "HTTPProxy": "127.0.0.1",
                        "HTTPPort": 17890
                    }
                },
                "SVC-LAN-AUTO": {
                    "UserDefinedName": "USB LAN",
                    "Proxies": {
                        "HTTPEnable": 0
                    }
                },
                "SVC-WIFI-OFFICE": {
                    "UserDefinedName": "Wi-Fi",
                    "Proxies": {
                        "HTTPEnable": 1,
                        "HTTPProxy": "corp.office.local",
                        "HTTPPort": 8080
                    }
                }
            }
        }"#;

        let parsed = parse_preferences_plist_json(json);
        assert_eq!(parsed.len(), 2);
        assert!(parsed.contains_key("Wi-Fi"));
        assert!(parsed.contains_key("USB LAN"));
        assert_eq!(parsed["Wi-Fi"].http.host, "127.0.0.1");
        assert_eq!(parsed["Wi-Fi"].http.port, 17890);

        let same_set_dup = r#"{
            "CurrentSet": "/Sets/SET-1",
            "Sets": {
                "SET-1": {
                    "Network": {
                        "Service": {
                            "A": { "__LINK__": "/NetworkServices/A" },
                            "B": { "__LINK__": "/NetworkServices/B" }
                        }
                    }
                }
            },
            "NetworkServices": {
                "A": { "UserDefinedName": "Wi-Fi", "Proxies": { "HTTPEnable": 0 } },
                "B": { "UserDefinedName": "Wi-Fi", "Proxies": { "HTTPEnable": 1, "HTTPProxy": "127.0.0.1", "HTTPPort": 7890 } }
            }
        }"#;
        assert!(!parse_preferences_plist_json(same_set_dup).contains_key("Wi-Fi"));
    }

    #[test]
    fn change_services_after_restart_clears_and_follows_secondary_nic_without_touching_foreign_primary()
     {
        let backend = MacSystemProxy::default();
        let foreign_ep = ProxyEndpoint {
            enabled: true,
            host: "127.0.0.1".into(),
            port: 7897,
        };
        let our_ep = ProxyEndpoint {
            enabled: true,
            host: "127.0.0.1".into(),
            port: 17890,
        };
        let make_snapshots = || {
            HashMap::from([
                (
                    "Wi-Fi".to_string(),
                    ServiceProxySnapshot {
                        http: foreign_ep.clone(),
                        https: foreign_ep.clone(),
                        socks: foreign_ep.clone(),
                        ..Default::default()
                    },
                ),
                (
                    "USB LAN".to_string(),
                    ServiceProxySnapshot {
                        http: our_ep.clone(),
                        https: our_ep.clone(),
                        socks: our_ep.clone(),
                        ..Default::default()
                    },
                ),
            ])
        };

        let clear_cmds: Mutex<Vec<Vec<String>>> = Mutex::new(Vec::new());
        backend
            .change_services_with(
                ServiceChangePlan {
                    services: vec!["Wi-Fi".into(), "USB LAN".into()],
                    snapshots: make_snapshots(),
                    old_port: 17890,
                    new_port: None,
                    new_bypass: None,
                    rollback_bypass: None,
                    rollback: None,
                    restore_partial_write: false,
                },
                &|_| None,
                &|args| {
                    clear_cmds.lock().unwrap().push(args.to_vec());
                    Ok(())
                },
                &|_, _| Ok(()),
            )
            .unwrap();
        let recorded = clear_cmds.lock().unwrap().clone();
        assert_eq!(
            recorded,
            vec![
                vec!["-setwebproxystate", "USB LAN", "off"],
                vec!["-setsecurewebproxystate", "USB LAN", "off"],
                vec!["-setsocksfirewallproxystate", "USB LAN", "off"],
            ]
        );

        let follow_cmds: Mutex<Vec<Vec<String>>> = Mutex::new(Vec::new());
        backend
            .change_services_with(
                ServiceChangePlan {
                    services: vec!["Wi-Fi".into(), "USB LAN".into()],
                    snapshots: make_snapshots(),
                    old_port: 17890,
                    new_port: Some(18890),
                    new_bypass: None,
                    rollback_bypass: None,
                    rollback: None,
                    restore_partial_write: false,
                },
                &|_| None,
                &|args| {
                    follow_cmds.lock().unwrap().push(args.to_vec());
                    Ok(())
                },
                &|_, _| Ok(()),
            )
            .unwrap();
        let recorded_follow = follow_cmds.lock().unwrap().clone();
        assert_eq!(
            recorded_follow,
            vec![
                vec!["-setwebproxy", "USB LAN", "127.0.0.1", "18890"],
                vec!["-setsecurewebproxy", "USB LAN", "127.0.0.1", "18890"],
                vec!["-setsocksfirewallproxy", "USB LAN", "127.0.0.1", "18890"],
            ]
        );
    }

    #[test]
    fn change_services_falls_back_per_service_when_plist_snapshots_are_empty_and_preserves_foreign_protocols()
     {
        let backend = MacSystemProxy::default();
        let foreign_corp = ProxyEndpoint {
            enabled: true,
            host: "corp.example".into(),
            port: 8080,
        };
        let ours = ProxyEndpoint {
            enabled: true,
            host: "127.0.0.1".into(),
            port: 17890,
        };
        let cmds: Mutex<Vec<Vec<String>>> = Mutex::new(Vec::new());
        backend
            .change_services_with(
                ServiceChangePlan {
                    services: vec!["Wi-Fi".into(), "Ethernet".into()],
                    snapshots: HashMap::new(),
                    old_port: 17890,
                    new_port: None,
                    new_bypass: None,
                    rollback_bypass: None,
                    rollback: None,
                    restore_partial_write: false,
                },
                &|svc| match svc {
                    "Wi-Fi" => Some(ServiceProxySnapshot {
                        http: ours.clone(),
                        https: foreign_corp.clone(),
                        socks: ours.clone(),
                        ..Default::default()
                    }),
                    "Ethernet" => Some(ServiceProxySnapshot {
                        http: foreign_corp.clone(),
                        https: foreign_corp.clone(),
                        socks: foreign_corp.clone(),
                        ..Default::default()
                    }),
                    _ => None,
                },
                &|args| {
                    cmds.lock().unwrap().push(args.to_vec());
                    Ok(())
                },
                &|_, _| Ok(()),
            )
            .unwrap();
        let recorded = cmds.lock().unwrap().clone();
        assert_eq!(
            recorded,
            vec![
                vec!["-setwebproxystate", "Wi-Fi", "off"],
                vec!["-setsocksfirewallproxystate", "Wi-Fi", "off"],
            ]
        );
    }

    #[test]
    fn custom_and_empty_bypass_hot_update_preserves_originals_and_emits_empty_sentinel() {
        // 1. Empty bypass must pass `"Empty"` to macOS `networksetup -setproxybypassdomains`.
        let empty_set = MacSystemProxy::build_set_commands("Wi-Fi", "127.0.0.1", 17890, &[]);
        assert_eq!(
            empty_set[4],
            vec!["-setproxybypassdomains", "Wi-Fi", "Empty"]
        );

        let cur_non_empty = ServiceProxySnapshot {
            http: ProxyEndpoint {
                enabled: true,
                host: "127.0.0.1".into(),
                port: 17890,
            },
            https: ProxyEndpoint {
                enabled: true,
                host: "127.0.0.1".into(),
                port: 17890,
            },
            socks: ProxyEndpoint {
                enabled: true,
                host: "127.0.0.1".into(),
                port: 17890,
            },
            auto_config: false,
            pac_url: String::new(),
            bypass_domains: vec!["127.0.0.1".into()],
        };
        assert_eq!(
            MacSystemProxy::plan_set_commands(
                "Wi-Fi",
                "127.0.0.1",
                17890,
                &[],
                Some(&cur_non_empty)
            ),
            vec![vec!["-setproxybypassdomains", "Wi-Fi", "Empty"]]
        );

        // 2. Take over from corporate original -> hot-edit to custom -> hot-edit to empty ->
        //    disable must still restore the original corporate bypass list.
        let backend = MacSystemProxy::default();
        let corporate = ServiceProxySnapshot {
            http: ProxyEndpoint {
                enabled: true,
                host: "corp.example".into(),
                port: 8080,
            },
            bypass_domains: vec!["corp.internal".into(), "*.corp.example".into()],
            ..Default::default()
        };
        backend
            .apply_services(
                vec![("Wi-Fi".into(), corporate.clone())],
                "127.0.0.1",
                17890,
                &["127.0.0.1", "localhost"],
                true,
                &|_| Ok(()),
            )
            .unwrap();

        let our_ep = ProxyEndpoint {
            enabled: true,
            host: "127.0.0.1".into(),
            port: 17890,
        };
        let mut live_wifi = ServiceProxySnapshot {
            http: our_ep.clone(),
            https: our_ep.clone(),
            socks: our_ep,
            bypass_domains: vec!["127.0.0.1".into(), "localhost".into()],
            ..Default::default()
        };

        // Hot-update bypass to a new custom list (no proxy endpoint commands should be emitted).
        let hot_cmds: Mutex<Vec<Vec<String>>> = Mutex::new(Vec::new());
        backend
            .change_services_with(
                ServiceChangePlan {
                    services: vec!["Wi-Fi".into()],
                    snapshots: HashMap::from([("Wi-Fi".into(), live_wifi.clone())]),
                    old_port: 17890,
                    new_port: Some(17890),
                    new_bypass: Some(&["127.0.0.1", "api.dev.test"]),
                    rollback_bypass: None,
                    rollback: None,
                    restore_partial_write: false,
                },
                &|_| None,
                &|args| {
                    hot_cmds.lock().unwrap().push(args.to_vec());
                    Ok(())
                },
                &|_, _| panic!("bypass-only update must not invoke port-follow teardown rollback"),
            )
            .unwrap();
        assert_eq!(
            hot_cmds.lock().unwrap().clone(),
            vec![vec![
                "-setproxybypassdomains",
                "Wi-Fi",
                "127.0.0.1",
                "api.dev.test"
            ]]
        );
        live_wifi.bypass_domains = vec!["127.0.0.1".into(), "api.dev.test".into()];

        // Hot-update bypass to empty -> emits `"Empty"`, originals still preserved.
        let empty_cmds: Mutex<Vec<Vec<String>>> = Mutex::new(Vec::new());
        backend
            .change_services_with(
                ServiceChangePlan {
                    services: vec!["Wi-Fi".into()],
                    snapshots: HashMap::from([("Wi-Fi".into(), live_wifi.clone())]),
                    old_port: 17890,
                    new_port: Some(17890),
                    new_bypass: Some(&[]),
                    rollback_bypass: None,
                    rollback: None,
                    restore_partial_write: false,
                },
                &|_| None,
                &|args| {
                    empty_cmds.lock().unwrap().push(args.to_vec());
                    Ok(())
                },
                &|_, _| panic!("unexpected rollback"),
            )
            .unwrap();
        assert_eq!(
            empty_cmds.lock().unwrap().clone(),
            vec![vec!["-setproxybypassdomains", "Wi-Fi", "Empty"]]
        );
        live_wifi.bypass_domains.clear();

        // Repeated apply_services with a different bypass still keeps original corporate snapshot.
        backend
            .apply_services(
                vec![("Wi-Fi".into(), live_wifi.clone())],
                "127.0.0.1",
                17890,
                &["only.dev.test"],
                true,
                &|_| Ok(()),
            )
            .unwrap();
        assert_eq!(
            backend.tracking.lock().unwrap().originals.get("Wi-Fi"),
            Some(&corporate)
        );
        live_wifi.bypass_domains = vec!["only.dev.test".into()];

        // Turning off system proxy restores original corporate proxy & bypass list.
        let clear_cmds: Mutex<Vec<Vec<String>>> = Mutex::new(Vec::new());
        backend
            .change_services_with(
                ServiceChangePlan {
                    services: vec!["Wi-Fi".into()],
                    snapshots: HashMap::from([("Wi-Fi".into(), live_wifi)]),
                    old_port: 17890,
                    new_port: None,
                    new_bypass: None,
                    rollback_bypass: None,
                    rollback: None,
                    restore_partial_write: false,
                },
                &|_| None,
                &|args| {
                    clear_cmds.lock().unwrap().push(args.to_vec());
                    Ok(())
                },
                &|_, _| Ok(()),
            )
            .unwrap();
        assert_eq!(
            clear_cmds.lock().unwrap().clone(),
            vec![
                vec!["-setwebproxy", "Wi-Fi", "corp.example", "8080"],
                vec!["-setsecurewebproxystate", "Wi-Fi", "off"],
                vec!["-setsocksfirewallproxystate", "Wi-Fi", "off"],
                vec![
                    "-setproxybypassdomains",
                    "Wi-Fi",
                    "corp.internal",
                    "*.corp.example"
                ],
            ]
        );
    }

    #[test]
    fn in_memory_system_proxy_records_custom_and_hot_updated_bypass_and_ignores_foreign() {
        let svc = SystemProxyService::new(InMemorySystemProxy::new());
        assert!(svc.backend().bypass_domains().is_empty());

        svc.enable_with_bypass(17890, &["127.0.0.1", "api.dev.test"])
            .unwrap();
        assert_eq!(
            svc.backend().bypass_domains(),
            vec!["127.0.0.1", "api.dev.test"]
        );

        svc.update_bypass_if_ours(17890, &["corp.local", "db.dev.test"])
            .unwrap();
        assert_eq!(
            svc.backend().bypass_domains(),
            vec!["corp.local", "db.dev.test"]
        );

        svc.update_bypass_if_ours(17890, &[]).unwrap();
        assert!(svc.backend().bypass_domains().is_empty());

        svc.update_bypass_if_ours(17890, &["restore.test"]).unwrap();
        assert_eq!(svc.backend().bypass_domains(), vec!["restore.test"]);

        svc.disable_if_ours(17890).unwrap();
        assert!(svc.backend().bypass_domains().is_empty());

        // Foreign proxy must remain completely untouched by update_bypass_if_ours.
        let foreign =
            SystemProxyService::new(InMemorySystemProxy::with_snapshot(OsProxySnapshot {
                http: ProxyEndpoint {
                    enabled: true,
                    host: "10.0.0.5".into(),
                    port: 8080,
                },
                ..OsProxySnapshot::default()
            }));
        assert_eq!(
            foreign
                .update_bypass_if_ours(17890, &["should.not.apply"])
                .unwrap(),
            SystemProxyState::OtherApp {
                endpoint: "10.0.0.5:8080".into()
            }
        );
        assert!(foreign.backend().bypass_domains().is_empty());
    }

    #[test]
    fn partial_failure_rollback_restores_original_bypass_for_follow_port_and_second_takeover() {
        let ours_endpoint = |port: u16| ProxyEndpoint {
            enabled: true,
            host: "127.0.0.1".into(),
            port,
        };

        // Case 1: follow_port_with_bypass succeeds on Wi-Fi (new_bypass) and fails on USB LAN
        // (still old_bypass). Rollback must restore pre-takeover originals on BOTH services.
        let backend = MacSystemProxy::default();
        let wifi_orig = ServiceProxySnapshot {
            bypass_domains: vec!["corp.orig".into()],
            ..Default::default()
        };
        let usb_orig = ServiceProxySnapshot {
            bypass_domains: vec!["usb.orig".into()],
            ..Default::default()
        };
        backend
            .apply_services(
                vec![
                    ("Wi-Fi".into(), wifi_orig.clone()),
                    ("USB LAN".into(), usb_orig),
                ],
                "127.0.0.1",
                17890,
                &["127.0.0.1", "old.test"],
                false,
                &|_| Ok(()),
            )
            .unwrap();

        let live_before_move = HashMap::from([
            (
                "Wi-Fi".into(),
                ServiceProxySnapshot {
                    http: ours_endpoint(17890),
                    https: ours_endpoint(17890),
                    socks: ours_endpoint(17890),
                    bypass_domains: vec!["127.0.0.1".into(), "old.test".into()],
                    ..Default::default()
                },
            ),
            (
                "USB LAN".into(),
                ServiceProxySnapshot {
                    http: ours_endpoint(17890),
                    https: ours_endpoint(17890),
                    socks: ours_endpoint(17890),
                    bypass_domains: vec!["127.0.0.1".into(), "old.test".into()],
                    ..Default::default()
                },
            ),
        ]);
        let rollback_cmds: Mutex<Vec<Vec<String>>> = Mutex::new(Vec::new());
        let new_bypass = ["127.0.0.1", "new.test"];
        let err = backend
            .change_services_with(
                ServiceChangePlan {
                    services: vec!["Wi-Fi".into(), "USB LAN".into()],
                    snapshots: live_before_move,
                    old_port: 17890,
                    new_port: Some(17891),
                    new_bypass: Some(&new_bypass),
                    rollback_bypass: None,
                    rollback: None,
                    restore_partial_write: false,
                },
                &|_| None,
                &|args| {
                    if args.get(1).map(String::as_str) == Some("USB LAN") {
                        Err(SystemProxyError::Command("USB LAN write failed".into()))
                    } else {
                        Ok(())
                    }
                },
                &|port, before| {
                    // Wi-Fi already moved to 17891 + new.test; USB LAN stayed on 17890 + old.test.
                    let after_partial = HashMap::from([
                        (
                            "Wi-Fi".into(),
                            ServiceProxySnapshot {
                                http: ours_endpoint(port),
                                https: ours_endpoint(port),
                                socks: ours_endpoint(port),
                                bypass_domains: vec!["127.0.0.1".into(), "new.test".into()],
                                ..Default::default()
                            },
                        ),
                        (
                            "USB LAN".into(),
                            ServiceProxySnapshot {
                                http: ours_endpoint(17890),
                                https: ours_endpoint(17890),
                                socks: ours_endpoint(17890),
                                bypass_domains: vec!["127.0.0.1".into(), "old.test".into()],
                                ..Default::default()
                            },
                        ),
                    ]);
                    backend.change_services_with(
                        ServiceChangePlan {
                            services: vec!["Wi-Fi".into(), "USB LAN".into()],
                            snapshots: after_partial,
                            old_port: 17890,
                            new_port: None,
                            new_bypass: None,
                            rollback_bypass: Some(&new_bypass),
                            rollback: Some((port, before)),
                            restore_partial_write: false,
                        },
                        &|_| None,
                        &|args| {
                            rollback_cmds.lock().unwrap().push(args.to_vec());
                            Ok(())
                        },
                        &|_, _| Ok(()),
                    )
                },
            )
            .unwrap_err();
        assert!(err.to_string().contains("USB LAN write failed"));
        let recorded = rollback_cmds.lock().unwrap().clone();
        assert!(
            recorded.contains(&vec![
                "-setproxybypassdomains".into(),
                "Wi-Fi".into(),
                "corp.orig".into(),
            ]),
            "Wi-Fi original bypass must be restored after follow_port_with_bypass rollback: {recorded:?}"
        );
        assert!(
            recorded.contains(&vec![
                "-setproxybypassdomains".into(),
                "USB LAN".into(),
                "usb.orig".into(),
            ]),
            "USB LAN original bypass must be restored after follow_port_with_bypass rollback: {recorded:?}"
        );

        // Case 2: second force take_over with v2 fails before updating Wi-Fi bypass (OS still v1).
        // `applied_bypass` stays at v1 until execute succeeds, so rollback restores `corp.orig`.
        let backend2 = MacSystemProxy::default();
        backend2
            .apply_services(
                vec![("Wi-Fi".into(), wifi_orig)],
                "127.0.0.1",
                17890,
                &["127.0.0.1", "v1.test"],
                false,
                &|_| Ok(()),
            )
            .unwrap();
        let wifi_at_v1 = ServiceProxySnapshot {
            http: ours_endpoint(17890),
            https: ours_endpoint(17890),
            socks: ours_endpoint(17890),
            bypass_domains: vec!["127.0.0.1".into(), "v1.test".into()],
            ..Default::default()
        };
        let v2 = ["127.0.0.1", "v2.test"];
        assert!(
            backend2
                .apply_services(
                    vec![("Wi-Fi".into(), wifi_at_v1.clone())],
                    "127.0.0.1",
                    17890,
                    &v2,
                    true,
                    &|args| {
                        if args.first().map(String::as_str) == Some("-setproxybypassdomains") {
                            Err(SystemProxyError::Command("bypass write failed".into()))
                        } else {
                            Ok(())
                        }
                    },
                )
                .is_err()
        );
        let takeover_rb_cmds: Mutex<Vec<Vec<String>>> = Mutex::new(Vec::new());
        backend2
            .change_services_with(
                ServiceChangePlan {
                    services: vec!["Wi-Fi".into()],
                    snapshots: HashMap::from([("Wi-Fi".into(), wifi_at_v1)]),
                    old_port: 17890,
                    new_port: None,
                    new_bypass: None,
                    rollback_bypass: Some(&v2),
                    rollback: None,
                    restore_partial_write: true,
                },
                &|_| None,
                &|args| {
                    takeover_rb_cmds.lock().unwrap().push(args.to_vec());
                    Ok(())
                },
                &|_, _| Ok(()),
            )
            .unwrap();
        let recorded2 = takeover_rb_cmds.lock().unwrap().clone();
        assert!(
            recorded2.contains(&vec![
                "-setproxybypassdomains".into(),
                "Wi-Fi".into(),
                "corp.orig".into(),
            ]),
            "second takeover failure rollback must restore corp.orig when OS stayed at v1: {recorded2:?}"
        );
    }
}
