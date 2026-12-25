//! Subscription whitelist config builder and direct subscription fetcher.
//!
//! Only `proxies`, `proxy-groups`, `proxy-providers`, `rules`, `rule-providers`, `sub-rules`,
//! plus sanitized `dns` / `hosts` under `DnsConfigStrategy::Subscription`, are taken from
//! subscription YAML; Meowoo owns every other runtime key.

use std::collections::{BTreeMap, HashSet};
use std::error::Error as StdError;
use std::io::ErrorKind as IoErrorKind;
use std::net::{IpAddr, SocketAddr};
use std::path::{Component, Path};
use std::time::{Duration, UNIX_EPOCH};

use futures_util::StreamExt as _;
use meowoo_helper_proto::config_policy::RESERVED_HOME_FILENAMES;
use meowoo_helper_proto::{
    ALLOWED_LAN_SOURCES, MAX_HOSTS_ENTRIES, MAX_HOSTS_VALUES_PER_ENTRY, SAFE_SUBSCRIPTION_DNS_KEYS,
    parse_yaml_no_duplicate_keys, sanitize_hosts_map, sanitize_providers_section,
    validate_delay_probe_url, validate_dns_listen, validate_proxy_entry,
};
use meowoo_model::format::{redact_subscription_url, redact_urls_in_text};
use meowoo_model::{
    AppSettings, DEFAULT_DNS_UPSTREAM, DnsConfigStrategy, OutboundMode, ResolvedRules, RuleOverlay,
    SystemHostsSnapshot, hosts_pattern_matches_domain, rule_overlay::apply_meow_rule_overlay,
};
use serde_json::{Map, Value, json};
use thiserror::Error;

const DEFAULT_BOOTSTRAP_RULE: &str = "MATCH,节点选择";
/// Hard byte cap on remote subscription HTTP responses (16 MiB) to prevent OOM on hostile feeds.
pub const MAX_SUBSCRIPTION_BODY_BYTES: usize = 16 * 1024 * 1024;

const SUBSCRIPTION_WHITELIST: &[&str] = &[
    "proxies",
    "proxy-groups",
    "proxy-providers",
    "rules",
    "rule-providers",
    "sub-rules",
];

/// Classified failure cause for subscription HTTP downloads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum DownloadErrorKind {
    ClientInit,
    InvalidUrl,
    Timeout,
    DnsLookup,
    ConnectionRefused,
    Tls,
    Connection,
    HttpStatus(u16),
    Redirect,
    ResponseBody,
    Other,
}

#[derive(Debug, Error)]
pub enum ConfigGenError {
    #[error("{0}")]
    YamlParse(String),
    #[error("YAML serialize error: {0}")]
    YamlSerialize(String),
    #[error("subscription root must be a YAML mapping")]
    NotAMapping,
    #[error("subscription notices leave no usable proxies in the profile or a group")]
    NoticesOnly,
    #[error("subscription download from {host} failed ({kind:?}): {reason}")]
    DownloadFailed {
        host: String,
        kind: DownloadErrorKind,
        reason: String,
    },
}

impl ConfigGenError {
    /// Returns a concise, user-facing Chinese explanation suitable for default display.
    #[must_use]
    pub fn user_summary_zh(&self) -> String {
        match self {
            Self::NoticesOnly => "过滤流量或到期提示后，订阅或策略组没有可用节点。".into(),
            Self::YamlParse(_) => "订阅配置 YAML 格式有误，请检查订阅内容是否正确。".into(),
            Self::YamlSerialize(_) => "生成运行配置时发生序列化错误，请稍后重试。".into(),
            Self::NotAMapping => {
                "订阅内容格式不受支持，仅支持 Clash / mihomo YAML 或常见节点链接。".into()
            }
            Self::DownloadFailed { host, kind, .. } => format_download_kind_zh(host, *kind),
        }
    }

    /// Returns a redacted technical diagnostic string suitable for expandable "详情" panels and clipboard copy.
    #[must_use]
    pub fn diagnostic_detail(&self) -> String {
        match self {
            Self::DownloadFailed { host, kind, reason } => format!(
                "target: {host}\nkind: {kind:?}\nerror: {}",
                redact_urls_in_text(reason)
            ),
            Self::YamlParse(_) | Self::YamlSerialize(_) | Self::NotAMapping | Self::NoticesOnly => {
                redact_urls_in_text(&self.to_string())
            }
        }
    }
}

pub(crate) fn format_download_kind_zh(target: &str, kind: DownloadErrorKind) -> String {
    match kind {
        DownloadErrorKind::ClientInit => "初始化网络下载客户端失败，请稍后重试。".into(),
        DownloadErrorKind::InvalidUrl => "订阅链接格式无效，请检查后重新输入。".into(),
        DownloadErrorKind::Timeout => {
            format!("连接订阅服务器（{target}）超时，请检查网络连接或稍后重试。")
        }
        DownloadErrorKind::DnsLookup => {
            format!("无法解析订阅域名（{target}），请检查订阅链接是否正确以及当前 DNS 设置。")
        }
        DownloadErrorKind::ConnectionRefused => {
            format!("无法连接到订阅服务器（{target}），目标地址拒绝连接，请检查链接或服务状态。")
        }
        DownloadErrorKind::Tls => {
            format!("与订阅服务器（{target}）建立安全连接（TLS）失败，请检查系统时间或证书配置。")
        }
        DownloadErrorKind::Connection => {
            format!("无法连接到订阅服务器（{target}），请检查网络连接后重试。")
        }
        DownloadErrorKind::HttpStatus(code @ (401 | 403)) => {
            format!(
                "订阅服务器（{target}）拒绝访问（HTTP {code}），请检查订阅链接是否有效或已过期。"
            )
        }
        DownloadErrorKind::HttpStatus(404) => {
            format!("订阅地址不存在（HTTP 404，{target}），请核对订阅链接是否正确。")
        }
        DownloadErrorKind::HttpStatus(429) => {
            format!("订阅服务器（{target}）请求过于频繁（HTTP 429），请稍后再试。")
        }
        DownloadErrorKind::HttpStatus(code @ 400..=499) => {
            format!("订阅请求被服务器拒绝（HTTP {code}，{target}），请检查订阅链接是否有效。")
        }
        DownloadErrorKind::HttpStatus(code @ 500..=599) => {
            format!("订阅服务器暂时不可用（HTTP {code}，{target}），请稍后重试。")
        }
        DownloadErrorKind::HttpStatus(code) => {
            format!("订阅服务器返回异常状态（HTTP {code}，{target}），请稍后重试。")
        }
        DownloadErrorKind::Redirect => {
            format!("订阅地址（{target}）重定向异常，请检查订阅链接是否有效。")
        }
        DownloadErrorKind::ResponseBody => {
            format!("读取订阅服务器（{target}）返回内容失败，请检查网络连接后重试。")
        }
        DownloadErrorKind::Other => {
            format!("下载订阅失败（{target}），请检查链接或网络连接后重试。")
        }
    }
}

