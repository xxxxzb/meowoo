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
use std::time::{Duration, Instant};

use meowoo_model::{PAC_AUTO_CONFIG_ENDPOINT, SystemProxyConflictKind, SystemProxyState};
use serde_json::Value;
use thiserror::Error;
use tracing::debug;

/// Short timeout for probing whether a local loopback proxy port still has an active listener.
const LOOPBACK_PROBE_TIMEOUT: Duration = Duration::from_millis(120);

const BYPASS_DOMAINS: &[&str] = &[
    "127.0.0.1",
    "localhost",
    "*.local",
    "10.0.0.0/8",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "100.64.0.0/10",
    "198.18.0.0/15",
    "::1",
];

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
#[must_use]
pub fn parse_scutil_proxy(output: &str) -> OsProxySnapshot {
    let mut kv: HashMap<&str, &str> = HashMap::new();
    for line in output.lines() {
        if let Some((k, v)) = line.split_once(" : ") {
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

    pub fn inspect(&self, our_port: u16) -> Result<SystemProxyState, SystemProxyError> {
        Ok(self.backend.current()?.classify(our_port))
    }

    /// Enables Meowoo's system proxy, automatically replacing dead local loopback leftovers and
    /// reporting a structured conflict when an active local proxy, remote proxy, or PAC is configured.
    pub fn enable(&self, our_port: u16) -> Result<EnableSystemProxyOutcome, SystemProxyError> {
        let snapshot = self.backend.current()?;
        self.enable_from_snapshot(&snapshot, our_port)
    }

    /// Toggles Meowoo's system proxy in a single snapshot read: disables if ours, otherwise enables
    /// via [`Self::enable`].
    pub fn toggle(&self, our_port: u16) -> Result<ToggleSystemProxyOutcome, SystemProxyError> {
        let snapshot = self.backend.current()?;
        if snapshot.classify(our_port).is_ours() {
            self.backend.clear(our_port)?;
            return Ok(ToggleSystemProxyOutcome::Disabled(SystemProxyState::Off));
        }
        match self.enable_from_snapshot(&snapshot, our_port)? {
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
    /// to point at Meowoo's `127.0.0.1:<our_port>` after explicit user confirmation.
    pub fn force_takeover(&self, our_port: u16) -> Result<SystemProxyState, SystemProxyError> {
        self.backend.set("127.0.0.1", our_port, BYPASS_DOMAINS)?;
        Ok(SystemProxyState::Ours { port: our_port })
    }

    /// Disables the system proxy ONLY if it currently points at `our_port`.
    pub fn disable_if_ours(&self, our_port: u16) -> Result<SystemProxyState, SystemProxyError> {
        let state = self.inspect(our_port)?;
        if state.is_ours() {
            self.backend.clear(our_port)?;
            Ok(SystemProxyState::Off)
        } else {
            Ok(state)
        }
    }

    /// Updates the system proxy port ONLY if it currently points at `old_port`.
    pub fn follow_port(
        &self,
        old_port: u16,
        new_port: u16,
    ) -> Result<SystemProxyState, SystemProxyError> {
        if self.inspect(old_port)?.is_ours() {
            self.backend.set("127.0.0.1", new_port, BYPASS_DOMAINS)?;
            Ok(SystemProxyState::Ours { port: new_port })
        } else {
            self.inspect(new_port)
        }
    }

    fn enable_from_snapshot(
        &self,
        snapshot: &OsProxySnapshot,
        our_port: u16,
    ) -> Result<EnableSystemProxyOutcome, SystemProxyError> {
        match snapshot.classify(our_port) {
            SystemProxyState::Off | SystemProxyState::Ours { .. } => {
                self.backend.set("127.0.0.1", our_port, BYPASS_DOMAINS)?;
                Ok(EnableSystemProxyOutcome::Enabled(SystemProxyState::Ours {
                    port: our_port,
                }))
            }
            SystemProxyState::OtherApp { endpoint } => {
                if let Some((conflict_ep, kind)) = self.find_blocking_conflict(snapshot, our_port) {
                    return Ok(EnableSystemProxyOutcome::Conflict {
                        endpoint: conflict_ep,
                        kind,
                    });
                }
                self.backend.set("127.0.0.1", our_port, BYPASS_DOMAINS)?;
                Ok(EnableSystemProxyOutcome::ReplacedStale {
                    state: SystemProxyState::Ours { port: our_port },
                    stale_endpoint: endpoint,
                })
            }
        }
    }

    fn find_blocking_conflict(
        &self,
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
            if ep.port != 0 && self.backend.is_loopback_endpoint_alive(&ep.host, ep.port) {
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

fn parse_preferences_plist_json(json_str: &str) -> HashMap<String, ServiceProxySnapshot> {
    let Ok(Value::Object(root)) = serde_json::from_str::<Value>(json_str) else {
        return HashMap::new();
    };
    let Some(Value::Object(services)) = root.get("NetworkServices") else {
        return HashMap::new();
    };

    let mut out = HashMap::new();
    let mut duplicates = HashSet::new();
    for entry in services.values() {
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

#[derive(Default, Debug)]
pub(crate) struct MacSystemProxy;

impl MacSystemProxy {
    fn enabled_network_services() -> Result<Vec<String>, SystemProxyError> {
        let out = Command::new("networksetup")
            .arg("-listallnetworkservices")
            .output()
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
        let out = match Command::new("plutil")
            .args(["-convert", "json", "-o", "-", SYSTEM_PREFERENCES_PLIST_PATH])
            .output()
        {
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
        let out = Command::new("networksetup")
            .args(args)
            .output()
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
        let mut bypass_args = vec!["-setproxybypassdomains".to_string(), svc.to_string()];
        bypass_args.extend(bypass.iter().map(|d| (*d).to_string()));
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
            let mut bypass_args = vec!["-setproxybypassdomains".to_string(), svc.to_string()];
            bypass_args.extend(bypass.iter().map(|d| (*d).to_string()));
            cmds.push(bypass_args);
        }
        cmds
    }

    fn read_service_endpoints(svc: &str) -> Option<ServiceProxySnapshot> {
        let read = |flag: &str| {
            let out = Command::new("networksetup")
                .args([flag, svc])
                .output()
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
                "No" => Some(ProxyEndpoint::default()),
                "Yes" => Some(ProxyEndpoint {
                    enabled: true,
                    host: field("Server:")?.to_owned(),
                    port: field("Port:")?.parse().ok()?,
                }),
                _ => None,
            }
        };
        Some(ServiceProxySnapshot {
            http: read("-getwebproxy")?,
            https: read("-getsecurewebproxy")?,
            socks: read("-getsocksfirewallproxy")?,
            ..Default::default()
        })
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
        let out = Command::new("scutil")
            .arg("--proxy")
            .output()
            .map_err(|e| SystemProxyError::Command(e.to_string()))?;
        if !out.status.success() {
            return Err(SystemProxyError::Command(
                String::from_utf8_lossy(&out.stderr).trim().to_string(),
            ));
        }
        Ok(parse_scutil_proxy(&String::from_utf8_lossy(&out.stdout)))
    }

    fn set(&self, host: &str, port: u16, bypass: &[&str]) -> Result<(), SystemProxyError> {
        if !cfg!(target_os = "macos") {
            return Ok(());
        }
        let started = Instant::now();
        let (services, snapshots) = Self::load_services_and_snapshots()?;
        let plans: Vec<Vec<Vec<String>>> = services
            .iter()
            .map(|svc| Self::plan_set_commands(svc, host, port, bypass, snapshots.get(svc)))
            .collect();
        let total_cmds: usize = plans.iter().map(Vec::len).sum();
        let res = execute_service_command_plans(plans, &Self::run_networksetup);
        debug!(
            services = services.len(),
            commands = total_cmds,
            elapsed_ms = started.elapsed().as_millis(),
            ok = res.is_ok(),
            "MacSystemProxy::set completed"
        );
        res
    }

    fn clear(&self, our_port: u16) -> Result<(), SystemProxyError> {
        if !cfg!(target_os = "macos") {
            return Ok(());
        }
        let started = Instant::now();
        let (services, snapshots) = Self::load_services_and_snapshots()?;
        let plans: Vec<Vec<Vec<String>>> = services
            .iter()
            .filter_map(|svc| {
                let snapshot = snapshots
                    .get(svc)
                    .cloned()
                    .or_else(|| Self::read_service_endpoints(svc))?;
                Some(Self::plan_clear_commands(svc, &snapshot, our_port))
            })
            .collect();
        let incomplete = plans.len() != services.len();
        let total_cmds: usize = plans.iter().map(Vec::len).sum();
        if total_cmds == 0 {
            return Err(SystemProxyError::Command(
                "无法确认网络服务的代理归属，已跳过清理".into(),
            ));
        }
        let res = execute_service_command_plans(plans, &Self::run_networksetup);
        debug!(
            services = services.len(),
            commands = total_cmds,
            elapsed_ms = started.elapsed().as_millis(),
            ok = res.is_ok(),
            "MacSystemProxy::clear completed"
        );
        res?;
        if incomplete {
            return Err(SystemProxyError::Command(
                "部分网络服务的代理归属未知，已跳过这些服务".into(),
            ));
        }
        Ok(())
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

/// Side-effect-free in-memory [`SystemProxyBackend`] for isolated verification and tests.
///
/// Tracks proxy state in process memory so startup inspection, periodic polling, UI toggles,
/// port changes, and shutdown cleanup stay internally consistent without invoking macOS
/// `scutil`, `networksetup`, or `plutil` or probing host loopback sockets.
#[derive(Default, Debug)]
pub struct InMemorySystemProxy {
    snapshot: Mutex<OsProxySnapshot>,
}

impl InMemorySystemProxy {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_snapshot(snapshot: OsProxySnapshot) -> Self {
        Self {
            snapshot: Mutex::new(snapshot),
        }
    }
}

impl SystemProxyBackend for InMemorySystemProxy {
    fn current(&self) -> Result<OsProxySnapshot, SystemProxyError> {
        Ok(self
            .snapshot
            .lock()
            .map_err(|_| SystemProxyError::Command("in-memory sysproxy lock poisoned".into()))?
            .clone())
    }

    fn set(&self, host: &str, port: u16, _bypass: &[&str]) -> Result<(), SystemProxyError> {
        let ep = ProxyEndpoint {
            enabled: true,
            host: host.to_string(),
            port,
        };
        *self
            .snapshot
            .lock()
            .map_err(|_| SystemProxyError::Command("in-memory sysproxy lock poisoned".into()))? =
            OsProxySnapshot {
                http: ep.clone(),
                https: ep.clone(),
                socks: ep,
                auto_config: false,
            };
        Ok(())
    }

    fn clear(&self, our_port: u16) -> Result<(), SystemProxyError> {
        let mut snapshot = self
            .snapshot
            .lock()
            .map_err(|_| SystemProxyError::Command("in-memory sysproxy lock poisoned".into()))?;
        if snapshot.classify(our_port).is_ours() {
            *snapshot = OsProxySnapshot::default();
        }
        Ok(())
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
            SystemProxyPolicy::Production => Self(PolicySystemProxyInner::Mac(MacSystemProxy)),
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
        let cmds = MacSystemProxy::build_set_commands("Wi-Fi", "127.0.0.1", 17890, BYPASS_DOMAINS);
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
        let full_set =
            MacSystemProxy::plan_set_commands("Wi-Fi", "127.0.0.1", 17890, BYPASS_DOMAINS, None);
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
            bypass_domains: BYPASS_DOMAINS.iter().map(|s| (*s).to_string()).collect(),
        };
        assert!(
            MacSystemProxy::plan_set_commands(
                "Wi-Fi",
                "127.0.0.1",
                17890,
                BYPASS_DOMAINS,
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
            bypass_domains: BYPASS_DOMAINS.iter().map(|s| (*s).to_string()).collect(),
        };
        let set_cmds = MacSystemProxy::plan_set_commands(
            "Wi-Fi",
            "127.0.0.1",
            17890,
            BYPASS_DOMAINS,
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
            bypass_domains: vec!["127.0.0.1".into()],
        };
        let pac_cmds = MacSystemProxy::plan_set_commands(
            "Wi-Fi",
            "127.0.0.1",
            17890,
            BYPASS_DOMAINS,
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
}
