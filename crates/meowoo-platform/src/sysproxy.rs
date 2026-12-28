//! Safe macOS system proxy controller:
//! - Automatically replaces dead local loopback leftovers when the user enables Meowoo's system proxy.
//! - Surfaces explicit conflicts (active local listener, remote proxy, or PAC Auto-Config) for user confirmation.
//! - Disables PAC Auto-Config when taking over so `inspect(active_port)` stably reports `Ours`.
//! - Only modifies or clears proxies that still point at Meowoo's own loopback port.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::io::ErrorKind;
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use meowoo_model::{
    DEFAULT_SYSTEM_PROXY_BYPASS, PAC_AUTO_CONFIG_ENDPOINT, SystemProxyConflictKind,
    SystemProxyState,
};
use serde_json::Value;
use thiserror::Error;
use tracing::debug;

use crate::util::command_stdout;
use SystemProxyError::Command as CommandError;

type ProxyResult<T> = Result<T, SystemProxyError>;
type ServiceCommand<'a> = Vec<Cow<'a, str>>;
type ServicePlan<'a> = Vec<ServiceCommand<'a>>;
type OwnedProtocols<'a> = HashMap<&'a str, [bool; 3]>;
type Snapshots = HashMap<String, ServiceProxySnapshot>;
type Conflict = (String, SystemProxyConflictKind);

/// Short timeout for probing whether a local loopback proxy port still has an active listener.
const LOOPBACK_PROBE_TIMEOUT: Duration = Duration::from_millis(120);
const SYSPROXY_COMMAND_TIMEOUT: Duration = Duration::from_secs(5);
const NETWORKSETUP_BIN: &str = "/usr/sbin/networksetup";
const SCUTIL_BIN: &str = "/usr/sbin/scutil";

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
        let other = |endpoint| SystemProxyState::OtherApp { endpoint };
        if self.auto_config {
            return other(PAC_AUTO_CONFIG_ENDPOINT.into());
        }
        match self.foreign_endpoints(our_port).next() {
            Some(ep) => other(ep.address()),
            None if self.has_owned(our_port) => SystemProxyState::Ours { port: our_port },
            None => SystemProxyState::Off,
        }
    }

    fn blocking_conflict(&self, backend: &impl SystemProxyBackend, port: u16) -> Option<Conflict> {
        use SystemProxyConflictKind::{ActiveLocalProxy, PacAutoConfig, RemoteProxy};
        if self.auto_config {
            return Some((PAC_AUTO_CONFIG_ENDPOINT.into(), PacAutoConfig));
        }

        let foreign = self.foreign_endpoints(port);
        if let Some(ep) = foreign.clone().find(|ep| !is_loopback_host(&ep.host)) {
            return Some((ep.address(), RemoteProxy));
        }
        let local = foreign.filter(|ep| ep.port != 0);
        for (i, ep) in local.clone().enumerate() {
            let duplicate = local.clone().take(i).any(|prior| {
                prior.port == ep.port && prior.host.trim().eq_ignore_ascii_case(ep.host.trim())
            });
            if !duplicate && backend.is_loopback_endpoint_alive(&ep.host, ep.port) {
                return Some((ep.address(), ActiveLocalProxy));
            }
        }
        None
    }

    fn owned_protocols(&self, port: u16) -> [bool; 3] {
        self.endpoints().map(|ep| is_our_endpoint(ep, port))
    }

    fn endpoints(&self) -> [&ProxyEndpoint; 3] {
        [&self.http, &self.https, &self.socks]
    }

    fn owned_without_pac(&self, port: u16) -> bool {
        !self.auto_config && self.exclusively_owned(port)
    }

    fn exclusively_owned(&self, port: u16) -> bool {
        self.has_owned(port) && self.foreign_endpoints(port).next().is_none()
    }

    fn change_owned(&mut self, from: u16, to: Option<u16>, mask: [bool; 3]) {
        for (ep, allowed) in self.endpoints_mut().into_iter().zip(mask) {
            if allowed && is_our_endpoint(ep, from) {
                match to {
                    Some(port) => ep.port = port,
                    None => *ep = ProxyEndpoint::default(),
                }
            }
        }
    }

    fn endpoints_mut(&mut self) -> [&mut ProxyEndpoint; 3] {
        [&mut self.http, &mut self.https, &mut self.socks]
    }

    fn has_owned(&self, port: u16) -> bool {
        self.endpoints().iter().any(|ep| is_our_endpoint(ep, port))
    }

    fn foreign_endpoints(&self, our_port: u16) -> impl Iterator<Item = &ProxyEndpoint> + Clone {
        self.endpoints()
            .into_iter()
            .filter(move |ep| ep.enabled && !is_our_endpoint(ep, our_port))
    }
}

fn is_our_endpoint(ep: &ProxyEndpoint, our_port: u16) -> bool {
    ep.enabled && matches!(ep.host.as_str(), "127.0.0.1" | "localhost") && ep.port == our_port
}

impl ProxyEndpoint {
    fn address(&self) -> String {
        let trimmed = self.host.trim();
        let port = self.port;
        if trimmed.contains(':') && !(trimmed.starts_with('[') && trimmed.ends_with(']')) {
            format!("[{trimmed}]:{port}")
        } else {
            format!("{trimmed}:{port}")
        }
    }
}

/// Returns whether `host` refers to the local loopback interface (`127.0.0.0/8`, `::1`, or `localhost`).
#[must_use]
pub fn is_loopback_host(host: &str) -> bool {
    let host = host.trim();
    host.eq_ignore_ascii_case("localhost") || loopback_ip(host).is_some()
}

fn loopback_ip(host: &str) -> Option<IpAddr> {
    host.strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host)
        .parse()
        .ok()
        .filter(IpAddr::is_loopback)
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
    let probe = |ip| match TcpStream::connect_timeout(&SocketAddr::new(ip, port), timeout) {
        Ok(_) => true,
        Err(err) => !matches!(
            err.kind(),
            ErrorKind::ConnectionRefused
                | ErrorKind::AddrNotAvailable
                | ErrorKind::NetworkUnreachable
        ),
    };
    if trimmed.eq_ignore_ascii_case("localhost") {
        probe(std::net::Ipv4Addr::LOCALHOST.into()) || probe(std::net::Ipv6Addr::LOCALHOST.into())
    } else {
        loopback_ip(trimmed).is_none_or(probe)
    }
}