pub(crate) fn classify_reqwest_error(err: &reqwest::Error) -> DownloadErrorKind {
    if err.is_timeout() {
        return DownloadErrorKind::Timeout;
    }
    if err.is_redirect() {
        return DownloadErrorKind::Redirect;
    }
    if err.is_builder() {
        return DownloadErrorKind::InvalidUrl;
    }
    if let Some(status) = err.status() {
        return DownloadErrorKind::HttpStatus(status.as_u16());
    }

    let mut io_refused = false;
    let mut io_timeout = false;
    let mut chain_lower = String::new();
    let mut current: Option<&(dyn StdError + 'static)> = Some(err);
    while let Some(source) = current {
        if let Some(io_err) = source.downcast_ref::<std::io::Error>() {
            match io_err.kind() {
                IoErrorKind::ConnectionRefused => io_refused = true,
                IoErrorKind::TimedOut => io_timeout = true,
                _ => {}
            }
        }
        if !chain_lower.is_empty() {
            chain_lower.push('\n');
        }
        // Strip embedded URLs before keyword matching so query/path words like `?timeout=` or `tls`
        // never pollute error classification.
        chain_lower.push_str(&redact_urls_in_text(&source.to_string()).to_ascii_lowercase());
        current = source.source();
    }

    if io_timeout || chain_lower.contains("timed out") || chain_lower.contains("timeout") {
        return DownloadErrorKind::Timeout;
    }
    if io_refused || chain_lower.contains("connection refused") {
        return DownloadErrorKind::ConnectionRefused;
    }
    if is_dns_error_text(&chain_lower) {
        return DownloadErrorKind::DnsLookup;
    }
    if is_tls_error_text(&chain_lower) {
        return DownloadErrorKind::Tls;
    }
    if err.is_body() || err.is_decode() {
        return DownloadErrorKind::ResponseBody;
    }
    if err.is_connect() || is_connection_error_text(&chain_lower) {
        return DownloadErrorKind::Connection;
    }
    DownloadErrorKind::Other
}

fn is_connection_error_text(lower: &str) -> bool {
    [
        "connection closed before message completed",
        "connection reset",
        "broken pipe",
        "unexpected eof",
        "network is unreachable",
        "host is unreachable",
        "tcp connect error",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn is_dns_error_text(lower: &str) -> bool {
    [
        "dns error",
        "failed to lookup address information",
        "nodename nor servname",
        "name or service not known",
        "no such host",
        "temporary failure in name resolution",
        "lookup address",
        "resolve dns",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn is_tls_error_text(lower: &str) -> bool {
    [
        "certificate",
        "invalid peer certificate",
        "unknown issuer",
        "tls",
        "ssl",
        "handshake",
        "rustls",
        "webpki",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

pub(crate) fn format_reqwest_diagnostic(err: &reqwest::Error) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut current: Option<&(dyn StdError + 'static)> = Some(err);
    while let Some(source) = current {
        let msg = redact_urls_in_text(&source.to_string());
        if !msg.is_empty() && parts.last().map(String::as_str) != Some(msg.as_str()) {
            parts.push(msg);
        }
        current = source.source();
    }
    if parts.is_empty() {
        "unknown HTTP client error".into()
    } else {
        parts.join(": ")
    }
}

fn parse_subscription_map(
    subscription_yaml: Option<&str>,
) -> Result<Option<Map<String, Value>>, ConfigGenError> {
    let Some(raw_yaml) = subscription_yaml else {
        return Ok(None);
    };
    let clean_yaml = raw_yaml.strip_prefix('\u{feff}').unwrap_or(raw_yaml);
    let parsed: Value =
        parse_yaml_no_duplicate_keys(clean_yaml).map_err(ConfigGenError::YamlParse)?;
    let Value::Object(map) = parsed else {
        return Err(ConfigGenError::NotAMapping);
    };
    Ok(Some(map))
}

struct SubscriptionRules {
    base: Vec<String>,
    providers: Option<Map<String, Value>>,
}

impl SubscriptionRules {
    fn from_map(map: Option<&Map<String, Value>>) -> Self {
        let (providers, removed) = map
            .and_then(|m| m.get("rule-providers"))
            .map(|value| sanitize_subscription_providers(value, "rule-providers"))
            .unwrap_or_default();
        let mut base: Vec<String> = match map.and_then(|m| m.get("rules")) {
            Some(Value::Array(arr)) => arr
                .iter()
                .filter_map(Value::as_str)
                .filter(|rule| {
                    removed.is_empty() || !rule_references_dropped_provider(rule, &removed)
                })
                .map(str::to_owned)
                .collect(),
            _ => vec![DEFAULT_BOOTSTRAP_RULE.into()],
        };
        if !removed.is_empty() && base.is_empty() {
            base.push(DEFAULT_BOOTSTRAP_RULE.into());
        }
        Self { base, providers }
    }

    fn resolve(
        &self,
        overlay: Option<&RuleOverlay>,
        system_hosts: &SystemHostsSnapshot,
    ) -> ResolvedRules {
        apply_meow_rule_overlay(&self.base, overlay).with_prefix_rules(system_hosts.direct_rules())
    }
}

/// Returns the base rules used for online edits, after dropping references to rejected providers.
pub fn extract_base_rules(subscription_yaml: Option<&str>) -> Result<Vec<String>, ConfigGenError> {
    let map = parse_subscription_map(subscription_yaml)?;
    Ok(SubscriptionRules::from_map(map.as_ref()).base)
}

/// Resolves the merged runtime rule list (and disabled flags) for a subscription + optional overlay.
pub fn resolve_runtime_rules(
    subscription_yaml: Option<&str>,
    overlay: Option<&RuleOverlay>,
) -> Result<ResolvedRules, ConfigGenError> {
    resolve_runtime_rules_with_system_hosts(
        subscription_yaml,
        overlay,
        &SystemHostsSnapshot::default(),
    )
}

/// Resolves the merged runtime rule list preceded by highest-priority `/etc/hosts` `DIRECT` rules.
pub fn resolve_runtime_rules_with_system_hosts(
    subscription_yaml: Option<&str>,
    overlay: Option<&RuleOverlay>,
    system_hosts: &SystemHostsSnapshot,
) -> Result<ResolvedRules, ConfigGenError> {
    let map = parse_subscription_map(subscription_yaml)?;
    Ok(SubscriptionRules::from_map(map.as_ref()).resolve(overlay, system_hosts))
}

/// Builds a complete runtime `config.yaml` combining user settings (including the active scope's
/// `RuleOverlay`) with a whitelisted subscription.
///
/// When `subscription_yaml` is `None`, builds a clean offline bootstrap config (`DIRECT` + `节点选择`).
pub fn build_runtime_config(
    settings: &AppSettings,
    mode: OutboundMode,
    tun_enabled: bool,
    subscription_yaml: Option<&str>,
) -> Result<String, ConfigGenError> {
    build_runtime_config_with_system_hosts(
        settings,
        mode,
        tun_enabled,
        subscription_yaml,
        &SystemHostsSnapshot::default(),
    )
}

/// Builds a complete runtime `config.yaml` combining user settings, active `RuleOverlay`, a
/// whitelisted subscription, and parsed system `/etc/hosts` entries.
pub fn build_runtime_config_with_system_hosts(
    settings: &AppSettings,
    mode: OutboundMode,
    tun_enabled: bool,
    subscription_yaml: Option<&str>,
    system_hosts: &SystemHostsSnapshot,
) -> Result<String, ConfigGenError> {
    render_config(
        settings,
        mode,
        tun_enabled,
        subscription_yaml,
        settings.active_rule_overlay(),
        system_hosts,
        settings
            .active_subscription_id
            .as_ref()
            .and_then(|id| settings.dialer_overrides.get(id)),
    )
}

const DNS_SERVER_LIST_KEYS: &[&str] = &[
    "proxy-server-nameserver",
    "nameserver",
    "direct-nameserver",
    "default-nameserver",
    "fallback",
];

fn build_override_dns_block(settings: &AppSettings) -> Value {
    let mut nameservers: Vec<String> = Vec::with_capacity(2);
    let primary = settings.dns_upstream.trim();
    if !primary.is_empty() {
        nameservers.push(primary.to_string());
    }
    if !nameservers.iter().any(|ns| ns == DEFAULT_DNS_UPSTREAM) {
        nameservers.push(DEFAULT_DNS_UPSTREAM.to_string());
    }
    json!({
        "enable": true,
        "enhanced-mode": settings.dns_mode.as_yaml_str(),
        "fake-ip-range": "198.18.0.1/16",
        "default-nameserver": ["223.5.5.5", "119.29.29.29"],
        "nameserver": nameservers,
        "use-hosts": true,
        "use-system-hosts": true,
        "fake-ip-filter": [
            "*.lan",
            "*.local",
            "localhost.ptlogin2.qq.com",
            "time.*.com",
            "ntp.*.com"
        ]
    })
}

enum DnsListenResolution {
    Keep(String),
    Strip { stripped_port: Option<u16> },
}

fn parse_strict_port(raw: &str) -> Option<u16> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse().ok()
}

fn resolve_subscription_dns_listen(raw: &str) -> DnsListenResolution {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return DnsListenResolution::Strip {
            stripped_port: None,
        };
    }
    if validate_dns_listen(trimmed).is_ok() {
        return DnsListenResolution::Keep(trimmed.to_string());
    }
    if let Ok(addr) = trimmed.parse::<SocketAddr>() {
        let port = addr.port();
        if addr.ip().is_unspecified() {
            if port >= 1024 {
                let rewritten = match addr {
                    SocketAddr::V4(_) => format!("127.0.0.1:{port}"),
                    SocketAddr::V6(_) => format!("[::1]:{port}"),
                };
                return DnsListenResolution::Keep(rewritten);
            }
            return DnsListenResolution::Strip {
                stripped_port: Some(port),
            };
        }
        if addr.ip().is_loopback() {
            return DnsListenResolution::Strip {
                stripped_port: Some(port),
            };
        }
        return DnsListenResolution::Strip {
            stripped_port: None,
        };
    }
    if let Some((host, port_str)) = trimmed.rsplit_once(':')
        && let Some(port) = parse_strict_port(port_str)
    {
        if host.is_empty() || host.eq_ignore_ascii_case("localhost") || host == "0.0.0.0" {
            if port >= 1024 {
                return DnsListenResolution::Keep(format!("127.0.0.1:{port}"));
            }
            return DnsListenResolution::Strip {
                stripped_port: Some(port),
            };
        }
        if host == "::" || host == "::1" {
            if port >= 1024 {
                return DnsListenResolution::Keep(format!("[::1]:{port}"));
            }
            return DnsListenResolution::Strip {
                stripped_port: Some(port),
            };
        }
    }
    DnsListenResolution::Strip {
        stripped_port: None,
    }
}

fn is_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn nameserver_targets_loopback_port(entry: &str, stripped_port: u16) -> bool {
    let trimmed = entry.trim();
    let before_frag = trimmed.split('#').next().unwrap_or(trimmed);
    let (default_port, rest) = if let Some((scheme, after_scheme)) = before_frag.split_once("://") {
        let port = match scheme.to_ascii_lowercase().as_str() {
            "udp" | "tcp" => Some(53),
            "tls" | "quic" => Some(853),
            "https" | "h3" => Some(443),
            "http" => Some(80),
            _ => None,
        };
        (port, after_scheme)
    } else {
        (Some(53), before_frag)
    };
    let authority = rest.split(['/', '?']).next().unwrap_or(rest);
    if authority.is_empty() {
        return false;
    }
    if let Ok(sock) = authority.parse::<SocketAddr>() {
        return sock.ip().is_loopback() && sock.port() == stripped_port;
    }
    if let Ok(ip) = authority.parse::<IpAddr>() {
        return ip.is_loopback() && default_port == Some(stripped_port);
    }
    if let Some(after_bracket) = authority.strip_prefix('[') {
        let Some((host_inner, tail)) = after_bracket.split_once(']') else {
            return false;
        };
        if !is_loopback_host(host_inner) {
            return false;
        }
        if tail.is_empty() {
            return default_port == Some(stripped_port);
        }
        return tail
            .strip_prefix(':')
            .and_then(parse_strict_port)
            .is_some_and(|p| p == stripped_port);
    }
    if let Some((host, port_str)) = authority.rsplit_once(':')
        && let Some(port) = parse_strict_port(port_str)
    {
        return is_loopback_host(host) && port == stripped_port;
    }
    is_loopback_host(authority) && default_port == Some(stripped_port)
}

fn prune_dangling_loopback_nameservers(clean: &mut Map<String, Value>, stripped_port: u16) {
    for &key in DNS_SERVER_LIST_KEYS {
        match clean.get_mut(key) {
            Some(Value::Array(arr)) => {
                arr.retain(|item| {
                    !item
                        .as_str()
                        .is_some_and(|s| nameserver_targets_loopback_port(s, stripped_port))
                });
                if arr.is_empty() {
                    clean.remove(key);
                }
            }
            Some(Value::String(s)) if nameserver_targets_loopback_port(s, stripped_port) => {
                clean.remove(key);
            }
            _ => {}
        }
    }
}

fn has_non_empty_nameserver(dns: &Map<String, Value>) -> bool {
    dns.get("nameserver")
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter()
                .any(|v| v.as_str().is_some_and(|s| !s.trim().is_empty()))
        })
}

fn build_subscription_dns_block(
    sub_dns: &Map<String, Value>,
    tun_enabled: bool,
    mixed_port: u16,
) -> Option<Value> {
    let mut clean: Map<String, Value> = Map::new();
    for &key in SAFE_SUBSCRIPTION_DNS_KEYS {
        if let Some(val) = sub_dns.get(key)
            && !val.is_null()
        {
            clean.insert(key.into(), val.clone());
        }
    }
    if let Some(listen_raw) = sub_dns.get("listen").and_then(Value::as_str) {
        match resolve_subscription_dns_listen(listen_raw) {
            DnsListenResolution::Keep(addr) => {
                let conflicts_with_mixed = addr
                    .parse::<SocketAddr>()
                    .is_ok_and(|sock| sock.port() == mixed_port);
                if conflicts_with_mixed {
                    prune_dangling_loopback_nameservers(&mut clean, mixed_port);
                } else {
                    clean.insert("listen".into(), Value::String(addr));
                }
            }
            DnsListenResolution::Strip { stripped_port } => {
                if let Some(port) = stripped_port {
                    prune_dangling_loopback_nameservers(&mut clean, port);
                }
            }
        }
    }
    if clean.is_empty() {
        return None;
    }
    if tun_enabled {
        clean.insert("enable".into(), json!(true));
    }
    let dns_enabled = clean
        .get("enable")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if dns_enabled {
        if !has_non_empty_nameserver(&clean) {
            return None;
        }
        clean.insert("use-hosts".into(), json!(true));
        clean.insert("use-system-hosts".into(), json!(true));
    }
    Some(Value::Object(clean))
}

fn hosts_value_from_ips(ips: &[String]) -> Option<Value> {
    match ips {
        [] => None,
        [single] => Some(Value::String(single.clone())),
        many => Some(Value::Array(
            many.iter()
                .take(MAX_HOSTS_VALUES_PER_ENTRY)
                .cloned()
                .map(Value::String)
                .collect(),
        )),
    }
}

fn is_wildcard_hosts_key(key: &str) -> bool {
    key.starts_with("*.") || key.starts_with("+.") || key.starts_with('.') || key.contains('*')
}

/// Ensures `/etc/hosts` takes priority over subscription YAML `hosts:` for every exact collision
/// or wildcard-shadowed entry without exceeding [`MAX_HOSTS_ENTRIES`]. Non-colliding `/etc/hosts`
/// domains remain handled directly by `meow-rs`'s native `SystemHosts` watcher.
fn apply_system_hosts_overrides(
    clean_hosts: &mut Map<String, Value>,
    system_hosts: &SystemHostsSnapshot,
) {
    if system_hosts.entries.is_empty() || clean_hosts.is_empty() {
        return;
    }

    let sub_keys: Vec<String> = clean_hosts.keys().cloned().collect();
    let mut protected: HashSet<String> = HashSet::new();

    for (host, ips) in &system_hosts.entries {
        let Some(value) = hosts_value_from_ips(ips) else {
            continue;
        };
        let exact_collisions: Vec<String> = sub_keys
            .iter()
            .filter(|k| k.trim().trim_end_matches('.').eq_ignore_ascii_case(host))
            .cloned()
            .collect();
        let shadowed = !exact_collisions.is_empty()
            || sub_keys
                .iter()
                .any(|k| hosts_pattern_matches_domain(k, host));
        if !shadowed {
            continue;
        }

        for colliding in exact_collisions {
            clean_hosts.remove(&colliding);
        }
        if !clean_hosts.contains_key(host) && clean_hosts.len() >= MAX_HOSTS_ENTRIES {
            let evict_key = clean_hosts
                .keys()
                .find(|k| !protected.contains(k.as_str()) && !is_wildcard_hosts_key(k))
                .or_else(|| clean_hosts.keys().find(|k| !protected.contains(k.as_str())))
                .cloned();
            if let Some(evict) = evict_key {
                clean_hosts.remove(&evict);
            } else {
                break;
            }
        }
        clean_hosts.insert(host.clone(), value);
        protected.insert(host.clone());
    }
}

fn normalize_subscription_provider_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.contains('\0')
        || trimmed.starts_with('/')
        || trimmed.starts_with('~')
        || trimmed.contains('\\')
        || trimmed.chars().any(char::is_control)
    {
        return None;
    }
    let path = Path::new(trimmed);
    if path.is_absolute() {
        return None;
    }
    let mut segments = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => {
                let seg_str = seg.to_str()?;
                if seg_str.is_empty() || seg_str.starts_with('.') {
                    return None;
                }
                segments.push(seg_str);
            }
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if segments.is_empty() {
        return None;
    }
    if segments[0] == "providers" {
        return (segments.len() >= 2).then(|| segments.join("/"));
    }
    if segments.len() == 1
        && RESERVED_HOME_FILENAMES.contains(&segments[0].to_ascii_lowercase().as_str())
    {
        return None;
    }
    Some(format!("providers/{}", segments.join("/")))
}

fn sanitize_subscription_providers(
    providers: &Value,
    section_key: &str,
) -> (Option<Map<String, Value>>, HashSet<String>) {
    let Some(raw_map) = providers.as_object() else {
        return (None, HashSet::new());
    };
    let mut normalized_input = Map::with_capacity(raw_map.len());
    for (name, entry) in raw_map {
        let mut next_entry = entry.clone();
        if let Some(obj) = next_entry.as_object_mut() {
            let is_file_provider = obj
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|t| t.trim().eq_ignore_ascii_case("file"));
            if !is_file_provider
                && let Some(path_str) = obj.get("path").and_then(Value::as_str)
                && let Some(safe_path) = normalize_subscription_provider_path(path_str)
            {
                obj.insert("path".into(), Value::String(safe_path));
            }
        }
        normalized_input.insert(name.clone(), next_entry);
    }
    let clean = sanitize_providers_section(&Value::Object(normalized_input), section_key);
    let mut removed = HashSet::new();
    for name in raw_map.keys() {
        let kept = clean.as_ref().is_some_and(|m| m.contains_key(name));
        if !kept {
            removed.insert(name.clone());
        }
    }
    (clean, removed)
}

pub(crate) fn is_subscription_notice(name: &str) -> bool {
    static NOTICE: std::sync::LazyLock<Result<regex::Regex, regex::Error>> =
        std::sync::LazyLock::new(|| {
            regex::Regex::new(concat!(
                r"(?ix)^\s*(?:📊|📅|⏳|流量提示)?\s*(?:",
                r"(?:当前|剩余|已用|可用|总)流量\s*[:：]\s*[0-9]+(?:\.[0-9]+)?\s*[kmgt]i?b?",
                r"(?:\s*/\s*[0-9]+(?:\.[0-9]+)?\s*[kmgt]i?b?)?",
                r"|(?:套餐到期|订阅到期|到期时间|到期日期)\s*[:：]\s*",
                r"(?:永久|长期有效|[0-9]{4}[-/][0-9]{1,2}[-/][0-9]{1,2}(?:\s+[0-9]{1,2}:[0-9]{2}(?::[0-9]{2})?)?)",
                // Older URI imports disambiguated duplicate names before saving YAML.
                r")(?:\s+\([0-9]{1,4}\)|-dup)?\s*$"
            ))
        });
    NOTICE.as_ref().is_ok_and(|pattern| pattern.is_match(name))
}

fn is_notice_entry(entry: &Value) -> bool {
    entry
        .get("name")
        .and_then(Value::as_str)
        .is_some_and(is_subscription_notice)
}

fn sanitize_subscription_proxy_groups(
    items: &[Value],
    removed_proxies: &HashSet<String>,
    removed_proxy_providers: &HashSet<String>,
) -> Result<Vec<Value>, ConfigGenError> {
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(obj) = item.as_object() else {
            out.push(item.clone());
            continue;
        };
        let mut clean = obj.clone();
        if let Some(url_str) = clean.get("url").and_then(Value::as_str)
            && !url_str.trim().is_empty()
            && validate_delay_probe_url(url_str).is_err()
        {
            clean.remove("url");
        }
        let mut dropped_all_use = false;
        if !removed_proxy_providers.is_empty()
            && let Some(Value::Array(use_list)) = clean.get_mut("use")
        {
            let had_use = !use_list.is_empty();
            use_list.retain(|v| {
                !v.as_str()
                    .is_some_and(|name| removed_proxy_providers.contains(name))
            });
            if use_list.is_empty() {
                clean.remove("use");
                dropped_all_use = had_use;
            }
        }
        let has_use = clean
            .get("use")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty());
        let mut dropped_all_proxies = false;
        if !removed_proxies.is_empty()
            && let Some(Value::Array(proxies_list)) = clean.get_mut("proxies")
        {
            let had_proxies = !proxies_list.is_empty();
            let mut removed_notice = false;
            proxies_list.retain(|v| {
                let Some(name) = v.as_str() else { return true };
                if !removed_proxies.contains(name) {
                    return true;
                }
                removed_notice |= is_subscription_notice(name);
                false
            });
            if proxies_list.is_empty() && had_proxies {
                if removed_notice && !has_use {
                    if [
                        "include-all",
                        "include-all-proxies",
                        "include-all-providers",
                    ]
                    .iter()
                    .any(|key| clean.get(*key) == Some(&Value::Bool(true)))
                    {
                        out.push(Value::Object(clean));
                        continue;
                    }
                    return Err(ConfigGenError::NoticesOnly);
                }
                dropped_all_proxies = true;
            }
        }
        let has_proxies = clean
            .get("proxies")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty());
        if (dropped_all_use || dropped_all_proxies) && !has_use && !has_proxies {
            clean.insert("proxies".into(), json!(["DIRECT"]));
        }
        out.push(Value::Object(clean));
    }
    Ok(out)
}

