//! Subscription whitelist config builder and direct subscription fetcher.
//!
//! Only `proxies`, `proxy-groups`, `proxy-providers`, `rules`, `rule-providers`, `sub-rules`,
//! plus sanitized `dns` / `hosts` under `DnsConfigStrategy::Subscription`, are taken from
//! subscription YAML; Meowoo owns every other runtime key.

use std::collections::BTreeMap;
use std::error::Error as StdError;
use std::io::ErrorKind as IoErrorKind;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use meowoo_helper_proto::{
    ALLOWED_LAN_SOURCES, SAFE_SUBSCRIPTION_DNS_KEYS, sanitize_hosts_map, validate_dns_listen,
};
use meowoo_model::format::{redact_subscription_url, redact_urls_in_text};
use meowoo_model::{
    AppSettings, DEFAULT_DNS_UPSTREAM, DnsConfigStrategy, OutboundMode, ResolvedRules, RuleOverlay,
    apply_rule_overlay,
};
use serde_json::{Map, Value, json};
use thiserror::Error;

const DEFAULT_BOOTSTRAP_RULE: &str = "MATCH,节点选择";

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
    #[error("YAML parse error: {0}")]
    YamlParse(String),
    #[error("YAML serialize error: {0}")]
    YamlSerialize(String),
    #[error("subscription root must be a YAML mapping")]
    NotAMapping,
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
            Self::YamlParse(_) | Self::YamlSerialize(_) | Self::NotAMapping => {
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

/// Extracts the base `rules` list from a subscription YAML (or the default bootstrap rule when
/// no subscription or no `rules` array is present).
pub fn extract_base_rules(subscription_yaml: Option<&str>) -> Result<Vec<String>, ConfigGenError> {
    let Some(raw_yaml) = subscription_yaml else {
        return Ok(vec![DEFAULT_BOOTSTRAP_RULE.into()]);
    };
    let parsed: Value =
        serde_saphyr::from_str(raw_yaml).map_err(|e| ConfigGenError::YamlParse(e.to_string()))?;
    let Value::Object(map) = parsed else {
        return Err(ConfigGenError::NotAMapping);
    };
    Ok(extract_base_rules_from_map(&map))
}

fn extract_base_rules_from_map(map: &Map<String, Value>) -> Vec<String> {
    match map.get("rules") {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect(),
        _ => vec![DEFAULT_BOOTSTRAP_RULE.into()],
    }
}

/// Resolves the merged runtime rule list (and disabled flags) for a subscription + optional overlay.
pub fn resolve_runtime_rules(
    subscription_yaml: Option<&str>,
    overlay: Option<&RuleOverlay>,
) -> Result<ResolvedRules, ConfigGenError> {
    let base = extract_base_rules(subscription_yaml)?;
    Ok(apply_rule_overlay(&base, overlay))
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
    build_runtime_config_with_overlay(
        settings,
        mode,
        tun_enabled,
        subscription_yaml,
        settings.active_rule_overlay(),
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

fn build_subscription_dns_block(sub_dns: &Map<String, Value>, tun_enabled: bool) -> Option<Value> {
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
                clean.insert("listen".into(), Value::String(addr));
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
    if dns_enabled && !has_non_empty_nameserver(&clean) {
        return None;
    }
    Some(Value::Object(clean))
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
    let sub_map = match subscription_yaml {
        Some(raw_yaml) => {
            let parsed: Value = serde_saphyr::from_str(raw_yaml)
                .map_err(|e| ConfigGenError::YamlParse(e.to_string()))?;
            let Value::Object(map) = parsed else {
                return Err(ConfigGenError::NotAMapping);
            };
            Some(map)
        }
        None => None,
    };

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
            .and_then(|sub_dns| build_subscription_dns_block(sub_dns, tun_enabled))
            .unwrap_or_else(|| build_override_dns_block(settings)),
        DnsConfigStrategy::Override => build_override_dns_block(settings),
    };
    out.insert("dns".into(), dns_block);

    if settings.dns_strategy == DnsConfigStrategy::Subscription
        && let Some(hosts_val) = sub_map.as_ref().and_then(|map| map.get("hosts"))
        && let Some(clean_hosts) = sanitize_hosts_map(hosts_val)
    {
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

    // Subscription-owned keys (strictly filtered through SUBSCRIPTION_WHITELIST)
    let mut has_groups = false;
    let mut base_rules = vec![DEFAULT_BOOTSTRAP_RULE.to_string()];
    if let Some(map) = sub_map.as_ref() {
        base_rules = extract_base_rules_from_map(map);
        for &allowed in SUBSCRIPTION_WHITELIST {
            if allowed == "rules" {
                continue;
            }
            if let Some(val) = map.get(allowed) {
                if allowed == "proxy-groups" {
                    has_groups = true;
                }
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

    let resolved_rules = apply_rule_overlay(&base_rules, overlay);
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
}

impl SubscriptionFetcher {
    pub fn new() -> Result<Self, ConfigGenError> {
        Self::with_timeout(Duration::from_secs(20))
    }

    pub fn with_timeout(timeout: Duration) -> Result<Self, ConfigGenError> {
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(timeout)
            .user_agent("clash.meta/meowoo")
            .build()
            .map_err(|e| ConfigGenError::DownloadFailed {
                host: "client".into(),
                kind: DownloadErrorKind::ClientInit,
                reason: format_reqwest_diagnostic(&e.without_url()),
            })?;
        Ok(Self { client })
    }

    pub async fn fetch(&self, url: &str) -> Result<SubscriptionFetchResult, ConfigGenError> {
        let host = redact_subscription_url(url);
        let resp = self.client.get(url).send().await.map_err(|e| {
            let e = e.without_url();
            let kind = classify_reqwest_error(&e);
            let reason = format_reqwest_diagnostic(&e);
            ConfigGenError::DownloadFailed {
                host: host.clone(),
                kind,
                reason,
            }
        })?;
        if !resp.status().is_success() {
            let status = resp.status();
            return Err(ConfigGenError::DownloadFailed {
                host,
                kind: DownloadErrorKind::HttpStatus(status.as_u16()),
                reason: format!("HTTP {status}"),
            });
        }
        let userinfo = resp
            .headers()
            .get("subscription-userinfo")
            .and_then(|v| v.to_str().ok())
            .map(parse_subscription_userinfo)
            .unwrap_or_default();
        let body = resp.text().await.map_err(|e| {
            let kind = if e.is_timeout() {
                DownloadErrorKind::Timeout
            } else {
                DownloadErrorKind::ResponseBody
            };
            let reason = format_reqwest_diagnostic(&e.without_url());
            ConfigGenError::DownloadFailed { host, kind, reason }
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
        let host = redact_subscription_url(url);
        let resp = self.client.get(url).send().await.map_err(|e| {
            let e = e.without_url();
            let kind = classify_reqwest_error(&e);
            let reason = format_reqwest_diagnostic(&e);
            ConfigGenError::DownloadFailed {
                host: host.clone(),
                kind,
                reason,
            }
        })?;
        if !resp.status().is_success() {
            let status = resp.status();
            return Err(ConfigGenError::DownloadFailed {
                host,
                kind: DownloadErrorKind::HttpStatus(status.as_u16()),
                reason: format!("HTTP {status}"),
            });
        }
        let userinfo = resp
            .headers()
            .get("subscription-userinfo")
            .and_then(|v| v.to_str().ok())
            .map(parse_subscription_userinfo)
            .unwrap_or_default();
        Ok(userinfo)
    }
}

/// Normalizes a Clash YAML profile, plaintext node-URI list, or Base64 subscription body
/// into a validated Clash YAML string and returns `(yaml, node_count)`.
pub fn normalize_profile_content(raw: &str) -> Result<(String, usize), ConfigGenError> {
    if let Ok(Value::Object(map)) = serde_saphyr::from_str::<Value>(raw) {
        let is_clash = map.contains_key("proxies")
            || map.contains_key("proxy-groups")
            || map.contains_key("proxy-providers")
            || map.contains_key("rules");
        if is_clash {
            let count = map
                .get("proxies")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            return Ok((raw.to_string(), count));
        }
    }
    if let Some((yaml, count)) = crate::uri_convert::convert_uri_subscription_to_yaml(raw) {
        return Ok((yaml, count));
    }
    Err(ConfigGenError::NotAMapping)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let fetcher = SubscriptionFetcher { client };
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
}