/// Parses `scutil --proxy` output into an [`OsProxySnapshot`].
///
/// Tracks `{` / `}` nesting depth and only reads depth-1 top-level keys so nested
/// `Scoped` / `__SCOPED__` dictionaries never overwrite global proxy settings.
#[must_use]
pub fn parse_scutil_proxy(output: &str) -> OsProxySnapshot {
    let mut snapshot = OsProxySnapshot::default();
    let mut depth = 0usize;
    for line in output.lines().map(str::trim) {
        let closes = line.bytes().take_while(|&b| b == b'}').count();
        depth = depth.saturating_sub(closes);
        if line.ends_with('{') {
            depth += 1;
        } else if depth == 1
            && closes == 0
            && let Some((key, raw)) = line.split_once(" : ")
        {
            let value = raw.trim();
            match key.trim() {
                "HTTPEnable" => snapshot.http.enabled = value == "1",
                "HTTPSEnable" => snapshot.https.enabled = value == "1",
                "SOCKSEnable" => snapshot.socks.enabled = value == "1",
                "HTTPProxy" => snapshot.http.host = value.into(),
                "HTTPSProxy" => snapshot.https.host = value.into(),
                "SOCKSProxy" => snapshot.socks.host = value.into(),
                "HTTPPort" => snapshot.http.port = value.parse().unwrap_or_default(),
                "HTTPSPort" => snapshot.https.port = value.parse().unwrap_or_default(),
                "SOCKSPort" => snapshot.socks.port = value.parse().unwrap_or_default(),
                "ProxyAutoConfigEnable" => snapshot.auto_config = value == "1",
                _ => {}
            }
        }
    }
    snapshot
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
    fn current(&self) -> ProxyResult<OsProxySnapshot>;
    fn set(&self, host: &str, port: u16, bypass: &[&str]) -> ProxyResult<()>;
    fn clear(&self, our_port: u16) -> ProxyResult<()>;

    fn enable_checked(&self, port: u16, bypass: &[&str]) -> ProxyResult<Option<Conflict>> {
        self.set("127.0.0.1", port, bypass)?;
        Ok(None)
    }

    fn update_owned(
        &self,
        old_port: u16,
        new_port: Option<u16>,
        new_bypass: Option<&[&str]>,
    ) -> ProxyResult<SystemProxyState> {
        let snapshot = self.current()?;
        if !snapshot.owned_without_pac(old_port) {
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

    pub fn inspect(&self, our_port: u16) -> ProxyResult<SystemProxyState> {
        Ok(self.backend.current()?.classify(our_port))
    }

    /// Enables Meowoo's system proxy with default bypass domains.
    pub fn enable(&self, our_port: u16) -> ProxyResult<EnableSystemProxyOutcome> {
        self.enable_with_bypass(our_port, DEFAULT_SYSTEM_PROXY_BYPASS)
    }

    /// Enables Meowoo's system proxy with explicit bypass domains, automatically replacing dead
    /// local loopback leftovers and reporting a structured conflict on active/remote/PAC proxies.
    pub fn enable_with_bypass(
        &self,
        our_port: u16,
        bypass: &[&str],
    ) -> ProxyResult<EnableSystemProxyOutcome> {
        let snapshot = self.backend.current()?;
        self.enable_from_snapshot(&snapshot, our_port, bypass)
    }

    /// Toggles Meowoo's system proxy using default bypass domains.
    pub fn toggle(&self, our_port: u16) -> ProxyResult<ToggleSystemProxyOutcome> {
        self.toggle_with_bypass(our_port, DEFAULT_SYSTEM_PROXY_BYPASS)
    }

    /// Toggles Meowoo's system proxy with explicit bypass domains and re-reads restored settings.
    pub fn toggle_with_bypass(
        &self,
        our_port: u16,
        bypass: &[&str],
    ) -> ProxyResult<ToggleSystemProxyOutcome> {
        let snapshot = self.backend.current()?;
        if snapshot.owned_without_pac(our_port) {
            self.backend.clear(our_port)?;
            return Ok(ToggleSystemProxyOutcome::Disabled(self.inspect(our_port)?));
        }
        use EnableSystemProxyOutcome as Enable;
        use ToggleSystemProxyOutcome as Toggle;
        let enabled = self.enable_from_snapshot(&snapshot, our_port, bypass)?;
        Ok(match enabled {
            Enable::Enabled(state) => Toggle::Enabled(state),
            Enable::ReplacedStale {
                state,
                stale_endpoint,
            } => Toggle::ReplacedStale {
                state,
                stale_endpoint,
            },
            Enable::Conflict { endpoint, kind } => Toggle::Conflict { endpoint, kind },
        })
    }

    /// Unconditionally overwrites the macOS system proxy (including disabling PAC Auto-Config)
    /// using default bypass domains after explicit user confirmation.
    pub fn force_takeover(&self, our_port: u16) -> ProxyResult<SystemProxyState> {
        self.force_takeover_with_bypass(our_port, DEFAULT_SYSTEM_PROXY_BYPASS)
    }

    /// Unconditionally overwrites the macOS system proxy with explicit bypass domains.
    pub fn force_takeover_with_bypass(
        &self,
        our_port: u16,
        bypass: &[&str],
    ) -> ProxyResult<SystemProxyState> {
        self.backend.set("127.0.0.1", our_port, bypass)?;
        Ok(SystemProxyState::Ours { port: our_port })
    }

    /// Disables the system proxy ONLY if it currently points at `our_port`.
    pub fn disable_if_ours(&self, our_port: u16) -> ProxyResult<SystemProxyState> {
        self.backend.update_owned(our_port, None, None)
    }

    /// Updates the system proxy port ONLY if it currently points at `old_port`.
    pub fn follow_port(&self, old_port: u16, new_port: u16) -> ProxyResult<SystemProxyState> {
        self.backend.update_owned(old_port, Some(new_port), None)
    }

    /// Updates the system proxy port and bypass domains ONLY if currently pointing at `old_port`.
    pub fn follow_port_with_bypass(
        &self,
        old_port: u16,
        new_port: u16,
        bypass: &[&str],
    ) -> ProxyResult<SystemProxyState> {
        self.backend
            .update_owned(old_port, Some(new_port), Some(bypass))
    }

    /// Hot-updates bypass domains ONLY on services currently owned exclusively by Meowoo at `our_port`.
    pub fn update_bypass_if_ours(
        &self,
        our_port: u16,
        bypass: &[&str],
    ) -> ProxyResult<SystemProxyState> {
        self.follow_port_with_bypass(our_port, our_port, bypass)
    }

    fn enable_from_snapshot(
        &self,
        snapshot: &OsProxySnapshot,
        our_port: u16,
        bypass: &[&str],
    ) -> ProxyResult<EnableSystemProxyOutcome> {
        let conflict = match snapshot.blocking_conflict(&self.backend, our_port) {
            Some(conflict) => Some(conflict),
            None => self.backend.enable_checked(our_port, bypass)?,
        };
        if let Some((endpoint, kind)) = conflict {
            return Ok(EnableSystemProxyOutcome::Conflict { endpoint, kind });
        }
        let state = SystemProxyState::Ours { port: our_port };
        Ok(match snapshot.foreign_endpoints(our_port).next() {
            Some(stale) => EnableSystemProxyOutcome::ReplacedStale {
                state,
                stale_endpoint: stale.address(),
            },
            None => EnableSystemProxyOutcome::Enabled(state),
        })
    }
}

const SYSTEM_PREFERENCES_PLIST_PATH: &str =
    "/Library/Preferences/SystemConfiguration/preferences.plist";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ServiceProxySnapshot {
    proxy: OsProxySnapshot,
    pac_url: String,
    bypass_domains: Vec<String>,
}

fn plist_flag(value: &Value) -> bool {
    value
        .as_bool()
        .unwrap_or_else(|| value.as_i64().is_some_and(|n| n != 0))
}

impl ServiceProxySnapshot {
    fn from_networksetup(query: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let read = |flag: &str| {
            let text = query(flag)?;
            let enabled = network_flag(&text, "Enabled:")?;
            let host = network_field(&text, "Server:");
            let port = network_field(&text, "Port:").and_then(|v| v.parse().ok());
            if enabled && (host.is_none() || port.is_none()) {
                return None;
            }
            Some(ProxyEndpoint {
                enabled,
                host: host.unwrap_or_default().to_owned(),
                port: port.unwrap_or_default(),
            })
        };
        let pac = query("-getautoproxyurl")?;
        let auto_config = network_flag(&pac, "Enabled: ")?;
        let bypass = query("-getproxybypassdomains")?;
        Some(Self {
            proxy: OsProxySnapshot {
                http: read("-getwebproxy")?,
                https: read("-getsecurewebproxy")?,
                socks: read("-getsocksfirewallproxy")?,
                auto_config,
            },
            pac_url: network_field(&pac, "URL: ")
                .filter(|url| *url != "(null)")
                .unwrap_or_default()
                .to_owned(),
            bypass_domains: network_list(&bypass, 0, "There aren't any bypass domains"),
        })
    }

    fn from_plist(proxy: &Value) -> Self {
        let text = |key: &str| proxy[key].as_str().unwrap_or_default().trim().to_owned();
        let endpoint = |enable: &str, host, port: &str| ProxyEndpoint {
            enabled: plist_flag(&proxy[enable]),
            host: text(host),
            port: proxy[port]
                .as_u64()
                .and_then(|v| v.try_into().ok())
                .unwrap_or_default(),
        };
        Self {
            proxy: OsProxySnapshot {
                http: endpoint("HTTPEnable", "HTTPProxy", "HTTPPort"),
                https: endpoint("HTTPSEnable", "HTTPSProxy", "HTTPSPort"),
                socks: endpoint("SOCKSEnable", "SOCKSProxy", "SOCKSPort"),
                auto_config: plist_flag(&proxy["ProxyAutoConfigEnable"]),
            },
            pac_url: text("ProxyAutoConfigURLString"),
            bypass_domains: proxy["ExceptionsList"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect(),
        }
    }

    fn matches_applied(&self, applied: Option<&[String]>, attempted: Option<&[&str]>) -> bool {
        applied.is_some_and(|domains| self.bypass_domains == domains)
            || attempted.is_some_and(|domains| self.bypass_domains == domains)
    }
}

fn active_set_service_ids(root: &Value) -> Option<HashSet<&str>> {
    let current_set = root["CurrentSet"].as_str()?.trim();
    let set_id = current_set
        .strip_prefix("/Sets/")
        .unwrap_or_else(|| current_set.trim_start_matches('/'));
    if set_id.is_empty() {
        return None;
    }
    let services = root["Sets"][set_id]["Network"]["Service"].as_object()?;
    let ids = services.iter().map(|(id, service)| {
        service["__LINK__"]
            .as_str()
            .and_then(|link| link.strip_prefix("/NetworkServices/"))
            .unwrap_or(id)
    });
    Some(ids.collect())
}

fn parse_preferences_plist_json(json_str: &str) -> Snapshots {
    let root: Value = serde_json::from_str(json_str).unwrap_or_default();
    let Some(services) = root["NetworkServices"].as_object() else {
        return HashMap::new();
    };
    let active = active_set_service_ids(&root);
    let mut out = HashMap::new();
    let mut duplicates = HashSet::new();
    for (id, entry) in services {
        if active
            .as_ref()
            .is_some_and(|ids| !ids.contains(id.as_str()))
            || plist_flag(&entry["__INACTIVE__"])
        {
            continue;
        }
        let name = entry["UserDefinedName"].as_str().unwrap_or_default().trim();
        if out.remove(name).is_some() {
            duplicates.insert(name);
        } else if !name.is_empty() && !duplicates.contains(name) {
            let snapshot = ServiceProxySnapshot::from_plist(&entry["Proxies"]);
            out.insert(name.to_owned(), snapshot);
        }
    }
    out
}

const PROXY_FLAGS: [&str; 3] = [
    "-setwebproxy",
    "-setsecurewebproxy",
    "-setsocksfirewallproxy",
];

fn service_endpoints(snapshot: Option<&ServiceProxySnapshot>) -> [Option<&ProxyEndpoint>; 3] {
    snapshot.map_or([None; 3], |s| s.proxy.endpoints().map(Some))
}

fn set_endpoint<'a>(flag: &'a str, svc: &'a str, host: &'a str, port: u16) -> ServiceCommand<'a> {
    let port = Cow::Owned(port.to_string());
    vec![flag.into(), svc.into(), host.into(), port]
}

fn build_bypass_command<'a>(svc: &'a str, bypass: &'a [impl AsRef<str>]) -> ServiceCommand<'a> {
    let mut args = Vec::with_capacity(2 + bypass.len().max(1));
    args.extend(["-setproxybypassdomains".into(), svc.into()]);
    if bypass.is_empty() {
        args.push("Empty".into());
    } else {
        args.extend(bypass.iter().map(|d| Cow::Borrowed(d.as_ref())));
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
fn execute_service_command_plans(
    mut active: Vec<ServicePlan<'_>>,
    runner: &(impl Fn(&[Cow<'_, str>]) -> ProxyResult<()> + Sync),
) -> ProxyResult<()> {
    let run = |commands: &ServicePlan<'_>| commands.iter().try_for_each(|cmd| runner(cmd));
    active.retain(|plan| !plan.is_empty());
    if active.len() < 2 {
        return active.iter().try_for_each(run);
    }
    let failed = std::thread::scope(|scope| {
        let handles: Vec<_> = active
            .iter()
            .map(|plan| scope.spawn(|| run(plan)))
            .collect();
        active
            .iter()
            .zip(handles)
            .filter_map(|(plan, handle)| (!matches!(handle.join(), Ok(Ok(())))).then_some(plan))
            .collect::<Vec<_>>()
    });
    // Retry every failed service serially, preserving the first failure in service order.
    let mut result = Ok(());
    for plan in failed {
        result = result.and(run(plan));
    }
    result
}

#[derive(Clone, Copy)]
enum ServiceChange<'a> {
    Clear,
    Update(u16, Option<&'a [&'a str]>),
    UndoTakeover(Option<&'a [&'a str]>),
    UndoMove(u16, &'a OwnedProtocols<'a>, Option<&'a [&'a str]>),
}

#[derive(Default, Debug)]
struct TrackedService {
    original: Option<ServiceProxySnapshot>,
    applied_bypass: Option<Arc<[String]>>,
}

type MacProxyTracking = HashMap<String, TrackedService>;

fn owned_domains<T: FromIterator<String>>(bypass: &[&str]) -> T {
    bypass.iter().copied().map(str::to_owned).collect()
}

fn record_bypass<'a>(
    tracking: &mut MacProxyTracking,
    names: impl IntoIterator<Item = &'a str>,
    bypass: &[&str],
) {
    let mut domains = None;
    for name in names {
        let service = match tracking.get_mut(name) {
            Some(saved) => saved,
            None => tracking.entry(name.to_owned()).or_default(),
        };
        let applied = &mut service.applied_bypass;
        let shared = domains.get_or_insert_with(|| {
            let same = applied.take().filter(|prior| prior.as_ref() == bypass);
            same.unwrap_or_else(|| owned_domains(bypass))
        });
        *applied = Some(Arc::clone(shared));
    }
}

#[derive(Default, Debug)]
pub(crate) struct MacSystemProxy {
    tracking: Mutex<MacProxyTracking>,
}

fn network_list(raw: &str, headers: usize, excluded: &str) -> Vec<String> {
    raw.lines()
        .skip(headers)
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with(excluded))
        .map(str::to_owned)
        .collect()
}