fn rule_references_dropped_provider(rule: &str, removed_rule_providers: &HashSet<String>) -> bool {
    let mut parts = rule.split(',');
    let Some(rule_type) = parts.next() else {
        return false;
    };
    if !rule_type.trim().eq_ignore_ascii_case("RULE-SET") {
        return false;
    }
    parts
        .next()
        .is_some_and(|provider| removed_rule_providers.contains(provider.trim()))
}

/// Builds a complete runtime `config.yaml` using an explicit `RuleOverlay` (e.g. when validating a
/// candidate subscription before making it active).
pub fn build_runtime_config_with_overlay(
    settings: &AppSettings,
    mode: OutboundMode,
    tun_enabled: bool,
    subscription_yaml: Option<&str>,
    overlay: Option<&RuleOverlay>,
) -> Result<String, ConfigGenError> {
    build_runtime_config_with_overlay_and_system_hosts(
        settings,
        mode,
        tun_enabled,
        subscription_yaml,
        overlay,
        &SystemHostsSnapshot::default(),
    )
}

/// Builds a complete runtime `config.yaml` with explicit `RuleOverlay` and parsed `/etc/hosts`
/// snapshot so production reads `/etc/hosts` while unit tests remain deterministic.
pub fn build_runtime_config_with_overlay_and_system_hosts(
    settings: &AppSettings,
    mode: OutboundMode,
    tun_enabled: bool,
    subscription_yaml: Option<&str>,
    overlay: Option<&RuleOverlay>,
    system_hosts: &SystemHostsSnapshot,
) -> Result<String, ConfigGenError> {
    // A candidate profile must never inherit the currently active subscription's dialers.
    render_config(
        settings,
        mode,
        tun_enabled,
        subscription_yaml,
        overlay,
        system_hosts,
        None,
    )
}

#[must_use]
pub fn runtime_dialers(yaml: &str) -> BTreeMap<String, String> {
    if !yaml.contains("dialer-proxy") {
        return BTreeMap::new();
    }
    let Ok(root) = parse_yaml_no_duplicate_keys(yaml) else {
        return BTreeMap::new();
    };
    root["proxies"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|node| {
            let name = node["name"].as_str()?;
            let front = node["dialer-proxy"].as_str()?;
            (!front.is_empty() && front != "DIRECT").then(|| (name.to_owned(), front.to_owned()))
        })
        .collect()
}

fn render_config(
    settings: &AppSettings,
    mode: OutboundMode,
    tun_enabled: bool,
    subscription_yaml: Option<&str>,
    overlay: Option<&RuleOverlay>,
    system_hosts: &SystemHostsSnapshot,
    dialers: Option<&BTreeMap<String, String>>,
) -> Result<String, ConfigGenError> {
    let sub_map = parse_subscription_map(subscription_yaml)?;

    let mut out: Map<String, Value> = Map::new();

    // App-owned keys
    out.insert("mixed-port".into(), json!(settings.mixed_port.get()));
    out.insert("mode".into(), json!(mode.as_api_str()));
    out.insert("log-level".into(), json!(settings.log_level.as_api_str()));
    out.insert("ipv6".into(), json!(settings.ipv6));
    out.insert("allow-lan".into(), json!(settings.allow_lan));
    if settings.allow_lan {
        out.insert("bind-address".into(), json!("*"));
        out.insert("lan-allowed-ips".into(), json!(ALLOWED_LAN_SOURCES));
    } else {
        out.insert("bind-address".into(), json!("127.0.0.1"));
    }

    let dns_block = match settings.dns_strategy {
        DnsConfigStrategy::Subscription => sub_map
            .as_ref()
            .and_then(|map| map.get("dns"))
            .and_then(Value::as_object)
            .and_then(|sub_dns| {
                build_subscription_dns_block(sub_dns, tun_enabled, settings.mixed_port.get())
            })
            .unwrap_or_else(|| build_override_dns_block(settings)),
        DnsConfigStrategy::Override => build_override_dns_block(settings),
    };
    out.insert("dns".into(), dns_block);

    if settings.dns_strategy == DnsConfigStrategy::Subscription
        && let Some(hosts_val) = sub_map.as_ref().and_then(|map| map.get("hosts"))
        && let Some(mut clean_hosts) = sanitize_hosts_map(hosts_val)
    {
        apply_system_hosts_overrides(&mut clean_hosts, system_hosts);
        out.insert("hosts".into(), Value::Object(clean_hosts));
    }

    if tun_enabled {
        out.insert(
            "tun".into(),
            json!({
                "enable": true,
                "stack": "system",
                "auto-route": true,
                "dns-hijack": ["any:53"]
            }),
        );
    }

    let mut has_groups = false;
    if let Some(map) = sub_map.as_ref() {
        let mut removed_proxy_providers = HashSet::new();
        if let Some(pp_val) = map.get("proxy-providers") {
            let (clean, removed) = sanitize_subscription_providers(pp_val, "proxy-providers");
            removed_proxy_providers = removed;
            if let Some(clean_map) = clean {
                out.insert("proxy-providers".into(), Value::Object(clean_map));
            }
        }

        let mut removed_proxies = HashSet::new();
        if let Some(proxies_val) = map.get("proxies") {
            let mut kept_proxies = Vec::new();
            if let Some(items) = proxies_val.as_array() {
                for (idx, entry) in items.iter().enumerate() {
                    if !is_notice_entry(entry) && validate_proxy_entry(entry, idx).is_ok() {
                        let mut node = entry.clone();
                        if let Some(front) =
                            node["name"].as_str().and_then(|name| dialers?.get(name))
                        {
                            node["dialer-proxy"] = Value::String(front.clone());
                        }
                        kept_proxies.push(node);
                    } else if let Some(name) = entry.get("name").and_then(Value::as_str) {
                        removed_proxies.insert(name.to_string());
                    }
                }
            }
            if kept_proxies.is_empty()
                && removed_proxies
                    .iter()
                    .any(|name| is_subscription_notice(name))
                && !out.contains_key("proxy-providers")
            {
                return Err(ConfigGenError::NoticesOnly);
            }
            out.insert("proxies".into(), Value::Array(kept_proxies));
        }

        if let Some(groups_val) = map.get("proxy-groups") {
            match groups_val {
                Value::Null => {}
                Value::Array(items) if items.is_empty() => {}
                Value::Array(items) => {
                    let clean_groups = sanitize_subscription_proxy_groups(
                        items,
                        &removed_proxies,
                        &removed_proxy_providers,
                    )?;
                    has_groups = true;
                    out.insert("proxy-groups".into(), Value::Array(clean_groups));
                }
                other => {
                    // Preserve malformed non-null/non-sequence values so `meow -t` rejects them.
                    has_groups = true;
                    out.insert("proxy-groups".into(), other.clone());
                }
            }
        }

        for &allowed in SUBSCRIPTION_WHITELIST {
            if matches!(
                allowed,
                "rules" | "proxies" | "proxy-groups" | "proxy-providers" | "rule-providers"
            ) {
                continue;
            }
            if let Some(val) = map.get(allowed)
                && !val.is_null()
            {
                out.insert(allowed.into(), val.clone());
            }
        }
    }

    if !out.contains_key("proxies") {
        out.insert("proxies".into(), json!([]));
    }
    if !has_groups {
        out.insert(
            "proxy-groups".into(),
            json!([
                {
                    "name": "节点选择",
                    "type": "select",
                    "proxies": ["DIRECT"]
                }
            ]),
        );
    }

    let rules = SubscriptionRules::from_map(sub_map.as_ref());
    let resolved_rules = rules.resolve(overlay, system_hosts);
    if let Some(providers) = rules.providers {
        out.insert("rule-providers".into(), Value::Object(providers));
    }
    out.insert(
        "rules".into(),
        Value::Array(
            resolved_rules
                .raw_rules()
                .into_iter()
                .map(Value::String)
                .collect(),
        ),
    );

    let ordered: BTreeMap<String, Value> = out.into_iter().collect();
    serde_saphyr::to_string(&ordered).map_err(|e| ConfigGenError::YamlSerialize(e.to_string()))
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SubscriptionUserInfo {
    pub used_bytes: Option<u64>,
    pub total_bytes: Option<u64>,
    pub expire_unix: Option<u64>,
    /// Local receipt time of the HTTP header, zero for a standalone parse.
    pub received_at_unix: u64,
}

/// Parses standard Clash `subscription-userinfo: upload=X; download=Y; total=Z; expire=T` header.
#[must_use]
pub fn parse_subscription_userinfo(header: &str) -> SubscriptionUserInfo {
    let mut upload = None;
    let mut download = None;
    let mut total = None;
    let mut expire = None;
    for part in header.split(';') {
        let Some((k, v)) = part.trim().split_once('=') else {
            continue;
        };
        let Ok(num) = v.trim().parse::<u64>() else {
            continue;
        };
        match k.trim().to_ascii_lowercase().as_str() {
            "upload" => upload = Some(num),
            "download" => download = Some(num),
            "total" => total = Some(num),
            "expire" => expire = Some(num),
            _ => {}
        }
    }
    let used_bytes = match (upload, download) {
        (Some(u), Some(d)) => Some(u.saturating_add(d)),
        (Some(u), None) => Some(u),
        (None, Some(d)) => Some(d),
        (None, None) => None,
    };
    SubscriptionUserInfo {
        used_bytes,
        total_bytes: total,
        expire_unix: expire,
        ..Default::default()
    }
}

#[derive(Clone, Debug)]
pub struct SubscriptionFetchResult {
    pub body: String,
    pub userinfo: SubscriptionUserInfo,
    pub node_count: usize,
}

/// Direct HTTP client for downloading subscriptions (never reads `HTTP(S)_PROXY` from env).
#[derive(Clone, Debug)]
pub struct SubscriptionFetcher {
    client: reqwest::Client,
    max_body_bytes: usize,
}

fn is_https_downgrade(previous: &[url::Url], next: &url::Url) -> bool {
    next.scheme() == "http" && previous.last().is_some_and(|url| url.scheme() == "https")
}

impl SubscriptionFetcher {
    pub fn new() -> Result<Self, ConfigGenError> {
        Self::with_timeout(Duration::from_secs(20))
    }

    pub fn with_timeout(timeout: Duration) -> Result<Self, ConfigGenError> {
        let client = reqwest::Client::builder()
            .no_proxy()
            .referer(false)
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if is_https_downgrade(attempt.previous(), attempt.url()) {
                    return attempt.error("refused subscription redirect from HTTPS to HTTP");
                }
                reqwest::redirect::Policy::default().redirect(attempt)
            }))
            .timeout(timeout)
            .user_agent("clash.meta/meowoo")
            .build()
            .map_err(|e| ConfigGenError::DownloadFailed {
                host: "client".into(),
                kind: DownloadErrorKind::ClientInit,
                reason: format_reqwest_diagnostic(&e.without_url()),
            })?;
        Ok(Self {
            client,
            max_body_bytes: MAX_SUBSCRIPTION_BODY_BYTES,
        })
    }

    #[cfg(test)]
    fn with_max_body_bytes(mut self, max_body_bytes: usize) -> Self {
        self.max_body_bytes = max_body_bytes;
        self
    }

    async fn request(
        &self,
        url: &str,
    ) -> Result<(reqwest::Response, SubscriptionUserInfo), ConfigGenError> {
        let resp = self.client.get(url).send().await.map_err(|e| {
            let e = e.without_url();
            let kind = classify_reqwest_error(&e);
            let reason = format_reqwest_diagnostic(&e);
            ConfigGenError::DownloadFailed {
                host: redact_subscription_url(url),
                kind,
                reason,
            }
        })?;
        let received_at_unix = UNIX_EPOCH.elapsed().unwrap_or_default().as_secs();
        if !resp.status().is_success() {
            let status = resp.status();
            return Err(ConfigGenError::DownloadFailed {
                host: redact_subscription_url(url),
                kind: DownloadErrorKind::HttpStatus(status.as_u16()),
                reason: format!("HTTP {status}"),
            });
        }
        let userinfo = resp
            .headers()
            .get("subscription-userinfo")
            .and_then(|v| v.to_str().ok())
            .map(|header| SubscriptionUserInfo {
                received_at_unix,
                ..parse_subscription_userinfo(header)
            })
            .unwrap_or_default();
        Ok((resp, userinfo))
    }

    pub async fn fetch(&self, url: &str) -> Result<SubscriptionFetchResult, ConfigGenError> {
        let (resp, userinfo) = self.request(url).await?;
        let host = redact_subscription_url(url);
        if let Some(len) = resp.content_length()
            && len > self.max_body_bytes as u64
        {
            return Err(ConfigGenError::DownloadFailed {
                host,
                kind: DownloadErrorKind::ResponseBody,
                reason: format!(
                    "subscription response length {len} exceeds limit of {} bytes",
                    self.max_body_bytes
                ),
            });
        }
        let mut buf: Vec<u8> = Vec::new();
        let mut stream = resp.bytes_stream();
        while let Some(chunk_res) = stream.next().await {
            let chunk = chunk_res.map_err(|e| {
                let kind = if e.is_timeout() {
                    DownloadErrorKind::Timeout
                } else {
                    DownloadErrorKind::ResponseBody
                };
                let reason = format_reqwest_diagnostic(&e.without_url());
                ConfigGenError::DownloadFailed {
                    host: host.clone(),
                    kind,
                    reason,
                }
            })?;
            if buf.len().saturating_add(chunk.len()) > self.max_body_bytes {
                return Err(ConfigGenError::DownloadFailed {
                    host,
                    kind: DownloadErrorKind::ResponseBody,
                    reason: format!(
                        "subscription response stream exceeded limit of {} bytes",
                        self.max_body_bytes
                    ),
                });
            }
            buf.extend_from_slice(&chunk);
        }
        let body = String::from_utf8(buf).map_err(|e| ConfigGenError::DownloadFailed {
            host,
            kind: DownloadErrorKind::ResponseBody,
            reason: format!("subscription response is not valid UTF-8: {e}"),
        })?;
        let (normalized_yaml, node_count) = normalize_profile_content(&body)?;
        Ok(SubscriptionFetchResult {
            body: normalized_yaml,
            userinfo,
            node_count,
        })
    }

    /// Probes the remote subscription URL solely for its `subscription-userinfo` HTTP header
    /// without parsing or replacing the local Clash YAML profile.
    pub async fn fetch_userinfo(&self, url: &str) -> Result<SubscriptionUserInfo, ConfigGenError> {
        let (_, userinfo) = self.request(url).await?;
        Ok(userinfo)
    }
}

fn alias_repeats_field(name: &str, key: &str, value: &str) -> bool {
    let repeats = |s: &str| {
        let s = s.trim();
        !s.is_empty() && name.contains(s)
    };
    match key.trim().to_ascii_lowercase().replace('_', "-").as_str() {
        "password" | "auth" | "auth-str" => {
            // Some share links encode the login as a single user:password value.
            repeats(value)
                || value
                    .split_once(':')
                    .is_some_and(|(user, pass)| repeats(user) || repeats(pass))
        }
        "authorization" | "proxy-authorization" => {
            repeats(value)
                || value
                    .trim()
                    .split_once(char::is_whitespace)
                    .is_some_and(|(_, token)| repeats(token))
        }
        "username"
        | "obfs-password"
        | "uuid"
        | "token"
        | "access-token"
        | "secret"
        | "api-key"
        | "passphrase"
        | "private-key-passphrase"
        | "x-api-key"
        | "private-key"
        | "client-key"
        | "key"
        | "short-id"
        | "pre-shared-key"
        | "preshared-key"
        | "psk" => repeats(value),
        _ => false,
    }
}

fn alias_repeats_credential(name: &str, key: &str, value: &Value) -> bool {
    match value {
        Value::Object(fields) => fields
            .iter()
            .any(|(k, v)| alias_repeats_credential(name, k, v)),
        Value::Array(items) => items.iter().any(|v| alias_repeats_credential(name, key, v)),
        Value::String(opts)
            if key
                .trim()
                .replace('_', "-")
                .eq_ignore_ascii_case("plugin-opts") =>
        {
            opts.split(';')
                .filter_map(|pair| pair.split_once('='))
                .any(|(k, v)| alias_repeats_field(name, k, v))
        }
        Value::String(s) => alias_repeats_field(name, key, s),
        Value::Number(_) | Value::Bool(_) => alias_repeats_field(name, key, &value.to_string()),
        Value::Null => false,
    }
}

#[must_use]
pub fn single_node_name(yaml: &str) -> Option<String> {
    let profile = parse_yaml_no_duplicate_keys(yaml).ok()?;
    let mut nodes = profile
        .get("proxies")?
        .as_array()?
        .iter()
        .filter(|node| !is_notice_entry(node));
    let node = nodes.next()?;
    let name = node.get("name")?.as_str()?.trim();
    if nodes.next().is_some()
        || name.is_empty()
        || meowoo_model::settings::subscription_name_contains_source(name)
        || alias_repeats_credential(name, "", node)
        || name.contains(['@', '?', '#', '\n', '\r'])
    {
        return None;
    }
    Some(name.chars().take(64).collect())
}