fn network_field<'a>(raw: &'a str, name: &str) -> Option<&'a str> {
    raw.lines()
        .find_map(|line| line.strip_prefix(name))
        .map(str::trim)
}

fn network_flag(raw: &str, name: &str) -> Option<bool> {
    match network_field(raw, name)? {
        "Yes" => Some(true),
        "No" => Some(false),
        _ => None,
    }
}

impl MacSystemProxy {
    fn tracking(&self) -> ProxyResult<std::sync::MutexGuard<'_, MacProxyTracking>> {
        self.tracking
            .lock()
            .map_err(|_| CommandError("无法读取原代理设置".into()))
    }

    fn command(command: &mut Command) -> ProxyResult<Vec<u8>> {
        command_stdout(command, SYSPROXY_COMMAND_TIMEOUT).map_err(|e| CommandError(e.to_string()))
    }

    fn enabled_network_services() -> ProxyResult<Vec<String>> {
        let bytes = Self::command(Command::new(NETWORKSETUP_BIN).arg("-listallnetworkservices"))?;
        Ok(network_list(&String::from_utf8_lossy(&bytes), 1, "*"))
    }

    fn load_services_and_snapshots() -> ProxyResult<(Vec<String>, Snapshots)> {
        std::thread::scope(|scope| {
            let snapshots = scope.spawn(|| {
                Self::command(&mut crate::util::plist_json_command(
                    SYSTEM_PREFERENCES_PLIST_PATH,
                ))
                .inspect_err(|error| debug!(%error, "plutil failed to read preferences.plist"))
                .map(|bytes| parse_preferences_plist_json(&String::from_utf8_lossy(&bytes)))
                .unwrap_or_default()
            });
            Ok((
                Self::enabled_network_services()?,
                snapshots.join().unwrap_or_default(),
            ))
        })
    }

    fn run_networksetup(args: &[Cow<'_, str>]) -> ProxyResult<()> {
        Self::command(Command::new(NETWORKSETUP_BIN).args(args.iter().map(Cow::as_ref))).map(|_| ())
    }

    fn plan_set_commands<'a>(
        svc: &'a str,
        host: &'a str,
        port: u16,
        bypass: &'a [&str],
        current: Option<&ServiceProxySnapshot>,
    ) -> ServicePlan<'a> {
        let mut cmds = Vec::with_capacity(5);
        if current.is_none_or(|cur| cur.proxy.auto_config) {
            cmds.push(vec!["-setautoproxystate".into(), svc.into(), "off".into()]);
        }
        for (flag, endpoint) in PROXY_FLAGS.into_iter().zip(service_endpoints(current)) {
            if endpoint.is_none_or(|ep| !ep.enabled || ep.host != host || ep.port != port) {
                cmds.push(set_endpoint(flag, svc, host, port));
            }
        }
        if current.is_none_or(|cur| cur.bypass_domains != bypass) {
            cmds.push(build_bypass_command(svc, bypass));
        }
        cmds
    }

    fn read_service_endpoints(svc: &str) -> Option<ServiceProxySnapshot> {
        ServiceProxySnapshot::from_networksetup(|flag| {
            let bytes = Self::command(Command::new(NETWORKSETUP_BIN).args([flag, svc])).ok()?;
            String::from_utf8(bytes).ok()
        })
    }

    fn take_over(
        &self,
        host: &str,
        port: u16,
        bypass: &[&str],
        force: bool,
    ) -> ProxyResult<Option<Conflict>> {
        if !cfg!(target_os = "macos") {
            return Ok(None);
        }
        let (names, mut snapshots) = Self::load_services_and_snapshots()?;
        let mut services = Vec::with_capacity(names.len());
        for name in names {
            let read = || Self::read_service_endpoints(&name);
            let error = || CommandError(format!("无法读取 {name} 的代理设置，已取消接管"));
            let current = snapshots.remove(&name).or_else(read).ok_or_else(error)?;
            services.push((name, current));
        }
        let result =
            self.apply_services(services, host, port, bypass, force, &Self::run_networksetup);
        if let Err(error) = &result
            && let Err(rollback) =
                self.change_services(port, ServiceChange::UndoTakeover(Some(bypass)))
        {
            return Err(CommandError(format!(
                "{error}，恢复原代理设置失败：{rollback}"
            )));
        }
        result
    }

    fn apply_services(
        &self,
        mut services: Vec<(String, ServiceProxySnapshot)>,
        host: &str,
        port: u16,
        bypass: &[&str],
        force: bool,
        runner: &(impl Fn(&[Cow<'_, str>]) -> ProxyResult<()> + Sync),
    ) -> ProxyResult<Option<Conflict>> {
        if services.is_empty() {
            return Err(CommandError("没有可用的网络服务".into()));
        }
        if !force
            && let Some(conflict) = services
                .iter()
                .find_map(|(_, current)| current.proxy.blocking_conflict(self, port))
        {
            return Ok(Some(conflict));
        }
        let mut tracking = self.tracking()?;
        let mut plans = Vec::with_capacity(services.len());
        for (name, current) in &mut services {
            let plan = Self::plan_set_commands(name, host, port, bypass, Some(current));
            plans.push(plan);
            let tracked = tracking.entry(name.clone()).or_default();
            let restore_bypass = tracked.original.is_some()
                && current.matches_applied(tracked.applied_bypass.as_deref(), Some(bypass));
            let mut saved = tracked.original.take().unwrap_or_default();
            let prior = saved.proxy.endpoints_mut();
            for (ep, prior) in current.proxy.endpoints_mut().into_iter().zip(prior) {
                if is_our_endpoint(ep, port) {
                    *ep = std::mem::take(prior);
                } else if !force && is_loopback_host(&ep.host) {
                    ep.enabled = false;
                }
            }
            if current.pac_url == saved.pac_url {
                current.proxy.auto_config |= saved.proxy.auto_config;
            }
            if restore_bypass {
                current.bypass_domains = saved.bypass_domains;
            }
            tracked.original = Some(std::mem::take(current));
        }
        execute_service_command_plans(plans, runner)?;
        let names = services.iter().map(|(name, _)| name.as_str());
        record_bypass(&mut tracking, names, bypass);
        Ok(None)
    }

    fn change_services(&self, old_port: u16, change: ServiceChange<'_>) -> ProxyResult<()> {
        if !cfg!(target_os = "macos") {
            return Ok(());
        }
        self.change_services_with(
            Self::load_services_and_snapshots()?,
            old_port,
            change,
            &Self::read_service_endpoints,
            &Self::run_networksetup,
            &|undo| self.change_services(old_port, undo),
        )
    }

    fn change_services_with(
        &self,
        (services, mut snapshots): (Vec<String>, Snapshots),
        old_port: u16,
        change: ServiceChange<'_>,
        fallback_reader: &impl Fn(&str) -> Option<ServiceProxySnapshot>,
        runner: &(impl Fn(&[Cow<'_, str>]) -> ProxyResult<()> + Sync),
        rollback_runner: &impl Fn(ServiceChange<'_>) -> ProxyResult<()>,
    ) -> ProxyResult<()> {
        let hot_bypass = matches!(change, ServiceChange::Update(port, Some(_)) if port == old_port);
        let mut tracking = self.tracking()?;
        let mut skipped = HashSet::new();
        let mut plans = Vec::with_capacity(services.len());
        let mut bypass_updates = Vec::new();
        let mut before_move = HashMap::new();
        let mut incomplete = false;
        let has_originals = tracking.values().any(|saved| saved.original.is_some());
        for name in &services {
            let saved = tracking.get(name);
            let original = saved.and_then(|s| s.original.as_ref());
            let snapshot = snapshots.remove(name);
            let owned = |snap: &ServiceProxySnapshot| snap.proxy.has_owned(old_port);
            if has_originals && original.is_none() && !snapshot.as_ref().is_some_and(owned) {
                skipped.insert(name);
                continue;
            }
            let Some(mut current) = snapshot.or_else(|| fallback_reader(name)) else {
                incomplete = true;
                skipped.insert(name);
                continue;
            };
            if let ServiceChange::UndoMove(port, previous, _) = change
                && let Some(mask) = previous.get(name.as_str())
            {
                current.proxy.change_owned(port, Some(old_port), *mask);
            }
            let applied = saved.and_then(|s| s.applied_bypass.as_deref());
            let mut plan = change.plan_owned(old_port, name, &current, original, applied);
            if let ServiceChange::Update(_, Some(desired)) = change
                && current.proxy.exclusively_owned(old_port)
            {
                let changed = desired != current.bypass_domains;
                if changed {
                    plan.push(build_bypass_command(name, desired));
                }
                let prior = (hot_bypass && changed).then_some(current.bypass_domains);
                bypass_updates.push((name.as_str(), prior));
            }
            plans.push(plan);
            if matches!(change, ServiceChange::Update(..)) && !hot_bypass {
                before_move.insert(name.as_str(), current.proxy.owned_protocols(old_port));
            }
        }
        let result = execute_service_command_plans(plans, runner);
        let unknown = "部分网络服务的代理归属未知";
        let ServiceChange::Update(port, desired) = change else {
            result?;
            tracking.retain(|name, _| skipped.contains(name));
            if incomplete {
                return Err(CommandError(format!("{unknown}，已跳过这些服务")));
            }
            return Ok(());
        };
        if !incomplete && result.is_ok() {
            if let Some(desired) = desired {
                let names = bypass_updates.into_iter().map(|(name, _)| name);
                record_bypass(&mut tracking, names, desired);
            }
            return Ok(());
        }
        let (undo, failure, rollback) = if hot_bypass {
            let restore = bypass_updates
                .iter()
                .filter_map(|(name, prior)| Some(vec![build_bypass_command(name, prior.as_ref()?)]))
                .collect();
            let result = execute_service_command_plans(restore, runner);
            ("绕过列表更新", "恢复原绕过列表失败", result)
        } else {
            drop(tracking);
            let result = rollback_runner(ServiceChange::UndoMove(port, &before_move, desired));
            ("端口跟随", "端口跟随及恢复原代理设置均失败", result)
        };
        if let Err(error) = rollback {
            let cause = result
                .err()
                .map_or_else(|| unknown.to_owned(), |e| e.to_string());
            return Err(CommandError(format!("{cause}，{failure}：{error}")));
        }
        result?;
        Err(CommandError(format!("{unknown}，已撤销{undo}")))
    }
}

impl ServiceChange<'_> {
    fn plan_owned<'a>(
        self,
        old_port: u16,
        svc: &'a str,
        current: &ServiceProxySnapshot,
        original: Option<&'a ServiceProxySnapshot>,
        applied_bypass: Option<&[String]>,
    ) -> ServicePlan<'a> {
        let mut commands = Vec::new();
        if matches!(self, Self::Update(port, _) if port == old_port) {
            return commands;
        }
        for ((flag, endpoint), prior) in PROXY_FLAGS
            .into_iter()
            .zip(current.proxy.endpoints())
            .zip(service_endpoints(original))
        {
            if !is_our_endpoint(endpoint, old_port) {
                continue;
            }
            if let Self::Update(port, _) = self {
                commands.push(set_endpoint(flag, svc, "127.0.0.1", port));
                continue;
            }
            if let Some(previous) = prior.filter(|saved| !saved.host.is_empty() && saved.port != 0)
            {
                commands.push(set_endpoint(flag, svc, &previous.host, previous.port));
                if previous.enabled {
                    continue;
                }
            }
            let state = format!("{flag}state");
            commands.push(vec![state.into(), svc.into(), "off".into()]);
        }
        // Only restore saved PAC/bypass when rolling back our own partial take_over write
        // or when this service is still owned exclusively by us; never clobber a foreign
        // proxy's settings or re-enable PAC after the user manually disabled all proxies.
        let attempted = match self {
            Self::UndoTakeover(bypass) => bypass,
            Self::Update(..) => return commands,
            _ if !current.proxy.exclusively_owned(old_port) => return commands,
            Self::Clear => None,
            Self::UndoMove(_, _, bypass) => bypass,
        };
        if let Some(original) = original {
            if original.proxy.auto_config
                && !current.proxy.auto_config
                && current.pac_url == original.pac_url
            {
                commands.push(vec!["-setautoproxystate".into(), svc.into(), "on".into()]);
            }
            if current.matches_applied(applied_bypass, attempted)
                && current.bypass_domains != original.bypass_domains
            {
                commands.push(build_bypass_command(svc, &original.bypass_domains));
            }
        }
        commands
    }
}

impl SystemProxyBackend for MacSystemProxy {
    fn current(&self) -> ProxyResult<OsProxySnapshot> {
        if !cfg!(target_os = "macos") {
            return Ok(OsProxySnapshot::default());
        }
        let bytes = Self::command(Command::new(SCUTIL_BIN).arg("--proxy"))?;
        Ok(parse_scutil_proxy(&String::from_utf8_lossy(&bytes)))
    }

    fn set(&self, host: &str, port: u16, bypass: &[&str]) -> ProxyResult<()> {
        self.take_over(host, port, bypass, true).map(|_| ())
    }

    fn enable_checked(&self, port: u16, bypass: &[&str]) -> ProxyResult<Option<Conflict>> {
        self.take_over("127.0.0.1", port, bypass, false)
    }

    fn clear(&self, our_port: u16) -> ProxyResult<()> {
        self.change_services(our_port, ServiceChange::Clear)
    }

    fn update_owned(
        &self,
        old_port: u16,
        new_port: Option<u16>,
        new_bypass: Option<&[&str]>,
    ) -> ProxyResult<SystemProxyState> {
        let change = new_port.map_or(ServiceChange::Clear, |port| {
            ServiceChange::Update(port, new_bypass)
        });
        self.change_services(old_port, change)?;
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
    let reason = if headless_or_live_headless {
        "无头验证模式默认隔离宿主机系统代理"
    } else if env_flag_enabled(env_no_sysproxy) {
        "已通过 MEOWOO_NO_SYSPROXY 禁用宿主机系统代理"
    } else {
        return SystemProxyPolicy::Production;
    };
    SystemProxyPolicy::DisabledForIsolation { reason }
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
    fn lock(&self) -> ProxyResult<std::sync::MutexGuard<'_, InMemoryProxyState>> {
        self.state
            .lock()
            .map_err(|_| CommandError("in-memory sysproxy lock poisoned".into()))
    }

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
        self.lock()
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
    ) -> ProxyResult<SystemProxyState> {
        let mut state = self.lock()?;
        let exclusively_owned = state.snapshot.exclusively_owned(old_port);
        state.snapshot.change_owned(old_port, new_port, [true; 3]);
        if exclusively_owned {
            if new_port.is_none() {
                state.bypass_domains.clear();
            } else if let Some(bypass) = new_bypass {
                state.bypass_domains = owned_domains(bypass);
            }
        }
        Ok(state.snapshot.classify(new_port.unwrap_or(old_port)))
    }

    fn current(&self) -> ProxyResult<OsProxySnapshot> {
        Ok(self.lock()?.snapshot.clone())
    }

    fn set(&self, host: &str, port: u16, bypass: &[&str]) -> ProxyResult<()> {
        let mut state = self.lock()?;
        state.snapshot.auto_config = false;
        for endpoint in state.snapshot.endpoints_mut() {
            endpoint.enabled = true;
            host.clone_into(&mut endpoint.host);
            endpoint.port = port;
        }
        state.bypass_domains = owned_domains(bypass);
        Ok(())
    }

    fn clear(&self, our_port: u16) -> ProxyResult<()> {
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
    fn backend(&self) -> &dyn SystemProxyBackend {
        match &self.0 {
            PolicySystemProxyInner::Mac(mac) => mac,
            PolicySystemProxyInner::Isolated(mem) => mem,
        }
    }

    #[must_use]
    pub fn from_policy(policy: &SystemProxyPolicy) -> Self {
        use PolicySystemProxyInner::{Isolated, Mac};
        Self(match policy {
            SystemProxyPolicy::Production => Mac(MacSystemProxy::default()),
            SystemProxyPolicy::DisabledForIsolation { .. } => Isolated(InMemorySystemProxy::new()),
        })
    }

    #[must_use]
    pub fn uses_host_os(&self) -> bool {
        matches!(self.0, PolicySystemProxyInner::Mac(_))
    }
}

impl SystemProxyBackend for PolicySystemProxy {
    fn enable_checked(&self, port: u16, bypass: &[&str]) -> ProxyResult<Option<Conflict>> {
        self.backend().enable_checked(port, bypass)
    }

    fn update_owned(
        &self,
        old_port: u16,
        new_port: Option<u16>,
        new_bypass: Option<&[&str]>,
    ) -> ProxyResult<SystemProxyState> {
        self.backend().update_owned(old_port, new_port, new_bypass)
    }
    fn current(&self) -> ProxyResult<OsProxySnapshot> {
        self.backend().current()
    }

    fn set(&self, host: &str, port: u16, bypass: &[&str]) -> ProxyResult<()> {
        self.backend().set(host, port, bypass)
    }

    fn clear(&self, our_port: u16) -> ProxyResult<()> {
        self.backend().clear(our_port)
    }

    fn is_loopback_endpoint_alive(&self, host: &str, port: u16) -> bool {
        self.backend().is_loopback_endpoint_alive(host, port)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use std::net::TcpListener;

    #[test]
    fn unchanged_bypass_reuses_storage_and_new_values_preserve_other_services() {
        let mut tracking = MacProxyTracking::new();
        let names = ["Wi-Fi", "VPN"];
        record_bypass(&mut tracking, names, &["local", "internal"]);
        let previous = tracking["Wi-Fi"].applied_bypass.clone().unwrap();
        record_bypass(&mut tracking, names, &["local", "internal"]);
        for name in names {
            assert!(Arc::ptr_eq(
                &previous,
                tracking[name].applied_bypass.as_ref().unwrap()
            ));
        }
        record_bypass(&mut tracking, ["Wi-Fi"], &[]);
        assert!(
            tracking["Wi-Fi"]
                .applied_bypass
                .as_ref()
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            tracking["VPN"].applied_bypass.as_deref(),
            Some(previous.as_ref())
        );
    }

    #[test]
    fn fallback_snapshot_never_treats_partial_or_unknown_proxy_state_as_off() {
        assert_eq!(
            network_list("header\n *disabled\n\n Wi-Fi  \r\nEthernet\n", 1, "*"),
            ["Wi-Fi", "Ethernet"]
        );
        let read = |http: &str, pac: &str| {
            ServiceProxySnapshot::from_networksetup(|flag| {
                Some(
                    match flag {
                        "-getautoproxyurl" => pac,
                        "-getproxybypassdomains" => " localhost \n\napi.local",
                        "-getwebproxy" => http,
                        "-getsecurewebproxy" | "-getsocksfirewallproxy" => "Enabled: No",
                        _ => panic!("unexpected query {flag}"),
                    }
                    .into(),
                )
            })
        };
        let pac = "Enabled: No\nURL: (null)";
        for malformed in [
            "Enabled: Maybe",
            "Enabled: Yes\nPort: 8080",
            "Enabled: Yes\nServer: test\nPort: 65536",
        ] {
            assert!(read(malformed, pac).is_none());
        }
        assert!(read("Enabled: No", "URL: (null)").is_none());
        let snapshot = read("Enabled: Yes\nServer: host\nPort: 8080", pac).unwrap();
        assert_eq!(snapshot.proxy.http.address(), "host:8080");
        assert_eq!(snapshot.bypass_domains, ["localhost", "api.local"]);
        assert!(snapshot.pac_url.is_empty());
        assert_eq!(snapshot.proxy.https, ProxyEndpoint::default());
    }

    #[test]
    fn bypass_commands_borrow_both_requested_and_restored_domains() {
        let saved = ["企业.example".to_string(), "intranet".to_string()];
        let requested = saved.each_ref().map(String::as_str);
        let apply = build_bypass_command("Wi-Fi", &requested);
        let restore = build_bypass_command("Wi-Fi", &saved);
        assert_eq!(apply, restore);
        assert_eq!(
            apply,
            [
                "-setproxybypassdomains",
                "Wi-Fi",
                "企业.example",
                "intranet"
            ]
        );
        assert!(
            apply
                .iter()
                .chain(&restore)
                .all(|arg| matches!(arg, Cow::Borrowed(_)))
        );
    }

    fn capture(args: &[Cow<'_, str>]) -> Vec<String> {
        args.iter().map(ToString::to_string).collect()
    }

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
    fn move_and_restore_failures_preserve_both_diagnostics_and_protocol_mask() {
        let mut current = ServiceProxySnapshot::default();
        current.proxy.http = ProxyEndpoint {
            enabled: true,
            host: "localhost".into(),
            port: 7890,
        };
        current.proxy.socks = ProxyEndpoint {
            enabled: true,
            host: "localhost".into(),
            port: 7891,
        };
        let error = MacSystemProxy::default()
            .change_services_with(
                (
                    vec!["test".into()],
                    HashMap::from([("test".into(), current)]),
                ),
                7890,
                ServiceChange::Update(7891, None),
                &|_| panic!("unexpected fallback"),
                &|cmd| {
                    assert_eq!(cmd[0], "-setwebproxy");
                    Err(CommandError("write failed".into()))
                },
                &|undo| {
                    let ServiceChange::UndoMove(port, mask, None) = undo else {
                        panic!("wrong undo")
                    };
                    assert_eq!(port, 7891);
                    assert_eq!(mask["test"], [true, false, false]);
                    Err(CommandError("restore failed".into()))
                },
            )
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("write failed") && error.contains("restore failed"),
            "{error}"
        );
    }

    #[test]
    fn bypass_only_tracking_after_restart_does_not_hide_other_owned_services() {
        let backend = MacSystemProxy::default();
        let wifi = "Wi-Fi".to_owned();
        let mut tracking = backend.tracking().unwrap();
        record_bypass(&mut tracking, [wifi.as_str()], &["local"]);
        assert!(tracking[&wifi].original.is_none());
        drop(tracking);
        let snapshot = ServiceProxySnapshot {
            proxy: OsProxySnapshot {
                http: ProxyEndpoint {
                    enabled: true,
                    host: "127.0.0.1".into(),
                    port: 17890,
                },
                ..Default::default()
            },
            ..Default::default()
        };
        let calls = Mutex::new(Vec::new());
        backend
            .change_services_with(
                (vec![wifi, "USB".to_owned()], HashMap::new()),
                17890,
                ServiceChange::Clear,
                &|_| Some(snapshot.clone()),
                &|args| {
                    calls.lock().unwrap().push(args[1].to_string());
                    Ok(())
                },
                &|_| panic!("unexpected rollback"),
            )
            .unwrap();
        let mut names = calls.into_inner().unwrap();
        names.sort();
        assert_eq!(names, ["USB", "Wi-Fi"]);
        assert!(backend.tracking().unwrap().is_empty());
    }

    #[test]
    fn service_conflict_aborts_all_writes_and_takeover_only_restores_unchanged_fields() {
        let backend = MacSystemProxy::default();
        let corporate = ServiceProxySnapshot {
            proxy: OsProxySnapshot {
                http: ProxyEndpoint {
                    enabled: true,
                    host: "corp.example".into(),
                    port: 8080,
                },
                auto_config: true,
                ..Default::default()
            },

            pac_url: "https://corp.example/pac".into(),
            bypass_domains: vec!["corp.example".into()],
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
        let original = tracking["Ethernet"].original.as_ref();
        let applied = tracking["Ethernet"].applied_bypass.as_deref();
        assert_eq!(original, Some(&corporate));
        let mut now = ServiceProxySnapshot {
            proxy: OsProxySnapshot {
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
                ..Default::default()
            },

            pac_url: corporate.pac_url,
            bypass_domains: DEFAULT_SYSTEM_PROXY_BYPASS
                .iter()
                .map(|item| (*item).to_owned())
                .collect(),
        };
        let follow = ServiceChange::Update(18890, None)
            .plan_owned(17890, "Ethernet", &now, original, applied);
        assert_eq!(
            follow,
            vec![vec!["-setwebproxy", "Ethernet", "127.0.0.1", "18890"]]
        );
        now.proxy.http.port = 18890;
        // Mixed ownership (active foreign HTTPS alongside our HTTP): only restore our HTTP
        // endpoint; do NOT re-enable saved PAC or overwrite bypass domains over the foreign proxy.
        let mixed_clear =
            ServiceChange::Clear.plan_owned(18890, "Ethernet", &now, original, applied);
        assert_eq!(
            mixed_clear,
            vec![vec!["-setwebproxy", "Ethernet", "corp.example", "8080"]]
        );
        // Full foreign takeover (zero endpoints owned by us) with untouched pac_url / bypass:
        // normal clear must emit zero OS mutations.
        let foreign_only = ServiceProxySnapshot {
            proxy: OsProxySnapshot {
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
                ..Default::default()
            },

            pac_url: now.pac_url.clone(),
            bypass_domains: now.bypass_domains.clone(),
        };
        assert!(
            ServiceChange::Clear
                .plan_owned(18890, "Ethernet", &foreign_only, original, applied)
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
            ServiceChange::Clear
                .plan_owned(18890, "Ethernet", &all_disabled, original, applied)
                .is_empty()
        );
        // Partial take_over write rollback (UndoTakeover) still restores PAC &
        // bypass even if no protocol endpoint had been written to our port yet.
        assert_eq!(
            ServiceChange::UndoTakeover(None).plan_owned(
                18890,
                "Ethernet",
                &all_disabled,
                original,
                applied
            ),
            vec![
                vec!["-setautoproxystate", "Ethernet", "on"],
                vec!["-setproxybypassdomains", "Ethernet", "corp.example"],
            ]
        );
        // Exclusively owned by us (no active foreign proxy): restores our endpoint, PAC, and bypass.
        now.proxy.https.enabled = false;
        let exclusive_clear =
            ServiceChange::Clear.plan_owned(18890, "Ethernet", &now, original, applied);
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
            ServiceChange::Clear.plan_owned(18890, "Ethernet", &now, original, applied),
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
            proxy: OsProxySnapshot {
                http: endpoint(17890),
                https: endpoint(18890),
                socks: endpoint(17890),
                ..Default::default()
            },

            ..Default::default()
        };
        let mut current = before.clone();
        current.proxy.http.port = 18890;
        let moved = HashMap::from([("Wi-Fi", before.proxy.owned_protocols(17890))]);
        let recorded = Mutex::new(Vec::new());
        MacSystemProxy::default()
            .change_services_with(
                (
                    vec!["Wi-Fi".into()],
                    HashMap::from([("Wi-Fi".into(), current)]),
                ),
                17890,
                ServiceChange::UndoMove(18890, &moved, None),
                &|_| None,
                &|cmd| {
                    recorded.lock().unwrap().push(capture(cmd));
                    Ok(())
                },
                &|_| panic!("unexpected nested rollback"),
            )
            .unwrap();
        let commands = recorded.into_inner().unwrap();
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
        let cmds = MacSystemProxy::plan_set_commands(
            "Wi-Fi",
            "127.0.0.1",
            17890,
            DEFAULT_SYSTEM_PROXY_BYPASS,
            None,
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
        assert!(wifi.proxy.http.enabled);
        assert_eq!(wifi.proxy.http.host, "127.0.0.1");
        assert_eq!(wifi.proxy.http.port, 17890);
        assert!(!wifi.proxy.https.enabled);
        assert!(wifi.proxy.socks.enabled);
        assert!(wifi.proxy.auto_config);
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

        let ep = ProxyEndpoint {
            enabled: true,
            host: "127.0.0.1".into(),
            port: 17890,
        };
        let matching = ServiceProxySnapshot {
            proxy: OsProxySnapshot {
                http: ep.clone(),
                https: ep.clone(),
                socks: ep,
                auto_config: false,
            },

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
            proxy: OsProxySnapshot {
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
            },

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
            set_cmds.iter().map(|c| c[0].as_ref()).collect::<Vec<_>>(),
            vec![
                "-setwebproxy",
                "-setsecurewebproxy",
                "-setsocksfirewallproxy"
            ]
        );
        assert!(
            ServiceChange::Clear
                .plan_owned(17890, "Wi-Fi", &off_same_bypass, None, None)
                .is_empty(),
            "already-off service must skip all clear commands"
        );

        // Partial PAC + mismatched HTTPS + mismatched bypass -> PAC off MUST remain first.
        let partial_pac = ServiceProxySnapshot {
            proxy: OsProxySnapshot {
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
            },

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
            pac_cmds.iter().map(|c| c[0].as_ref()).collect::<Vec<_>>(),
            vec![
                "-setautoproxystate",
                "-setsecurewebproxy",
                "-setproxybypassdomains",
            ]
        );

        let clear_partial =
            ServiceChange::Clear.plan_owned(17890, "Wi-Fi", &partial_pac, None, None);
        assert_eq!(
            clear_partial
                .iter()
                .map(|c| c[0].as_ref())
                .collect::<Vec<_>>(),
            vec!["-setwebproxystate", "-setsocksfirewallproxystate"]
        );
    }

    #[test]
    fn clear_preserves_foreign_services_and_other_loopback_ports() {
        let mut snapshot = ServiceProxySnapshot {
            proxy: OsProxySnapshot {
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
            },

            ..Default::default()
        };
        assert!(
            ServiceChange::Clear
                .plan_owned(17890, "Ethernet", &snapshot, None, None)
                .is_empty()
        );
        snapshot.proxy.socks = ProxyEndpoint {
            enabled: true,
            host: "localhost".into(),
            port: 17890,
        };
        assert_eq!(
            ServiceChange::Clear.plan_owned(17890, "Wi-Fi", &snapshot, None, None),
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
                .entry(args[1].to_string())
                .or_default()
                .push(args[0].to_string());
            Ok(())
        })
        .expect("parallel plans succeed");

        let recorded = log.lock().expect("lock log");
        assert_eq!(recorded["Wi-Fi"], vec!["step1", "step2"]);
        assert_eq!(recorded["USB LAN"], vec!["step1", "step2"]);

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
        assert_eq!(parsed["Wi-Fi"].proxy.http.host, "127.0.0.1");
        assert_eq!(parsed["Wi-Fi"].proxy.http.port, 17890);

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
                        proxy: OsProxySnapshot {
                            http: foreign_ep.clone(),
                            https: foreign_ep.clone(),
                            socks: foreign_ep.clone(),
                            ..Default::default()
                        },

                        ..Default::default()
                    },
                ),
                (
                    "USB LAN".to_string(),
                    ServiceProxySnapshot {
                        proxy: OsProxySnapshot {
                            http: our_ep.clone(),
                            https: our_ep.clone(),
                            socks: our_ep.clone(),
                            ..Default::default()
                        },

                        ..Default::default()
                    },
                ),
            ])
        };

        let clear_cmds: Mutex<Vec<Vec<String>>> = Mutex::new(Vec::new());
        backend
            .change_services_with(
                (vec!["Wi-Fi".into(), "USB LAN".into()], make_snapshots()),
                17890,
                ServiceChange::Clear,
                &|_| None,
                &|args| {
                    clear_cmds.lock().unwrap().push(capture(args));
                    Ok(())
                },
                &|_| Ok(()),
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
                (vec!["Wi-Fi".into(), "USB LAN".into()], make_snapshots()),
                17890,
                ServiceChange::Update(18890, None),
                &|_| None,
                &|args| {
                    follow_cmds.lock().unwrap().push(capture(args));
                    Ok(())
                },
                &|_| Ok(()),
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
                (vec!["Wi-Fi".into(), "Ethernet".into()], HashMap::new()),
                17890,
                ServiceChange::Clear,
                &|svc| match svc {
                    "Wi-Fi" => Some(ServiceProxySnapshot {
                        proxy: OsProxySnapshot {
                            http: ours.clone(),
                            https: foreign_corp.clone(),
                            socks: ours.clone(),
                            ..Default::default()
                        },

                        ..Default::default()
                    }),
                    "Ethernet" => Some(ServiceProxySnapshot {
                        proxy: OsProxySnapshot {
                            http: foreign_corp.clone(),
                            https: foreign_corp.clone(),
                            socks: foreign_corp.clone(),
                            ..Default::default()
                        },

                        ..Default::default()
                    }),
                    _ => None,
                },
                &|args| {
                    cmds.lock().unwrap().push(capture(args));
                    Ok(())
                },
                &|_| Ok(()),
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
        let empty_set = MacSystemProxy::plan_set_commands("Wi-Fi", "127.0.0.1", 17890, &[], None);
        assert_eq!(
            empty_set[4],
            vec!["-setproxybypassdomains", "Wi-Fi", "Empty"]
        );

        let cur_non_empty = ServiceProxySnapshot {
            proxy: OsProxySnapshot {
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
            },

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
            proxy: OsProxySnapshot {
                http: ProxyEndpoint {
                    enabled: true,
                    host: "corp.example".into(),
                    port: 8080,
                },
                ..Default::default()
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
            proxy: OsProxySnapshot {
                http: our_ep.clone(),
                https: our_ep.clone(),
                socks: our_ep,
                ..Default::default()
            },

            bypass_domains: vec!["127.0.0.1".into(), "localhost".into()],
            ..Default::default()
        };

        // Hot-update bypass to a new custom list (no proxy endpoint commands should be emitted).
        let hot_cmds: Mutex<Vec<Vec<String>>> = Mutex::new(Vec::new());
        backend
            .change_services_with(
                (
                    vec!["Wi-Fi".into()],
                    HashMap::from([("Wi-Fi".into(), live_wifi.clone())]),
                ),
                17890,
                ServiceChange::Update(17890, Some(&["127.0.0.1", "api.dev.test"])),
                &|_| None,
                &|args| {
                    hot_cmds.lock().unwrap().push(capture(args));
                    Ok(())
                },
                &|_| panic!("bypass-only update must not invoke port-follow teardown rollback"),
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
                (
                    vec!["Wi-Fi".into()],
                    HashMap::from([("Wi-Fi".into(), live_wifi.clone())]),
                ),
                17890,
                ServiceChange::Update(17890, Some(&[])),
                &|_| None,
                &|args| {
                    empty_cmds.lock().unwrap().push(capture(args));
                    Ok(())
                },
                &|_| panic!("unexpected rollback"),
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
            backend.tracking.lock().unwrap()["Wi-Fi"].original.as_ref(),
            Some(&corporate)
        );
        live_wifi.bypass_domains = vec!["only.dev.test".into()];

        // Turning off system proxy restores original corporate proxy & bypass list.
        let clear_cmds: Mutex<Vec<Vec<String>>> = Mutex::new(Vec::new());
        backend
            .change_services_with(
                (
                    vec!["Wi-Fi".into()],
                    HashMap::from([("Wi-Fi".into(), live_wifi)]),
                ),
                17890,
                ServiceChange::Clear,
                &|_| None,
                &|args| {
                    clear_cmds.lock().unwrap().push(capture(args));
                    Ok(())
                },
                &|_| Ok(()),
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
                    proxy: OsProxySnapshot {
                        http: ours_endpoint(17890),
                        https: ours_endpoint(17890),
                        socks: ours_endpoint(17890),
                        ..Default::default()
                    },

                    bypass_domains: vec!["127.0.0.1".into(), "old.test".into()],
                    ..Default::default()
                },
            ),
            (
                "USB LAN".into(),
                ServiceProxySnapshot {
                    proxy: OsProxySnapshot {
                        http: ours_endpoint(17890),
                        https: ours_endpoint(17890),
                        socks: ours_endpoint(17890),
                        ..Default::default()
                    },

                    bypass_domains: vec!["127.0.0.1".into(), "old.test".into()],
                    ..Default::default()
                },
            ),
        ]);
        let rollback_cmds: Mutex<Vec<Vec<String>>> = Mutex::new(Vec::new());
        let new_bypass = ["127.0.0.1", "new.test"];
        let err = backend
            .change_services_with(
                (vec!["Wi-Fi".into(), "USB LAN".into()], live_before_move),
                17890,
                ServiceChange::Update(17891, Some(&new_bypass)),
                &|_| None,
                &|args| {
                    if args.get(1).map(Cow::as_ref) == Some("USB LAN") {
                        Err(SystemProxyError::Command("USB LAN write failed".into()))
                    } else {
                        Ok(())
                    }
                },
                &|undo| {
                    let ServiceChange::UndoMove(port, _, bypass) = undo else {
                        panic!("wrong undo")
                    };
                    assert_eq!(bypass, Some(new_bypass.as_slice()));
                    let after_partial = HashMap::from([
                        (
                            "Wi-Fi".into(),
                            ServiceProxySnapshot {
                                proxy: OsProxySnapshot {
                                    http: ours_endpoint(port),
                                    https: ours_endpoint(port),
                                    socks: ours_endpoint(port),
                                    ..Default::default()
                                },

                                bypass_domains: vec!["127.0.0.1".into(), "new.test".into()],
                                ..Default::default()
                            },
                        ),
                        (
                            "USB LAN".into(),
                            ServiceProxySnapshot {
                                proxy: OsProxySnapshot {
                                    http: ours_endpoint(17890),
                                    https: ours_endpoint(17890),
                                    socks: ours_endpoint(17890),
                                    ..Default::default()
                                },

                                bypass_domains: vec!["127.0.0.1".into(), "old.test".into()],
                                ..Default::default()
                            },
                        ),
                    ]);
                    backend.change_services_with(
                        (vec!["Wi-Fi".into(), "USB LAN".into()], after_partial),
                        17890,
                        undo,
                        &|_| None,
                        &|args| {
                            rollback_cmds.lock().unwrap().push(capture(args));
                            Ok(())
                        },
                        &|_| Ok(()),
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
            proxy: OsProxySnapshot {
                http: ours_endpoint(17890),
                https: ours_endpoint(17890),
                socks: ours_endpoint(17890),
                ..Default::default()
            },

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
                        if args.first().map(Cow::as_ref) == Some("-setproxybypassdomains") {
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
                (
                    vec!["Wi-Fi".into()],
                    HashMap::from([("Wi-Fi".into(), wifi_at_v1)]),
                ),
                17890,
                ServiceChange::UndoTakeover(Some(&v2)),
                &|_| None,
                &|args| {
                    takeover_rb_cmds.lock().unwrap().push(capture(args));
                    Ok(())
                },
                &|_| Ok(()),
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

    #[test]
    fn failed_services_all_retry_in_order_even_after_persistent_failure() {
        let calls = Mutex::new(Vec::new());
        let plans = ["A", "B", "C"]
            .into_iter()
            .map(|name| vec![vec![name.into()]])
            .collect();
        let result = execute_service_command_plans(plans, &|args| {
            let name = &args[0];
            calls.lock().unwrap().push(name.to_string());
            if name == "B" {
                Ok(())
            } else {
                Err(SystemProxyError::Command(name.to_string()))
            }
        });
        assert!(matches!(result, Err(SystemProxyError::Command(name)) if name=="A"));
        let calls = calls.into_inner().unwrap();
        assert_eq!(calls.len(), 5);
        assert_eq!(&calls[3..], ["A", "C"]);
        assert_eq!(calls.iter().filter(|s| *s == "B").count(), 1);
    }

    #[test]
    fn missing_snapshot_reverts_only_exclusive_bypass_and_keeps_tracking_for_retry() {
        let backend = MacSystemProxy::default();
        let names = ["known", "mixed", "unchanged", "missing"].map(String::from);
        let initial = names
            .iter()
            .map(|name| (name.clone(), ServiceProxySnapshot::default()))
            .collect();
        backend
            .apply_services(initial, "127.0.0.1", 7890, &["old"], true, &|_| Ok(()))
            .unwrap();
        let mut known = ServiceProxySnapshot::default();
        known.proxy.http = ProxyEndpoint {
            host: "localhost".into(),
            enabled: true,
            port: 7890,
        };
        known.bypass_domains.push("old".into());
        let mut unchanged = known.clone();
        unchanged.bypass_domains = vec!["new".into()];
        let mut mixed = known.clone();
        mixed.proxy.https = ProxyEndpoint {
            host: "external".into(),
            enabled: true,
            port: 8080,
        };
        let recorded = Mutex::new(Vec::new());
        let err = backend
            .change_services_with(
                (
                    names.to_vec(),
                    HashMap::from([
                        ("known".into(), known),
                        ("mixed".into(), mixed),
                        ("unchanged".into(), unchanged),
                    ]),
                ),
                7890,
                ServiceChange::Update(7890, Some(&["new"])),
                &|name| {
                    assert_eq!(name, "missing");
                    None
                },
                &|args| {
                    recorded.lock().unwrap().push(capture(args));
                    Ok(())
                },
                &|_| panic!("unexpected port rollback"),
            )
            .unwrap_err();
        assert!(err.to_string().contains("已撤销绕过列表更新"));
        assert_eq!(
            recorded.into_inner().unwrap(),
            [
                ["-setproxybypassdomains", "known", "new"],
                ["-setproxybypassdomains", "known", "old"]
            ]
        );
        let tracking = backend.tracking().unwrap();
        for name in names {
            assert!(tracking[&name].original.is_some());
            assert_eq!(tracking[&name].applied_bypass.as_deref().unwrap(), ["old"]);
        }
    }

    #[test]
    fn bypass_failure_reports_both_write_and_restore_errors() {
        let mut snapshot = ServiceProxySnapshot::default();
        snapshot.proxy.http = ProxyEndpoint {
            enabled: true,
            host: "localhost".into(),
            port: 17890,
        };
        snapshot.bypass_domains.push("original".into());
        let error = MacSystemProxy::default()
            .change_services_with(
                (
                    vec!["Wi-Fi".into()],
                    HashMap::from([("Wi-Fi".into(), snapshot)]),
                ),
                17890,
                ServiceChange::Update(17890, Some(&["updated"])),
                &|_| None,
                &|args| Err(SystemProxyError::Command(args[2].to_string())),
                &|_| panic!("unexpected port rollback"),
            )
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("updated") && error.contains("original"),
            "{error}"
        );
    }
}