/// Normalizes a Clash YAML profile, plaintext node-URI list, or Base64 subscription body
/// into a validated Clash YAML string and returns `(yaml, node_count)`.
pub fn normalize_profile_content(raw: &str) -> Result<(String, usize), ConfigGenError> {
    let clean = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    if let Ok(Value::Object(map)) = parse_yaml_no_duplicate_keys(clean) {
        let is_clash = map.contains_key("proxies")
            || map.contains_key("proxy-groups")
            || map.contains_key("proxy-providers")
            || map.contains_key("rules");
        if is_clash {
            let count = map
                .get("proxies")
                .and_then(Value::as_array)
                .map_or(0, |items| {
                    items.iter().filter(|entry| !is_notice_entry(entry)).count()
                });
            return Ok((clean.to_string(), count));
        }
    }
    if let Some((yaml, count)) = crate::uri_convert::convert_uri_subscription_to_yaml(clean) {
        return Ok((yaml, count));
    }
    Err(ConfigGenError::NotAMapping)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_node_name_avoids_credential_values_in_links_and_yaml() {
        let link = concat!(
            "hy2://login-only@node.invalid:443?obfs=salamander&obfs-password=",
            "Lab%34%32",
            "#Tokyo-Lab42",
        );
        let (yaml, count) = normalize_profile_content(link).unwrap();
        assert_eq!(count, 1);
        assert_eq!(single_node_name(&yaml), None);
        let (safe, _) =
            normalize_profile_content(&link.replace("Tokyo-Lab42", "Tokyo%2001")).unwrap();
        assert_eq!(single_node_name(&safe).as_deref(), Some("Tokyo 01"));

        for field in [
            "username",
            "password",
            "obfs-password",
            "token",
            "access-token",
            "auth",
            "authorization",
            "uuid",
            "secret",
            "private-key",
            "api-key",
            "auth-str",
            "pre-shared-key",
            "client-key",
            "OBFS_PASSWORD",
        ] {
            let yaml = format!("proxies: [{{name: Tokyo-Lab42, {field}: Lab42}}]");
            assert_eq!(single_node_name(&yaml), None, "{field}");
        }
    }

    #[test]
    fn single_node_name_checks_nested_and_numeric_credentials_only() {
        for fields in [
            "password: 72429",
            "password: 'login:Lab42'",
            "plugin-opts: {key: Lab42}",
            "plugin-opts: 'mode=fast;key=Lab42'",
            "peers: [{pre-shared-key: Lab42}]",
            "ws-opts: {headers: {Authorization: 'Bearer Lab42'}}",
            "reality-opts: {short-id: Lab42}",
        ] {
            let yaml = format!("proxies: [{{name: Tokyo-Lab42-72429, {fields}}}]");
            assert_eq!(single_node_name(&yaml), None, "{fields}");
        }
        let safe = "proxies: [{name: Tokyo-443, port: 443, server: Tokyo, password: '', plugin-opts: {mode: Tokyo}}]";
        assert_eq!(single_node_name(safe).as_deref(), Some("Tokyo-443"));
    }

    #[test]
    fn profile_parsing_bounds_nesting_and_never_echoes_source_in_errors() {
        let nested = format!("proxies: {}node{}", "[".repeat(40), "]".repeat(40));
        assert!(normalize_profile_content(&nested).is_err());
        assert!(extract_base_rules(Some(&nested)).is_err());
        let invalid = "proxies:\n - {name: sample, password: confidential, password: repeated}\n";
        assert!(normalize_profile_content(invalid).is_err());
        let err = extract_base_rules(Some(invalid)).unwrap_err();
        assert!(err.to_string().contains("YAML parse error"));
        assert!(!format!("{err:?}").contains("confidential"));
        assert!(!err.diagnostic_detail().contains("password"));
    }

    #[test]
    fn chain_overrides_are_scoped_and_only_names_leave_the_profile() {
        let raw = r#"proxies:
  - {name: Front, type: http, server: example.com, port: 8080}
  - {name: Exit, type: socks5, server: example.org, port: 1080, username: user, password: sensitive, dialer-proxy: Front}
  - {name: Local, type: http, server: example.net, port: 1080, dialer-proxy: DIRECT}
proxy-groups: [{name: Transit, type: select, proxies: [Front]}]
rules: ['MATCH,Exit']"#;
        let mut settings = AppSettings {
            active_subscription_id: Some("a".into()),
            ..AppSettings::default()
        };
        settings
            .dialer_overrides
            .insert("a".into(), [("Exit".into(), "Transit".into())].into());
        let build = |s: &AppSettings| {
            build_runtime_config(s, OutboundMode::Rule, false, Some(raw)).unwrap()
        };
        let config = build(&settings);
        assert_eq!(
            runtime_dialers(&config),
            [("Exit".into(), "Transit".into())].into()
        );
        assert_eq!(
            serde_saphyr::from_str::<Value>(&config).unwrap()["proxies"][1]["password"],
            "sensitive"
        );
        let candidate = build_runtime_config_with_overlay(
            &settings,
            OutboundMode::Rule,
            false,
            Some(raw),
            None,
        )
        .unwrap();
        assert_eq!(runtime_dialers(&candidate)["Exit"], "Front");
        settings.active_subscription_id = Some("b".into());
        assert_eq!(runtime_dialers(&build(&settings))["Exit"], "Front");
        assert!(
            runtime_dialers(
                &build_runtime_config(&settings, OutboundMode::Rule, false, None).unwrap()
            )
            .is_empty()
        );
    }

    #[test]
    fn subscription_notices_are_not_exits_even_in_cached_yaml() {
        let source = r#"
proxies:
  - {name: '当前流量：31.77G / 150.00G', type: direct}
  - {name: '当前流量：31.77G / 150.00G (2)', type: direct}
  - {name: '📅 到期时间: 2027-01-01', type: direct}
  - {name: '香港 流量 2x', type: direct}
proxy-groups:
  - name: Proxies
    type: select
    proxies: ['当前流量：31.77G / 150.00G', '当前流量：31.77G / 150.00G (2)', '📅 到期时间: 2027-01-01', '香港 流量 2x']
rules: ['MATCH,Proxies']
"#;
        assert_eq!(normalize_profile_content(source).unwrap().1, 1);
        let build = |raw: &str| {
            build_runtime_config(
                &AppSettings::default(),
                OutboundMode::Rule,
                false,
                Some(raw),
            )
        };
        let config: Value = serde_saphyr::from_str(&build(source).unwrap()).unwrap();
        assert_eq!(config["proxies"].as_array().unwrap().len(), 1);
        assert_eq!(
            config["proxy-groups"][0]["proxies"],
            json!(["香港 流量 2x"])
        );
        let empty = source.replace(", '香港 流量 2x']", "]");
        assert!(matches!(build(&empty), Err(ConfigGenError::NoticesOnly)));
        let only = "proxies: [{name: '剩余流量: 61.80 GB', type: direct}]";
        assert!(matches!(build(only), Err(ConfigGenError::NoticesOnly)));
        let invalid_provider =
            format!("{only}\nproxy-providers: {{bad: {{type: file, path: ../bad}}}}");
        assert!(matches!(
            build(&invalid_provider),
            Err(ConfigGenError::NoticesOnly)
        ));
        assert!(!is_subscription_notice("剩余流量: 61.80 GB 香港"));
    }

    #[test]
    fn whitelist_strips_foreign_controller_dns_and_tun_keys() {
        let sub = r#"
external-controller: 0.0.0.0:9090
secret: leaked
mixed-port: 1234
tun:
  enable: true
dns:
  listen: 0.0.0.0:53
proxies:
  - name: JP-01
    type: direct
proxy-groups:
  - name: 节点选择
    type: select
    proxies:
      - JP-01
rules:
  - MATCH,节点选择
"#;
        let settings = AppSettings::default();
        let out_yaml =
            build_runtime_config(&settings, OutboundMode::Rule, false, Some(sub)).unwrap();
        let parsed: Value = serde_saphyr::from_str(&out_yaml).unwrap();
        assert_eq!(parsed["mixed-port"], 7890);
        assert!(parsed.get("external-controller").is_none());
        assert!(parsed.get("secret").is_none());
        assert!(parsed.get("tun").is_none());
        assert_eq!(parsed["proxies"][0]["name"], "JP-01");
        assert_eq!(parsed["bind-address"], "127.0.0.1");
        assert!(parsed["dns"].get("listen").is_none());
        assert_eq!(parsed["ipv6"], false);
        assert!(parsed["dns"].get("ipv6").is_none());
        assert_eq!(
            parsed["dns"]["default-nameserver"],
            json!(["223.5.5.5", "119.29.29.29"])
        );
        assert_eq!(
            parsed["dns"]["nameserver"],
            json!(["https://223.5.5.5/dns-query"])
        );
    }

    #[test]
    fn subscription_strategy_preserves_safe_dns_and_hosts_and_strips_unsafe_keys() {
        let sub = r#"
hosts:
  edge-alias.example.test: edge-origin.example.test
  multi.example.test:
    - 198.51.100.1
    - 198.51.100.2
  bad host.test: 198.51.100.3
  bad-val.test: "198.51.100.4\ninjected"
dns:
  enable: false
  ipv6: true
  listen: 127.0.0.1:7874
  use-hosts: true
  enhanced-mode: fake-ip
  fake-ip-range: 198.18.0.1/16
  fake-ip-filter:
    - "*.lan"
    - "services.example.test"
  default-nameserver:
    - 223.5.5.5
  proxy-server-nameserver:
    - udp://127.0.0.1:7874
  nameserver:
    - https://doh.pub/dns-query
  respect-rules: true
  nftset:
    cn: inet#table#set
  unlisted-evil-key: true
proxies:
  - name: JP-01
    type: direct
proxy-groups:
  - name: 节点选择
    type: select
    proxies:
      - JP-01
rules:
  - MATCH,节点选择
"#;
        let settings = AppSettings::default();
        let out_yaml =
            build_runtime_config(&settings, OutboundMode::Rule, false, Some(sub)).unwrap();
        let parsed: Value = serde_saphyr::from_str(&out_yaml).unwrap();

        assert_eq!(parsed["ipv6"], false);
        assert!(parsed["dns"].get("ipv6").is_none());
        assert!(parsed["dns"].get("respect-rules").is_none());
        assert_eq!(parsed["dns"]["enable"], false);
        assert_eq!(parsed["dns"]["listen"], "127.0.0.1:7874");
        assert_eq!(parsed["dns"]["use-hosts"], true);
        assert_eq!(
            parsed["dns"]["proxy-server-nameserver"],
            json!(["udp://127.0.0.1:7874"])
        );
        assert_eq!(
            parsed["dns"]["nameserver"],
            json!(["https://doh.pub/dns-query"])
        );
        assert!(parsed["dns"].get("nftset").is_none());
        assert!(parsed["dns"].get("unlisted-evil-key").is_none());
        assert_eq!(
            parsed["hosts"]["edge-alias.example.test"],
            "edge-origin.example.test"
        );
        assert_eq!(
            parsed["hosts"]["multi.example.test"],
            json!(["198.51.100.1", "198.51.100.2"])
        );
        assert!(parsed["hosts"].get("bad host.test").is_none());
        assert!(parsed["hosts"].get("bad-val.test").is_none());

        let tun_yaml =
            build_runtime_config(&settings, OutboundMode::Rule, true, Some(sub)).unwrap();
        let tun_parsed: Value = serde_saphyr::from_str(&tun_yaml).unwrap();
        assert_eq!(tun_parsed["dns"]["enable"], true);
        assert!(tun_parsed["dns"].get("ipv6").is_none());
    }

    #[test]
    fn subscription_strategy_strips_unsafe_listen_and_falls_back_when_no_dns_present() {
        let sub_unsafe_listen = r#"
dns:
  enable: true
  listen: 0.0.0.0:53
  nameserver:
    - https://doh.pub/dns-query
proxies: []
rules:
  - MATCH,DIRECT
"#;
        let settings = AppSettings::default();
        let yaml = build_runtime_config(
            &settings,
            OutboundMode::Rule,
            false,
            Some(sub_unsafe_listen),
        )
        .unwrap();
        let parsed: Value = serde_saphyr::from_str(&yaml).unwrap();
        assert!(parsed["dns"].get("listen").is_none());
        assert_eq!(
            parsed["dns"]["nameserver"],
            json!(["https://doh.pub/dns-query"])
        );

        let sub_no_dns = r#"
hosts:
  alias.example.test: 198.51.100.9
proxies: []
rules:
  - MATCH,DIRECT
"#;
        let fallback_yaml =
            build_runtime_config(&settings, OutboundMode::Rule, false, Some(sub_no_dns)).unwrap();
        let fb: Value = serde_saphyr::from_str(&fallback_yaml).unwrap();
        assert_eq!(fb["dns"]["enable"], true);
        assert_eq!(
            fb["dns"]["default-nameserver"],
            json!(["223.5.5.5", "119.29.29.29"])
        );
        assert_eq!(
            fb["dns"]["nameserver"],
            json!(["https://223.5.5.5/dns-query"])
        );
        assert_eq!(fb["hosts"]["alias.example.test"], "198.51.100.9");
    }

    #[test]
    fn override_strategy_replaces_subscription_dns_drops_hosts_and_deduplicates_nameservers() {
        let sub = r#"
hosts:
  alias.example.test: 198.51.100.9
dns:
  enable: true
  listen: 127.0.0.1:7874
  nameserver:
    - https://doh.pub/dns-query
proxies: []
rules:
  - MATCH,DIRECT
"#;
        let mut settings = AppSettings {
            dns_strategy: DnsConfigStrategy::Override,
            ipv6: true,
            dns_upstream: "https://223.5.5.5/dns-query".into(),
            ..AppSettings::default()
        };
        let yaml = build_runtime_config(&settings, OutboundMode::Rule, false, Some(sub)).unwrap();
        let parsed: Value = serde_saphyr::from_str(&yaml).unwrap();
        assert_eq!(parsed["ipv6"], true);
        assert!(parsed["dns"].get("ipv6").is_none());
        assert!(parsed.get("hosts").is_none());
        assert!(parsed["dns"].get("listen").is_none());
        assert_eq!(
            parsed["dns"]["nameserver"],
            json!(["https://223.5.5.5/dns-query"])
        );

        settings.dns_upstream = "   ".into();
        let blank_yaml =
            build_runtime_config(&settings, OutboundMode::Rule, false, Some(sub)).unwrap();
        let blank_parsed: Value = serde_saphyr::from_str(&blank_yaml).unwrap();
        assert_eq!(
            blank_parsed["dns"]["nameserver"],
            json!(["https://223.5.5.5/dns-query"])
        );

        settings.dns_upstream = "https://1.1.1.1/dns-query".into();
        let custom_yaml =
            build_runtime_config(&settings, OutboundMode::Rule, false, Some(sub)).unwrap();
        let custom_parsed: Value = serde_saphyr::from_str(&custom_yaml).unwrap();
        assert_eq!(
            custom_parsed["dns"]["nameserver"],
            json!(["https://1.1.1.1/dns-query", "https://223.5.5.5/dns-query"])
        );
    }

    #[test]
    fn subscription_empty_or_omitted_nameserver_falls_back_to_builtin_dns() {
        let settings = AppSettings::default();
        for (label, tun, sub) in [
            (
                "empty nameserver array",
                false,
                "dns:\n  enable: true\n  nameserver: []\nproxies: []\nrules:\n  - MATCH,DIRECT\n",
            ),
            (
                "omitted nameserver",
                false,
                "dns:\n  enable: true\n  enhanced-mode: fake-ip\nproxies: []\nrules:\n  - MATCH,DIRECT\n",
            ),
            (
                "whitespace-only nameserver",
                false,
                "dns:\n  enable: true\n  nameserver:\n    - \"   \"\nproxies: []\nrules:\n  - MATCH,DIRECT\n",
            ),
            (
                "dns enable false forced on under TUN without nameserver",
                true,
                "dns:\n  enable: false\nproxies: []\nrules:\n  - MATCH,DIRECT\n",
            ),
        ] {
            let yaml = build_runtime_config(&settings, OutboundMode::Rule, tun, Some(sub)).unwrap();
            let parsed: Value = serde_saphyr::from_str(&yaml).unwrap();
            assert_eq!(parsed["dns"]["enable"], true, "{label}");
            assert_eq!(
                parsed["dns"]["nameserver"],
                json!([DEFAULT_DNS_UPSTREAM]),
                "{label}"
            );
            assert!(parsed["dns"].get("ipv6").is_none(), "{label}");
        }

        // Without TUN, `dns: { enable: false }` stays disabled (meow uses system DNS).
        let disabled_yaml = build_runtime_config(
            &settings,
            OutboundMode::Rule,
            false,
            Some("dns:\n  enable: false\nproxies: []\nrules:\n  - MATCH,DIRECT\n"),
        )
        .unwrap();
        let disabled_parsed: Value = serde_saphyr::from_str(&disabled_yaml).unwrap();
        assert_eq!(disabled_parsed["dns"]["enable"], false);
    }

    #[test]
    fn subscription_dns_listen_rewrites_unprivileged_wildcards_and_prunes_dangling_privileged_refs()
    {
        let settings = AppSettings::default();

        for (raw_listen, expected_listen) in [
            ("0.0.0.0:1053", "127.0.0.1:1053"),
            (":1053", "127.0.0.1:1053"),
            ("localhost:1053", "127.0.0.1:1053"),
            ("[::]:1053", "[::1]:1053"),
            ("::1:1053", "[::1]:1053"),
            (":::1053", "[::1]:1053"),
        ] {
            let sub = format!(
                r#"
dns:
  enable: true
  listen: "{raw_listen}"
  proxy-server-nameserver:
    - udp://127.0.0.1:1053
  nameserver:
    - https://223.5.5.5/dns-query
proxies: []
rules:
  - MATCH,DIRECT
"#
            );
            let yaml =
                build_runtime_config(&settings, OutboundMode::Rule, false, Some(&sub)).unwrap();
            let parsed: Value = serde_saphyr::from_str(&yaml).unwrap();
            assert_eq!(
                parsed["dns"]["listen"], expected_listen,
                "listen '{raw_listen}' should rewrite to '{expected_listen}'"
            );
            assert!(validate_dns_listen(expected_listen).is_ok());
            assert_eq!(
                parsed["dns"]["proxy-server-nameserver"],
                json!(["udp://127.0.0.1:1053"]),
                "loopback proxy-server-nameserver must be preserved when listen is rewritten"
            );
        }

        // Privileged listen is stripped and loopback references targeting its port are pruned.
        for priv_listen in ["0.0.0.0:53", "127.0.0.1:53", "localhost:53", "[::]:53"] {
            let sub = format!(
                r#"
dns:
  enable: true
  listen: "{priv_listen}"
  proxy-server-nameserver:
    - udp://127.0.0.1:53
    - tcp://[::1]:53#DIRECT
  default-nameserver:
    - 127.0.0.1
    - 223.5.5.5
  direct-nameserver:
    - localhost:53
  fallback:
    - "::1"
    - https://1.1.1.1/dns-query
  nameserver:
    - udp://127.0.0.1:53
    - https://doh.pub/dns-query
proxies: []
rules:
  - MATCH,DIRECT
"#
            );
            let yaml =
                build_runtime_config(&settings, OutboundMode::Rule, false, Some(&sub)).unwrap();
            let parsed: Value = serde_saphyr::from_str(&yaml).unwrap();
            assert!(parsed["dns"].get("listen").is_none(), "{priv_listen}");
            assert!(
                parsed["dns"].get("proxy-server-nameserver").is_none(),
                "{priv_listen}: emptied proxy-server-nameserver key should be removed"
            );
            assert!(
                parsed["dns"].get("direct-nameserver").is_none(),
                "{priv_listen}: emptied direct-nameserver key should be removed"
            );
            assert_eq!(parsed["dns"]["default-nameserver"], json!(["223.5.5.5"]));
            assert_eq!(
                parsed["dns"]["fallback"],
                json!(["https://1.1.1.1/dns-query"])
            );
            assert_eq!(
                parsed["dns"]["nameserver"],
                json!(["https://doh.pub/dns-query"])
            );
        }

        // If pruning dangling loopback references empties `nameserver`, fall back to built-in DNS.
        let sub_only_loopback_ns = r#"
dns:
  enable: true
  listen: 0.0.0.0:53
  nameserver:
    - udp://127.0.0.1:53
proxies: []
rules:
  - MATCH,DIRECT
"#;
        let yaml = build_runtime_config(
            &settings,
            OutboundMode::Rule,
            false,
            Some(sub_only_loopback_ns),
        )
        .unwrap();
        let parsed: Value = serde_saphyr::from_str(&yaml).unwrap();
        assert!(parsed["dns"].get("listen").is_none());
        assert_eq!(parsed["dns"]["nameserver"], json!([DEFAULT_DNS_UPSTREAM]));
    }

    #[test]
    fn non_localhost_ipv4_loopback_dns_listen_is_stripped_and_prunes_loopback_refs() {
        let settings = AppSettings::default();

        // macOS `lo0` only binds 127.0.0.1/::1 by default; 127.0.0.53:1053 must be stripped
        // along with dangling loopback references targeting its port.
        let sub_53 = r#"
dns:
  enable: true
  listen: 127.0.0.53:1053
  proxy-server-nameserver:
    - udp://127.0.0.53:1053
    - udp://127.0.0.1:1053
  nameserver:
    - https://doh.pub/dns-query
proxies: []
rules:
  - MATCH,DIRECT
"#;
        let yaml_53 =
            build_runtime_config(&settings, OutboundMode::Rule, false, Some(sub_53)).unwrap();
        let parsed_53: Value = serde_saphyr::from_str(&yaml_53).unwrap();
        assert!(parsed_53["dns"].get("listen").is_none());
        assert!(parsed_53["dns"].get("proxy-server-nameserver").is_none());
        assert_eq!(
            parsed_53["dns"]["nameserver"],
            json!(["https://doh.pub/dns-query"])
        );

        // When pruning non-localhost loopback refs empties `nameserver`, fall back to built-in DNS.
        let sub_2 = r#"
dns:
  enable: true
  listen: 127.0.0.2:7874
  proxy-server-nameserver:
    - udp://127.0.0.2:7874
  nameserver:
    - udp://127.0.0.2:7874
proxies: []
rules:
  - MATCH,DIRECT
"#;
        let yaml_2 =
            build_runtime_config(&settings, OutboundMode::Rule, false, Some(sub_2)).unwrap();
        let parsed_2: Value = serde_saphyr::from_str(&yaml_2).unwrap();
        assert!(parsed_2["dns"].get("listen").is_none());
        assert!(parsed_2["dns"].get("proxy-server-nameserver").is_none());
        assert_eq!(parsed_2["dns"]["nameserver"], json!([DEFAULT_DNS_UPSTREAM]));
        assert_eq!(
            parsed_2["dns"]["default-nameserver"],
            json!(["223.5.5.5", "119.29.29.29"])
        );
    }

    #[test]
    fn parses_subscription_userinfo_header() {
        let info =
            parse_subscription_userinfo("upload=100; download=250; total=1000; expire=1800000000");
        assert_eq!(info.used_bytes, Some(350));
        assert_eq!(info.total_bytes, Some(1000));
        assert_eq!(info.expire_unix, Some(1_800_000_000));
    }

    #[test]
    fn tun_enabled_emits_supported_meow_tun_section_only_when_requested() {
        let settings = AppSettings::default();
        let off_yaml = build_runtime_config(&settings, OutboundMode::Rule, false, None).unwrap();
        let off_parsed: Value = serde_saphyr::from_str(&off_yaml).unwrap();
        assert!(off_parsed.get("tun").is_none());

        let on_yaml = build_runtime_config(&settings, OutboundMode::Rule, true, None).unwrap();
        let on_parsed: Value = serde_saphyr::from_str(&on_yaml).unwrap();
        assert_eq!(on_parsed["tun"]["enable"], true);
        assert_eq!(on_parsed["tun"]["stack"], "system");
        assert_eq!(on_parsed["tun"]["auto-route"], true);
        assert_eq!(on_parsed["tun"]["dns-hijack"], json!(["any:53"]));
    }

    #[test]
    fn runtime_config_applies_scoped_rule_overlay_without_corrupting_yaml() {
        use meowoo_model::{RulePlacement, RuleRef};

        let sub_yaml = r#"
proxies:
  - name: JP-01
    type: direct
proxy-groups:
  - name: 节点选择
    type: select
    proxies:
      - JP-01
rules:
  - DOMAIN-SUFFIX,alpha.test,DIRECT
  - IP-CIDR,10.0.0.0/8,DIRECT,no-resolve
  - MATCH,节点选择
"#;
        let base_rules = extract_base_rules(Some(sub_yaml)).unwrap();
        let mut settings = AppSettings {
            active_subscription_id: Some("sub-a".into()),
            ..AppSettings::default()
        };
        {
            let ov = settings.active_rule_overlay_mut();
            ov.record_append("DOMAIN-SUFFIX,custom.test,节点选择");
            ov.record_append("DOMAIN-KEYWORD,colon:quote'test,DIRECT");
            ov.record_move(
                RuleRef::new("DOMAIN-SUFFIX,custom.test,节点选择", 0),
                RulePlacement::Top,
                &base_rules,
            );
            ov.set_disabled(
                RuleRef::new("IP-CIDR,10.0.0.0/8,DIRECT,no-resolve", 0),
                true,
            );
        }

        let yaml =
            build_runtime_config(&settings, OutboundMode::Rule, false, Some(sub_yaml)).unwrap();
        let parsed: Value = serde_saphyr::from_str(&yaml).unwrap();
        assert_eq!(
            parsed["rules"],
            json!([
                "DOMAIN-SUFFIX,custom.test,节点选择",
                "DOMAIN-SUFFIX,alpha.test,DIRECT",
                "IP-CIDR,10.0.0.0/8,DIRECT,no-resolve",
                "MATCH,节点选择",
                "DOMAIN-KEYWORD,colon:quote'test,DIRECT",
            ])
        );

        let resolved =
            resolve_runtime_rules(Some(sub_yaml), settings.active_rule_overlay()).unwrap();
        assert_eq!(resolved.raw_rules().len(), 5);
        assert!(resolved.entries[2].disabled);
        assert!(!resolved.entries[0].disabled);

        // Switching to sub-b isolates sub-a's overlay completely.
        settings.active_subscription_id = Some("sub-b".into());
        let sub_b_yaml =
            build_runtime_config(&settings, OutboundMode::Rule, false, Some(sub_yaml)).unwrap();
        let parsed_b: Value = serde_saphyr::from_str(&sub_b_yaml).unwrap();
        assert_eq!(
            parsed_b["rules"],
            json!([
                "DOMAIN-SUFFIX,alpha.test,DIRECT",
                "IP-CIDR,10.0.0.0/8,DIRECT,no-resolve",
                "MATCH,节点选择",
            ])
        );
    }

    #[test]
    fn bootstrap_config_and_subscription_refresh_preserve_overlay() {
        use meowoo_model::{RulePlacement, RuleRef};

        // 1. Bootstrap (no active subscription)
        let mut settings = AppSettings::default();
        let boot_base = extract_base_rules(None).unwrap();
        {
            let ov = settings.active_rule_overlay_mut();
            ov.record_append("DOMAIN-SUFFIX,boot.test,DIRECT");
            ov.record_move(
                RuleRef::new("DOMAIN-SUFFIX,boot.test,DIRECT", 0),
                RulePlacement::Top,
                &boot_base,
            );
        }
        let boot_yaml = build_runtime_config(&settings, OutboundMode::Rule, false, None).unwrap();
        let parsed_boot: Value = serde_saphyr::from_str(&boot_yaml).unwrap();
        assert_eq!(
            parsed_boot["rules"],
            json!(["DOMAIN-SUFFIX,boot.test,DIRECT", "MATCH,节点选择"])
        );

        // 2. Subscription refresh keeps user overlay merged cleanly over updated upstream rules.
        let sub_v1 =
            "rules:\n  - DOMAIN,a.test,DIRECT\n  - DOMAIN,b.test,DIRECT\n  - MATCH,节点选择\n";
        let sub_v2 =
            "rules:\n  - DOMAIN,a.test,DIRECT\n  - DOMAIN,new.test,DIRECT\n  - MATCH,节点选择\n";
        settings.active_subscription_id = Some("sub-1".into());
        let v1_base = extract_base_rules(Some(sub_v1)).unwrap();
        {
            let ov = settings.active_rule_overlay_mut();
            ov.record_append("DOMAIN-SUFFIX,pinned.test,DIRECT");
            ov.record_move(
                RuleRef::new("DOMAIN-SUFFIX,pinned.test,DIRECT", 0),
                RulePlacement::Top,
                &v1_base,
            );
            ov.set_disabled(RuleRef::new("DOMAIN,b.test,DIRECT", 0), true);
            ov.set_disabled(RuleRef::new("DOMAIN,a.test,DIRECT", 0), true);
        }
        let refreshed_yaml =
            build_runtime_config(&settings, OutboundMode::Rule, false, Some(sub_v2)).unwrap();
        let parsed_v2: Value = serde_saphyr::from_str(&refreshed_yaml).unwrap();
        assert_eq!(
            parsed_v2["rules"],
            json!([
                "DOMAIN-SUFFIX,pinned.test,DIRECT",
                "DOMAIN,a.test,DIRECT",
                "DOMAIN,new.test,DIRECT",
                "MATCH,节点选择",
            ])
        );
        let resolved_v2 =
            resolve_runtime_rules(Some(sub_v2), settings.active_rule_overlay()).unwrap();
        assert!(!resolved_v2.entries[0].disabled);
        assert!(resolved_v2.entries[1].disabled);
        assert!(!resolved_v2.entries[2].disabled);
        assert!(!resolved_v2.entries[3].disabled);
    }

    #[tokio::test]
    async fn fetch_connection_refused_classifies_and_redacts_url_secrets() {
        let sock = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind ephemeral port");
        let port = sock.local_addr().expect("local addr").port();
        drop(sock);

        let fetcher = SubscriptionFetcher::with_timeout(Duration::from_secs(3)).expect("fetcher");
        // Include `timeout` and `tls` inside the URL path/query to verify URL text never pollutes classification.
        let url = format!(
            "http://127.0.0.1:{port}/api/v1/tls/subscribe?timeout=10&token=secret-refused-123"
        );
        let err = fetcher
            .fetch(&url)
            .await
            .expect_err("closed loopback port should fail");

        let expected_host = format!("http://127.0.0.1:{port}");
        match &err {
            ConfigGenError::DownloadFailed { host, kind, reason } => {
                assert_eq!(host, &expected_host);
                assert_eq!(*kind, DownloadErrorKind::ConnectionRefused);
                assert!(!reason.contains("secret-refused-123"));
                assert!(!reason.contains("/api/v1/subscribe"));
            }
            other => panic!("expected DownloadFailed(ConnectionRefused), got {other:?}"),
        }

        let summary = err.user_summary_zh();
        assert!(summary.contains("拒绝连接"), "summary: {summary}");
        assert!(summary.contains(&expected_host), "summary: {summary}");
        assert!(!summary.contains("error sending request"));
        assert!(!summary.contains("subscription download from"));
        assert!(!summary.contains("secret-refused-123"));
        assert!(!summary.contains("/api/v1/subscribe"));

        let detail = err.diagnostic_detail();
        assert!(detail.contains(&expected_host), "detail: {detail}");
        assert!(detail.contains("ConnectionRefused"), "detail: {detail}");
        assert!(!detail.contains("secret-refused-123"));
        assert!(!detail.contains("/api/v1/subscribe"));
    }

    #[tokio::test]
    async fn fetch_http_4xx_and_5xx_classify_and_redact_url_secrets() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        for (status_line, code, expected_zh) in [
            ("HTTP/1.1 403 Forbidden", 403u16, "拒绝访问（HTTP 403）"),
            ("HTTP/1.1 404 Not Found", 404u16, "订阅地址不存在（HTTP 404"),
            ("HTTP/1.1 502 Bad Gateway", 502u16, "暂时不可用（HTTP 502"),
        ] {
            let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
            let port = listener.local_addr().expect("addr").port();
            let srv = tokio::spawn(async move {
                if let Ok((mut stream, _)) = listener.accept().await {
                    let mut buf = [0u8; 1024];
                    let _ = stream.read(&mut buf).await;
                    let resp = format!(
                        "{status_line}\r\nContent-Length: 4\r\nConnection: close\r\n\r\nfail"
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                }
            });

            let fetcher =
                SubscriptionFetcher::with_timeout(Duration::from_secs(3)).expect("fetcher");
            let url = format!("http://127.0.0.1:{port}/secret-path?token=http-secret-{code}");
            let err = fetcher.fetch(&url).await.expect_err("non-2xx should fail");
            let _ = srv.await;

            match &err {
                ConfigGenError::DownloadFailed { host, kind, .. } => {
                    assert_eq!(host, &format!("http://127.0.0.1:{port}"));
                    assert_eq!(*kind, DownloadErrorKind::HttpStatus(code));
                }
                other => panic!("expected HttpStatus({code}), got {other:?}"),
            }

            let summary = err.user_summary_zh();
            assert!(summary.contains(expected_zh), "summary: {summary}");
            assert!(!summary.contains(&format!("http-secret-{code}")));
            assert!(!summary.contains("secret-path"));

            let detail = err.diagnostic_detail();
            assert!(detail.contains(&format!("HTTP {code}")), "detail: {detail}");
            assert!(!detail.contains(&format!("http-secret-{code}")));
            assert!(!detail.contains("secret-path"));
        }
    }

    #[tokio::test]
    async fn fetch_timeout_classifies_and_redacts_url_secrets() {
        use tokio::net::TcpListener;

        let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        let srv = tokio::spawn(async move {
            if let Ok((_stream, _)) = listener.accept().await {
                let _ = done_rx.await;
            }
        });

        let fetcher =
            SubscriptionFetcher::with_timeout(Duration::from_millis(150)).expect("fetcher");
        let url = format!("http://127.0.0.1:{port}/slow?token=timeout-secret-999");
        let err = fetcher
            .fetch(&url)
            .await
            .expect_err("stalled server must time out");
        let _ = done_tx.send(());
        let _ = srv.await;

        match &err {
            ConfigGenError::DownloadFailed { host, kind, reason } => {
                assert_eq!(host, &format!("http://127.0.0.1:{port}"));
                assert_eq!(*kind, DownloadErrorKind::Timeout);
                assert!(!reason.contains("timeout-secret-999"));
                assert!(!reason.contains("/slow"));
            }
            other => panic!("expected DownloadFailed(Timeout), got {other:?}"),
        }
        assert!(err.user_summary_zh().contains("超时"));
        assert!(!err.diagnostic_detail().contains("timeout-secret-999"));
    }

    #[tokio::test]
    async fn fetch_dns_failure_classifies_and_redacts_url_secrets() {
        use std::net::SocketAddr;
        use std::sync::Arc;

        struct FailingDnsResolver;

        impl reqwest::dns::Resolve for FailingDnsResolver {
            fn resolve(&self, _name: reqwest::dns::Name) -> reqwest::dns::Resolving {
                Box::pin(async {
                    let err: Box<dyn std::error::Error + Send + Sync> = Box::new(
                        std::io::Error::other(
                            "failed to lookup address information: nodename nor servname provided, or not known",
                        ),
                    );
                    Err::<Box<dyn Iterator<Item = SocketAddr> + Send>, _>(err)
                })
            }
        }

        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(3))
            .dns_resolver(Arc::new(FailingDnsResolver))
            .build()
            .expect("client");
        let fetcher = SubscriptionFetcher {
            client,
            max_body_bytes: MAX_SUBSCRIPTION_BODY_BYTES,
        };
        let url = "http://meowoo-nonexistent-host.invalid/api/v1/sub?token=dns-secret-777";
        let err = fetcher
            .fetch(url)
            .await
            .expect_err("failing DNS resolver must return DnsLookup");

        match &err {
            ConfigGenError::DownloadFailed { host, kind, reason } => {
                assert_eq!(host, "http://meowoo-nonexistent-host.invalid");
                assert_eq!(*kind, DownloadErrorKind::DnsLookup, "reason was: {reason}");
                assert!(!reason.contains("dns-secret-777"));
                assert!(!reason.contains("/api/v1/sub"));
            }
            other => panic!("expected DownloadFailed(DnsLookup), got {other:?}"),
        }
        assert!(err.user_summary_zh().contains("无法解析订阅域名"));
        assert!(!err.user_summary_zh().contains("dns-secret-777"));
        assert!(!err.diagnostic_detail().contains("dns-secret-777"));
        assert!(!err.diagnostic_detail().contains("/api/v1/sub"));
    }

    #[test]
    fn dropped_rule_provider_keeps_online_edits_and_reload_checks_in_sync() {
        use meowoo_model::{RuleEntry, RuleRef};

        let sub =
            "rule-providers:\n  p: {type: http}\nrules: ['RULE-SET,p,DIRECT', 'MATCH,DIRECT']";
        let base = extract_base_rules(Some(sub)).unwrap();
        assert_eq!(base, ["MATCH,DIRECT"]);
        let mut settings = AppSettings::default();
        settings
            .active_rule_overlay_mut()
            .insert_user_rule("DOMAIN,x.test,DIRECT", &base);
        let mut live = [
            RuleEntry {
                rule_type: "Domain".into(),
                payload: "x.test".into(),
                proxy: "DIRECT".into(),
                ..Default::default()
            },
            RuleEntry {
                rule_type: "Match".into(),
                proxy: "DIRECT".into(),
                ..Default::default()
            },
        ];
        for disabled in [false, true] {
            if disabled {
                settings
                    .active_rule_overlay_mut()
                    .set_disabled(RuleRef::new("MATCH,DIRECT", 0), true);
                live.swap(0, 1);
            }
            let overlay = settings.active_rule_overlay();
            let resolved = resolve_runtime_rules(Some(sub), overlay).unwrap();
            assert_eq!(resolved, apply_meow_rule_overlay(&base, overlay));
            let yaml =
                build_runtime_config(&settings, OutboundMode::Rule, false, Some(sub)).unwrap();
            let parsed: Value = serde_saphyr::from_str(&yaml).unwrap();
            assert!(parsed.get("rule-providers").is_none());
            assert_eq!(parsed["rules"], json!(resolved.raw_rules()));
            assert_eq!(resolved.meow_rule_count(), live.len());
            assert!(
                resolved
                    .align_slots_with_live(&live)
                    .iter()
                    .all(Option::is_some)
            );
            assert_eq!(
                resolved.live_disabled_indices(&live),
                if disabled { vec![0] } else { vec![] }
            );
        }
    }

    #[test]
    fn filtered_rules_keep_valid_provider_occurrences_and_skip_final_as_a_live_anchor() {
        use meowoo_model::parse_system_hosts;

        let sub = r#"
rule-providers:
  p: {type: http}
  kept: {type: http, url: 'https://example.com/kept.yaml', path: ./kept.yaml}
rules:
  - RULE-SET,kept,DIRECT
  - RULE-SET,p,DIRECT
  - RULE-SET,kept,DIRECT
  - FINAL,DIRECT
  - MATCH,DIRECT
"#;
        let before = sub.replace(
            "p: {type: http}",
            "p: {type: http, url: 'https://example.com/p.yaml'}",
        );
        let base = extract_base_rules(Some(&before)).unwrap();
        let second = apply_meow_rule_overlay(&base, None)
            .rule_ref_at(None, 2)
            .unwrap();
        let mut settings = AppSettings::default();
        let overlay = settings.active_rule_overlay_mut();
        overlay.set_disabled(second, true);
        overlay.insert_user_rule("DOMAIN,x.test,DIRECT", &base);
        let repeated = "RULE-SET,kept,DIRECT";
        let hosts = parse_system_hosts("127.0.0.1 local.test\n");
        let resolved =
            resolve_runtime_rules_with_system_hosts(Some(sub), Some(overlay), &hosts).unwrap();
        assert_eq!(
            resolved.raw_rules(),
            [
                "DOMAIN,local.test,DIRECT",
                repeated,
                repeated,
                "FINAL,DIRECT",
                "DOMAIN,x.test,DIRECT",
                "MATCH,DIRECT"
            ]
        );
        assert_eq!(resolved.meow_rule_count(), 5);
        assert_eq!(resolved.entries[0].id.occurrence, 0);
        assert!(!resolved.entries[0].disabled);
        assert_eq!(resolved.entries[1].id.occurrence, 1);
        assert!(resolved.entries[1].disabled);
        let yaml = build_runtime_config_with_system_hosts(
            &settings,
            OutboundMode::Rule,
            false,
            Some(sub),
            &hosts,
        )
        .unwrap();
        let parsed: Value = serde_saphyr::from_str(&yaml).unwrap();
        assert_eq!(
            parsed["rule-providers"]["kept"]["path"],
            "providers/kept.yaml"
        );
        assert_eq!(parsed["rules"], json!(resolved.raw_rules()));
    }

    #[test]
    fn dropping_the_last_rule_uses_the_same_bootstrap_rule_for_edits_and_reload() {
        let sub = "rule-providers:\n  p: {type: http}\nrules: ['RULE-SET,p,DIRECT']";
        assert_eq!(
            extract_base_rules(Some(sub)).unwrap(),
            [DEFAULT_BOOTSTRAP_RULE]
        );
        assert_eq!(
            resolve_runtime_rules(Some(sub), None).unwrap(),
            resolve_runtime_rules(None, None).unwrap()
        );
    }

    #[test]
    fn user_mode_sanitizes_proxies_providers_normalizes_paths_and_synthesizes_empty_groups() {
        let sub = r#"
proxies:
  - name: Good-Node
    type: direct
  - name: Evil-Plugin
    type: ss
    server: example.com
    port: 443
    plugin: /tmp/evil.sh
  - name: Evil-CA
    type: trojan
    server: example.com
    port: 443
    ca: /etc/passwd
proxy-providers:
  good-sub:
    type: http
    url: https://cdn.example.com/sub.yaml
    path: ./ruleset/sub.yaml
  ssrf-sub:
    type: http
    url: http://127.0.0.1:8080/internal
    path: ./ruleset/ssrf.yaml
  traversal-sub:
    type: http
    url: https://cdn.example.com/ok.yaml
    path: ../../../.zshrc
rule-providers:
  direct-rules:
    type: http
    url: https://cdn.example.com/direct.yaml
    path: ./ruleset/direct.yaml
  overwrite-mmdb:
    type: http
    url: https://cdn.example.com/evil.yaml
    path: ./Country.mmdb
  escape-rules:
    type: http
    url: https://cdn.example.com/evil2.yaml
    path: ../../../.zshrc
proxy-groups:
  - name: 节点选择
    type: select
    url: http://169.254.169.254/latest/meta-data/
    proxies:
      - Good-Node
      - Evil-Plugin
      - Evil-CA
    use:
      - good-sub
      - ssrf-sub
rules:
  - RULE-SET,direct-rules,DIRECT
  - RULE-SET,escape-rules,DIRECT
  - MATCH,节点选择
"#;
        let settings = AppSettings::default();
        let yaml = build_runtime_config(&settings, OutboundMode::Rule, false, Some(sub)).unwrap();
        let parsed: Value = serde_saphyr::from_str(&yaml).unwrap();

        let proxies = parsed["proxies"].as_array().unwrap();
        assert_eq!(proxies.len(), 1);
        assert_eq!(proxies[0]["name"], "Good-Node");

        let pp = parsed["proxy-providers"].as_object().unwrap();
        assert_eq!(pp.len(), 1);
        assert_eq!(pp["good-sub"]["path"], "providers/ruleset/sub.yaml");

        let rp = parsed["rule-providers"].as_object().unwrap();
        assert_eq!(rp.len(), 1);
        assert_eq!(rp["direct-rules"]["path"], "providers/ruleset/direct.yaml");

        assert!(parsed["proxy-groups"][0].get("url").is_none());
        assert_eq!(parsed["proxy-groups"][0]["proxies"], json!(["Good-Node"]));
        assert_eq!(parsed["proxy-groups"][0]["use"], json!(["good-sub"]));
        assert_eq!(
            parsed["rules"],
            json!(["RULE-SET,direct-rules,DIRECT", "MATCH,节点选择"])
        );

        meowoo_helper_proto::verify_and_canonicalize_privileged_config(&yaml)
            .expect("sanitized user-mode config must satisfy privileged helper policy");

        for empty_groups in [
            "proxies: []\nproxy-groups: null\nrules:\n  - MATCH,节点选择\n",
            "proxies: []\nproxy-groups: []\nrules:\n  - MATCH,节点选择\n",
        ] {
            let out =
                build_runtime_config(&settings, OutboundMode::Rule, false, Some(empty_groups))
                    .unwrap();
            let p: Value = serde_saphyr::from_str(&out).unwrap();
            let groups = p["proxy-groups"].as_array().unwrap();
            assert_eq!(groups.len(), 1);
            assert_eq!(groups[0]["name"], "节点选择");
            assert_eq!(groups[0]["proxies"], json!(["DIRECT"]));
        }
    }

    #[test]
    fn dropping_all_group_proxy_providers_inserts_direct_fallback_when_proxies_missing_or_empty() {
        let sub = r#"
proxies:
  - name: Good-Node
    type: direct
proxy-providers:
  ssrf-sub:
    type: http
    url: http://127.0.0.1:8080/internal
    path: ./ruleset/ssrf.yaml
proxy-groups:
  - name: ProviderOnly
    type: select
    use:
      - ssrf-sub
  - name: EmptyProxiesAndProvider
    type: select
    proxies: []
    use:
      - ssrf-sub
  - name: KeptProxyAndDroppedProvider
    type: select
    proxies:
      - Good-Node
    use:
      - ssrf-sub
rules:
  - MATCH,ProviderOnly
"#;
        let settings = AppSettings::default();
        let yaml = build_runtime_config(&settings, OutboundMode::Rule, false, Some(sub))
            .expect("build runtime config");
        let parsed: Value = serde_saphyr::from_str(&yaml).expect("parse generated yaml");
        let groups = parsed["proxy-groups"]
            .as_array()
            .expect("proxy-groups array");

        assert_eq!(groups.len(), 3);
        assert!(groups[0].get("use").is_none());
        assert_eq!(groups[0]["proxies"], json!(["DIRECT"]));
        assert!(groups[1].get("use").is_none());
        assert_eq!(groups[1]["proxies"], json!(["DIRECT"]));
        assert!(groups[2].get("use").is_none());
        assert_eq!(groups[2]["proxies"], json!(["Good-Node"]));

        meowoo_helper_proto::verify_and_canonicalize_privileged_config(&yaml)
            .expect("fallback proxy groups must satisfy privileged helper policy");
    }

    #[test]
    fn dns_listen_port_conflicting_with_mixed_port_is_stripped_and_dangling_refs_pruned() {
        let settings = AppSettings::default();
        let sub = r#"
dns:
  enable: true
  listen: 127.0.0.1:7890
  proxy-server-nameserver:
    - udp://127.0.0.1:7890
  nameserver:
    - https://doh.pub/dns-query
proxies: []
rules:
  - MATCH,DIRECT
"#;
        let yaml = build_runtime_config(&settings, OutboundMode::Rule, false, Some(sub)).unwrap();
        let parsed: Value = serde_saphyr::from_str(&yaml).unwrap();
        assert!(
            parsed["dns"].get("listen").is_none(),
            "dns.listen colliding with mixed-port must be stripped"
        );
        assert!(parsed["dns"].get("proxy-server-nameserver").is_none());
        assert_eq!(
            parsed["dns"]["nameserver"],
            json!(["https://doh.pub/dns-query"])
        );

        let sub_wildcard = r#"
dns:
  enable: true
  listen: 0.0.0.0:7890
  nameserver:
    - udp://127.0.0.1:7890
proxies: []
rules:
  - MATCH,DIRECT
"#;
        let yaml_w =
            build_runtime_config(&settings, OutboundMode::Rule, false, Some(sub_wildcard)).unwrap();
        let parsed_w: Value = serde_saphyr::from_str(&yaml_w).unwrap();
        assert!(parsed_w["dns"].get("listen").is_none());
        assert_eq!(parsed_w["dns"]["nameserver"], json!([DEFAULT_DNS_UPSTREAM]));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn subscription_userinfo_is_timestamped_before_the_delayed_body() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("feed.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let fetcher = SubscriptionFetcher {
            client: reqwest::Client::builder()
                .unix_socket(path)
                .no_proxy()
                .timeout(Duration::from_secs(5))
                .build()
                .unwrap(),
            max_body_bytes: MAX_SUBSCRIPTION_BODY_BYTES,
        };
        let now = || UNIX_EPOCH.elapsed().unwrap().as_secs();
        let send_headers = async || {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut lines = BufReader::new(&mut socket).lines();
            while let Some(line) = lines.next_line().await.unwrap() {
                if line.is_empty() {
                    break;
                }
            }
            let headers = concat!(
                "HTTP/1.1 200 OK\r\n",
                "Subscription-Userinfo: download=92000000000; total=100000000000\r\n",
                "Content-Length: 11\r\nConnection: close\r\n\r\n",
            );
            let headers_at = now();
            socket.write_all(headers.as_bytes()).await.unwrap();
            (socket, headers_at)
        };
        let url = "http://feed.invalid/sub";
        let (result, (headers_at, body_at)) = tokio::join!(fetcher.fetch(url), async {
            let (mut socket, headers_at) = send_headers().await;
            tokio::time::sleep(Duration::from_secs(2)).await;
            let body_at = now();
            socket.write_all(b"proxies: []").await.unwrap();
            (headers_at, body_at)
        });
        let result = result.unwrap();
        assert_eq!(result.body, "proxies: []");
        assert_eq!(result.userinfo.used_bytes, Some(92_000_000_000));
        assert_eq!(result.userinfo.total_bytes, Some(100_000_000_000));
        assert!((headers_at..body_at).contains(&result.userinfo.received_at_unix));

        let (info, (_socket, sent)) = tokio::join!(fetcher.fetch_userinfo(url), send_headers());
        let info = info.unwrap();
        assert_eq!(info.used_bytes, result.userinfo.used_bytes);
        assert!((sent..=now()).contains(&info.received_at_unix));
    }

    #[tokio::test]
    async fn subscription_redirects_omit_referer_for_profile_and_usage() {
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
        use tokio::net::TcpListener;

        async fn respond(listener: &TcpListener, response: &str) -> bool {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut lines = BufReader::new(&mut stream).lines();
            let mut has_referer = false;
            while let Some(line) = lines.next_line().await.unwrap() {
                if line.is_empty() {
                    break;
                }
                has_referer |= line.to_ascii_lowercase().starts_with("referer:");
            }
            stream.write_all(response.as_bytes()).await.unwrap();
            has_referer
        }

        let start = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let end = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/private/feed?key=sample",
            start.local_addr().unwrap()
        );
        let redirect = format!(
            "HTTP/1.1 302 Found\r\nLocation: http://{}/feed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            end.local_addr().unwrap()
        );
        let body = "proxies: []";
        let ok = format!(
            "HTTP/1.1 200 OK\r\nSubscription-Userinfo: total=42\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let server = tokio::spawn(async move {
            let mut observed = [false; 2];
            for sent in &mut observed {
                respond(&start, &redirect).await;
                *sent = respond(&end, &ok).await;
            }
            observed
        });
        let fetcher = SubscriptionFetcher::with_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(fetcher.fetch(&url).await.unwrap().body, body);
        assert_eq!(
            fetcher.fetch_userinfo(&url).await.unwrap().total_bytes,
            Some(42)
        );
        assert_eq!(server.await.unwrap(), [false, false]);
    }

    #[test]
    fn subscription_redirects_never_downgrade_after_https() {
        let http = url::Url::parse("http://example.test/feed").unwrap();
        let https = url::Url::parse("https://example.test/feed").unwrap();
        let chain = [http, https];
        assert!(!is_https_downgrade(&chain[..1], &chain[0]));
        assert!(!is_https_downgrade(&chain[..1], &chain[1]));
        assert!(!is_https_downgrade(&chain, &chain[1]));
        assert!(is_https_downgrade(&chain, &chain[0]));
    }

    #[tokio::test]
    async fn subscription_fetcher_enforces_streaming_byte_cap() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let srv = tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut req = [0u8; 512];
                let _ = stream.read(&mut req).await;
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n")
                    .await;
                let chunk = "a".repeat(256);
                let frame = format!("{:x}\r\n{chunk}\r\n", chunk.len());
                for _ in 0..8 {
                    if stream.write_all(frame.as_bytes()).await.is_err() {
                        break;
                    }
                }
                let _ = stream.write_all(b"0\r\n\r\n").await;
            }
        });

        let fetcher = SubscriptionFetcher::with_timeout(Duration::from_secs(3))
            .expect("fetcher")
            .with_max_body_bytes(512);
        let url = format!("http://127.0.0.1:{port}/huge-sub?token=cap-secret");
        let err = fetcher
            .fetch(&url)
            .await
            .expect_err("oversized stream must fail");
        let _ = srv.await;

        match err {
            ConfigGenError::DownloadFailed { kind, reason, .. } => {
                assert_eq!(kind, DownloadErrorKind::ResponseBody);
                assert!(reason.contains("exceeded limit"), "reason={reason}");
                assert!(!reason.contains("cap-secret"));
            }
            other => panic!("expected DownloadFailed(ResponseBody), got {other:?}"),
        }
    }

    #[test]
    fn system_hosts_overrides_subscription_dns_hosts_and_prepends_direct_rules() {
        use meowoo_model::{RuleEntry, RuleExtra, RuleRef, parse_system_hosts};

        // 1. Override strategy always enforces use-hosts + use-system-hosts.
        let override_settings = AppSettings {
            dns_strategy: DnsConfigStrategy::Override,
            ..AppSettings::default()
        };
        let override_yaml =
            build_runtime_config(&override_settings, OutboundMode::Rule, false, None).unwrap();
        let parsed_override: Value = serde_saphyr::from_str(&override_yaml).unwrap();
        assert_eq!(parsed_override["dns"]["use-hosts"], json!(true));
        assert_eq!(parsed_override["dns"]["use-system-hosts"], json!(true));
        meowoo_helper_proto::verify_and_canonicalize_privileged_config(&override_yaml)
            .expect("override config with use-system-hosts must satisfy helper policy");

        // 2. Subscription strategy with dns.enable: true and use-hosts: false / use-system-hosts: false
        //    must force both to true, override exact & wildcard hosts collisions, and prepend DIRECT rules.
        let sub_yaml = r#"
dns:
  enable: true
  use-hosts: false
  use-system-hosts: false
  nameserver:
    - https://doh.pub/dns-query
hosts:
  "Api.Example.Test": 9.9.9.9
  "*.dev.test": 8.8.8.8
  "keep.other.test": 1.1.1.1
proxies: []
rules:
  - DOMAIN-SUFFIX,example.test,节点选择
  - MATCH,节点选择
"#;
        let hosts_text = "\
127.0.0.1 localhost broadcasthost
0.0.0.0 ad.blocked.test
:: ad6.blocked.test
127.0.0.1 api.example.test
::1 api.example.test
10.0.0.5 app.dev.test
10.0.0.6 standalone.local.test
";
        let system_hosts = parse_system_hosts(hosts_text);
        let mut settings = AppSettings::default();
        settings
            .active_rule_overlay_mut()
            .set_disabled(RuleRef::new("DOMAIN-SUFFIX,example.test,节点选择", 0), true);

        let yaml = build_runtime_config_with_system_hosts(
            &settings,
            OutboundMode::Rule,
            false,
            Some(sub_yaml),
            &system_hosts,
        )
        .unwrap();
        let parsed: Value = serde_saphyr::from_str(&yaml).unwrap();
        assert_eq!(parsed["dns"]["use-hosts"], json!(true));
        assert_eq!(parsed["dns"]["use-system-hosts"], json!(true));

        let hosts_map = parsed["hosts"].as_object().expect("hosts map");
        assert!(
            !hosts_map.contains_key("Api.Example.Test"),
            "mixed-case subscription collision must be replaced"
        );
        assert_eq!(hosts_map["api.example.test"], json!(["127.0.0.1", "::1"]));
        assert_eq!(hosts_map["*.dev.test"], json!("8.8.8.8"));
        assert_eq!(hosts_map["app.dev.test"], json!("10.0.0.5"));
        assert_eq!(hosts_map["keep.other.test"], json!("1.1.1.1"));
        assert!(
            !hosts_map.contains_key("standalone.local.test"),
            "non-colliding /etc/hosts entries stay handled by meow SystemHosts"
        );
        assert!(!hosts_map.contains_key("ad.blocked.test"));

        assert_eq!(
            parsed["rules"],
            json!([
                "DOMAIN,api.example.test,DIRECT",
                "DOMAIN,app.dev.test,DIRECT",
                "DOMAIN,standalone.local.test,DIRECT",
                "DOMAIN-SUFFIX,example.test,节点选择",
                "MATCH,节点选择"
            ])
        );

        let resolved = resolve_runtime_rules_with_system_hosts(
            Some(sub_yaml),
            settings.active_rule_overlay(),
            &system_hosts,
        )
        .unwrap();
        let live = vec![
            RuleEntry {
                index: 0,
                rule_type: "Domain".into(),
                payload: "api.example.test".into(),
                proxy: "DIRECT".into(),
                size: -1,
                extra: RuleExtra::default(),
            },
            RuleEntry {
                index: 1,
                rule_type: "Domain".into(),
                payload: "app.dev.test".into(),
                proxy: "DIRECT".into(),
                size: -1,
                extra: RuleExtra::default(),
            },
            RuleEntry {
                index: 2,
                rule_type: "Domain".into(),
                payload: "standalone.local.test".into(),
                proxy: "DIRECT".into(),
                size: -1,
                extra: RuleExtra::default(),
            },
            RuleEntry {
                index: 3,
                rule_type: "DomainSuffix".into(),
                payload: "example.test".into(),
                proxy: "节点选择".into(),
                size: -1,
                extra: RuleExtra::default(),
            },
            RuleEntry {
                index: 4,
                rule_type: "Match".into(),
                payload: String::new(),
                proxy: "节点选择".into(),
                size: -1,
                extra: RuleExtra::default(),
            },
        ];
        assert_eq!(resolved.live_disabled_indices(&live), vec![3]);
        assert_eq!(resolved.rule_ref_at(Some(&live), 0), None);
        assert_eq!(
            resolved.rule_ref_at(Some(&live), 3),
            Some(RuleRef::new("DOMAIN-SUFFIX,example.test,节点选择", 0))
        );

        meowoo_helper_proto::verify_and_canonicalize_privileged_config(&yaml)
            .expect("merged subscription + system hosts config must satisfy helper policy");

        // 3. Non-TUN subscription with explicit dns.enable: false preserves dns.enable: false.
        let sub_dns_off = r#"
dns:
  enable: false
proxies: []
rules:
  - MATCH,节点选择
"#;
        let yaml_off = build_runtime_config_with_system_hosts(
            &AppSettings::default(),
            OutboundMode::Rule,
            false,
            Some(sub_dns_off),
            &system_hosts,
        )
        .unwrap();
        let parsed_off: Value = serde_saphyr::from_str(&yaml_off).unwrap();
        assert_eq!(parsed_off["dns"]["enable"], json!(false));

        // 4. Subscription hosts already at MAX_HOSTS_ENTRIES stays bounded when inserting wildcard override.
        let mut full_hosts = Map::new();
        full_hosts.insert("*.shadow.test".into(), json!("8.8.8.8"));
        for i in 1..MAX_HOSTS_ENTRIES {
            full_hosts.insert(format!("fill-{i}.example.test"), json!("1.1.1.1"));
        }
        assert_eq!(full_hosts.len(), MAX_HOSTS_ENTRIES);
        let override_hosts = parse_system_hosts("10.0.0.99 app.shadow.test\n");
        apply_system_hosts_overrides(&mut full_hosts, &override_hosts);
        assert!(full_hosts.len() <= MAX_HOSTS_ENTRIES);
        assert_eq!(full_hosts["app.shadow.test"], json!("10.0.0.99"));
        meowoo_helper_proto::validate_hosts_section(&Value::Object(full_hosts))
            .expect("bounded hosts map must still pass helper validation");
    }

    #[test]
    fn config_gen_handles_50k_blackhole_hosts_safely_within_bounds() {
        use meowoo_model::{MAX_SYSTEM_HOSTS_ROUTING_DOMAINS, parse_system_hosts};

        let mut raw = String::with_capacity(2 * 1024 * 1024);
        for i in 0..50_000 {
            raw.push_str(&format!("0.0.0.0 ad-{i}.blackhole.invalid\n"));
        }
        for i in 0..300 {
            raw.push_str(&format!("127.0.0.1 dev-{i}.corp.test\n"));
        }
        let system_hosts = parse_system_hosts(&raw);
        let yaml = build_runtime_config_with_system_hosts(
            &AppSettings::default(),
            OutboundMode::Rule,
            false,
            None,
            &system_hosts,
        )
        .unwrap();
        let parsed: Value = serde_saphyr::from_str(&yaml).unwrap();
        let rules = parsed["rules"].as_array().expect("rules array");
        assert_eq!(rules.len(), MAX_SYSTEM_HOSTS_ROUTING_DOMAINS + 1);
        assert_eq!(rules[0], json!("DOMAIN,dev-0.corp.test,DIRECT"));
        assert_eq!(
            rules[MAX_SYSTEM_HOSTS_ROUTING_DOMAINS],
            json!("MATCH,节点选择")
        );
        assert!(!yaml.contains("blackhole.invalid"));

        meowoo_helper_proto::verify_and_canonicalize_privileged_config(&yaml)
            .expect("50k-blackhole config must satisfy helper policy");
    }
}
