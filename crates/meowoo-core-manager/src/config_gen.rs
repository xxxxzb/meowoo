//! Subscription whitelist config builder and direct subscription fetcher.
//!
//! Only `proxies`, `proxy-groups`, `proxy-providers`, `rules`, `rule-providers`, `sub-rules`,
//! plus sanitized `dns` / `hosts` under `DnsConfigStrategy::Subscription`, are taken from
//! subscription YAML; Meowoo owns every other runtime key.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::error::Error as StdError;
use std::io::ErrorKind as IoErrorKind;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, UNIX_EPOCH};

use meowoo_helper_proto::config_policy::{
    is_nameserver_key, normalize_key, sanitize_subscription_providers as sanitize_providers,
};
use meowoo_helper_proto::{
    ALLOWED_LAN_SOURCES, MAX_HOSTS_ENTRIES, MAX_HOSTS_VALUES_PER_ENTRY, SAFE_SUBSCRIPTION_DNS_KEYS,
    is_dns_loopback, parse_yaml_no_duplicate_keys, sanitize_hosts_map, validate_delay_probe_url,
    validate_proxy_entry,
};
use meowoo_model::format::{redact_subscription_url, redact_urls_in_text};
use meowoo_model::rule_overlay::{apply_meow_rule_overlay, rule_references_provider};
use meowoo_model::settings::alias_repeats_credential_field;
use meowoo_model::{
    AppSettings, DEFAULT_DNS_UPSTREAM, DnsConfigStrategy, OutboundMode, ResolvedRules, RuleOverlay,
    RulePlacement, RuleRef, SystemHostsSnapshot, hosts_pattern_matches_domain,
};
use serde_json::{Map, Value, json};
use thiserror::Error;

const DEFAULT_BOOTSTRAP_RULE: &str = "MATCH,节点选择";
/// Hard byte cap on remote subscription HTTP responses (16 MiB) to prevent OOM on hostile feeds.
pub const MAX_SUBSCRIPTION_BODY_BYTES: usize = 16 * 1024 * 1024;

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

type ConfigResult<T = ()> = Result<T, ConfigGenError>;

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
            _ => redact_urls_in_text(&self.to_string()),
        }
    }
}

fn format_download_kind_zh(target: &str, kind: DownloadErrorKind) -> String {
    use DownloadErrorKind::*;
    let (subject, detail) = match kind {
        ClientInit => return "初始化网络下载客户端失败，请稍后重试。".into(),
        InvalidUrl => return "订阅链接格式无效，请检查后重新输入。".into(),
        Timeout => ("连接订阅服务器", "超时，请检查网络连接或稍后重试。"),
        DnsLookup => (
            "无法解析订阅域名",
            "，请检查订阅链接是否正确以及当前 DNS 设置。",
        ),
        ConnectionRefused => (
            "无法连接到订阅服务器",
            "，目标地址拒绝连接，请检查链接或服务状态。",
        ),
        Tls => (
            "与订阅服务器",
            "建立安全连接（TLS）失败，请检查系统时间或证书配置。",
        ),
        Connection => ("无法连接到订阅服务器", "，请检查网络连接后重试。"),
        Redirect => ("订阅地址", "重定向异常，请检查订阅链接是否有效。"),
        ResponseBody => ("读取订阅服务器", "返回内容失败，请检查网络连接后重试。"),
        Other => ("下载订阅失败", "，请检查链接或网络连接后重试。"),
        HttpStatus(code) => {
            let (summary, advice) = match code {
                401 | 403 => {
                    return format!(
                        "订阅服务器（{target}）拒绝访问（HTTP {code}），请检查订阅链接是否有效或已过期。"
                    );
                }
                429 => {
                    return format!("订阅服务器（{target}）请求过于频繁（HTTP 429），请稍后再试。");
                }
                404 => ("订阅地址不存在", "核对订阅链接是否正确"),
                400..=499 => ("订阅请求被服务器拒绝", "检查订阅链接是否有效"),
                500..=599 => ("订阅服务器暂时不可用", "稍后重试"),
                _ => ("订阅服务器返回异常状态", "稍后重试"),
            };
            return format!("{summary}（HTTP {code}，{target}），请{advice}。");
        }
    };
    format!("{subject}（{target}）{detail}")
}

pub(crate) fn http_diagnostic(err: &reqwest::Error) -> (DownloadErrorKind, String) {
    use DownloadErrorKind::*;
    let mut refused = false;
    let mut timed_out = false;
    let mut parts = Vec::new();
    let root: &(dyn StdError + 'static) = err;
    for source in std::iter::successors(Some(root), |&cause| cause.source()) {
        if let Some(io) = source.downcast_ref::<std::io::Error>() {
            refused |= io.kind() == IoErrorKind::ConnectionRefused;
            timed_out |= io.kind() == IoErrorKind::TimedOut;
        }
        let message = redact_urls_in_text(&source.to_string());
        if !message.is_empty() && parts.last() != Some(&message) {
            parts.push(message);
        }
    }
    let reason = match parts.len() {
        0 => "unknown HTTP client error".into(),
        1 => parts.remove(0),
        _ => parts.join(": "),
    };
    drop(parts);
    let kind = if err.is_timeout() {
        Timeout
    } else if err.is_redirect() {
        Redirect
    } else if err.is_builder() {
        InvalidUrl
    } else if let Some(status) = err.status() {
        HttpStatus(status.as_u16())
    } else {
        let lower = reason.to_ascii_lowercase();
        let contains = |words: &[&str]| words.iter().any(|word| lower.contains(word));
        if timed_out || contains(&["timed out", "timeout"]) {
            Timeout
        } else if refused || lower.contains("connection refused") {
            ConnectionRefused
        } else if contains(&[
            "dns error",
            "nodename nor servname",
            "name or service not known",
            "no such host",
            "temporary failure in name resolution",
            "lookup address",
            "resolve dns",
        ]) {
            DnsLookup
        } else if contains(&[
            "certificate",
            "unknown issuer",
            "tls",
            "ssl",
            "handshake",
            "webpki",
        ]) {
            Tls
        } else if err.is_body() || err.is_decode() {
            ResponseBody
        } else if err.is_connect()
            || contains(&[
                "connection closed before message completed",
                "connection reset",
                "broken pipe",
                "unexpected eof",
                "network is unreachable",
                "host is unreachable",
                "tcp connect error",
            ])
        {
            Connection
        } else {
            Other
        }
    };
    (kind, reason)
}

fn without_bom(s: &str) -> &str {
    s.strip_prefix('\u{feff}').unwrap_or(s)
}

fn parse_subscription_map(subscription_yaml: Option<&str>) -> ConfigResult<Map<String, Value>> {
    let Some(raw_yaml) = subscription_yaml else {
        return Ok(Map::new());
    };
    match parse_yaml_no_duplicate_keys(without_bom(raw_yaml)).map_err(ConfigGenError::YamlParse)? {
        Value::Object(map) => Ok(map),
        _ => Err(ConfigGenError::NotAMapping),
    }
}

fn prune_dns_sets(dns: &mut Map<String, Value>, removed: &HashSet<String>) {
    let surviving_key = |entry: &str, changed_only: bool| {
        let (kind, names) = entry.trim().split_once(':')?;
        let names = names.split(',').map(str::trim).filter(|s| !s.is_empty());
        if !kind.eq_ignore_ascii_case("rule-set")
            || (changed_only && !names.clone().any(|name| removed.contains(name)))
        {
            return None;
        }
        let mut key = String::new();
        for name in names.filter(|name| !removed.contains(*name)) {
            key.push_str(if key.is_empty() { "rule-set:" } else { "," });
            key.push_str(name);
        }
        Some(key)
    };
    for key in ["nameserver-policy", "proxy-server-nameserver-policy"] {
        let Some(Value::Object(policy)) = dns.get_mut(key) else {
            continue;
        };
        let mut shortened = BTreeMap::new();
        policy.retain(|key, value| {
            let Some(target) = surviving_key(key, true) else {
                return true;
            };
            if !target.is_empty() {
                shortened.entry(target).or_insert_with(|| value.take());
            }
            false
        });
        if !shortened.is_empty() {
            for key in policy.keys().filter_map(|name| surviving_key(name, false)) {
                shortened.remove(&key);
            }
            policy.extend(shortened);
        }
    }
    let prune = |entries: Option<&mut Value>, rules: bool| {
        if let Some(Value::Array(lines)) = entries {
            lines.retain_mut(|v| {
                let Value::String(line) = v else { return true };
                if let Some(target) = surviving_key(line, true) {
                    if target.is_empty() {
                        return false;
                    }
                    *line = target;
                }
                !rules || !rule_references_provider(line, removed)
            });
        }
    };
    prune(dns.get_mut("fake-ip-filter"), true);
    prune(
        dns.get_mut("fallback-filter")
            .and_then(|filter| filter.get_mut("domain")),
        false,
    );
}

fn take_base_rules(sub: &mut Map<String, Value>) -> RuleSource {
    let removed = sanitize_providers(sub, "rule-providers");
    if !removed.is_empty() {
        if let Some(Value::Object(dns)) = sub.get_mut("dns") {
            prune_dns_sets(dns, &removed);
        }
        if let Some(Value::Object(groups)) = sub.get_mut("sub-rules") {
            for lines in groups.values_mut().filter_map(Value::as_array_mut) {
                lines.retain(|v| {
                    v.as_str()
                        .is_none_or(|s| !rule_references_provider(s, &removed))
                });
            }
        }
    }
    let rules = take_array(sub, "rules");
    let fallback = rules.is_none() || !removed.is_empty();
    let mut base: Vec<_> = rules
        .unwrap_or_default()
        .into_iter()
        .filter_map(|rule| match rule {
            Value::String(line) if !rule_references_provider(&line, &removed) => Some(line),
            _ => None,
        })
        .collect();
    if fallback && base.is_empty() {
        base.push(DEFAULT_BOOTSTRAP_RULE.to_owned());
    }
    RuleSource { base, removed }
}

pub struct RuleSource {
    pub base: Vec<String>,
    removed: HashSet<String>,
}

impl RuleSource {
    pub fn parse(yaml: Option<&str>) -> ConfigResult<Self> {
        Ok(take_base_rules(&mut parse_subscription_map(yaml)?))
    }

    pub fn rejects(&self, rule: &str) -> bool {
        rule_references_provider(rule, &self.removed)
    }

    pub fn record_move(&self, overlay: &mut RuleOverlay, rule: RuleRef, placement: RulePlacement) {
        overlay.record_visible_move(rule, placement, &self.base, &self.removed);
    }

    pub fn project(&self, mut rules: ResolvedRules) -> ResolvedRules {
        if !self.removed.is_empty() {
            rules.entries.retain(|e| !self.rejects(e.raw()));
        }
        rules
    }

    pub fn resolve(&self, overlay: Option<&RuleOverlay>) -> ResolvedRules {
        self.project(apply_meow_rule_overlay(&self.base, overlay))
    }
}

fn take_array(sub: &mut Map<String, Value>, key: &str) -> Option<Vec<Value>> {
    sub.remove(key)?.as_array_mut().map(std::mem::take)
}

/// Returns base rules visible to the runtime after filtering rejected providers.
pub fn extract_base_rules(subscription_yaml: Option<&str>) -> ConfigResult<Vec<String>> {
    Ok(RuleSource::parse(subscription_yaml)?.base)
}

/// Resolves the merged runtime rule list (and disabled flags) for a subscription + optional overlay.
pub fn resolve_runtime_rules(
    subscription_yaml: Option<&str>,
    overlay: Option<&RuleOverlay>,
) -> ConfigResult<ResolvedRules> {
    Ok(RuleSource::parse(subscription_yaml)?.resolve(overlay))
}

/// Resolves the merged runtime rule list preceded by highest-priority `/etc/hosts` `DIRECT` rules.
pub fn resolve_runtime_rules_with_system_hosts(
    subscription_yaml: Option<&str>,
    overlay: Option<&RuleOverlay>,
    system_hosts: &SystemHostsSnapshot,
) -> ConfigResult<ResolvedRules> {
    Ok(resolve_runtime_rules(subscription_yaml, overlay)?
        .with_prefix_rules(system_hosts.direct_rules()))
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
) -> ConfigResult<String> {
    let hosts = SystemHostsSnapshot::default();
    build_runtime_config_with_system_hosts(settings, mode, tun_enabled, subscription_yaml, &hosts)
}

/// Builds a complete runtime `config.yaml` combining user settings, active `RuleOverlay`, a
/// whitelisted subscription, and parsed system `/etc/hosts` entries.
pub fn build_runtime_config_with_system_hosts(
    settings: &AppSettings,
    mode: OutboundMode,
    tun: bool,
    subscription_yaml: Option<&str>,
    hosts: &SystemHostsSnapshot,
) -> ConfigResult<String> {
    let sub = parse_subscription_map(subscription_yaml)?;
    let overlay = settings.active_rule_overlay();
    let dialers = settings
        .active_subscription_id
        .as_ref()
        .and_then(|id| settings.dialer_overrides(id));
    render_config(settings, mode, tun, sub, overlay, hosts, dialers)
}

fn build_override_dns_block(settings: &AppSettings) -> Value {
    let primary = settings.dns_upstream.trim();
    let nameservers = if primary.is_empty() || primary == DEFAULT_DNS_UPSTREAM {
        &[DEFAULT_DNS_UPSTREAM][..]
    } else {
        &[primary, DEFAULT_DNS_UPSTREAM][..]
    };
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

fn parse_strict_port(raw: &str) -> Option<u16> {
    if !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse().ok()
}

fn apply_dns_listen(clean: &mut Map<String, Value>, raw: &str, mixed_port: u16) {
    let raw = raw.trim();
    let (port, rewritten) = match raw.parse::<SocketAddr>() {
        Ok(addr) if is_dns_loopback(addr.ip()) => (addr.port(), None),
        Ok(addr) if addr.ip().is_unspecified() => {
            let host = if addr.is_ipv4() { "127.0.0.1" } else { "[::1]" };
            (addr.port(), Some(host))
        }
        Ok(addr) if addr.ip().is_loopback() => {
            return prune_dangling_loopback_nameservers(clean, addr.port());
        }
        Ok(_) => return,
        Err(_) => {
            let Some((host, port)) = raw.rsplit_once(':') else {
                return;
            };
            let Some(port) = parse_strict_port(port) else {
                return;
            };
            let host = match host {
                "::" | "::1" => "[::1]",
                "" | "0.0.0.0" => "127.0.0.1",
                _ if host.eq_ignore_ascii_case("localhost") => "127.0.0.1",
                _ => return,
            };
            (port, Some(host))
        }
    };
    if port < 1024 || port == mixed_port {
        prune_dangling_loopback_nameservers(clean, port);
    } else {
        let listen = rewritten.map_or_else(|| raw.to_owned(), |host| format!("{host}:{port}"));
        clean.insert("listen".into(), listen.into());
    }
}

fn nameserver_targets_loopback_port(entry: &str, stripped_port: u16) -> bool {
    let server = entry.trim().split('#').next().unwrap_or_default();
    let (scheme, rest) = server.split_once("://").unwrap_or(("udp", server));
    let authority = rest.split(['/', '?']).next().unwrap_or_default();
    if let Ok(sock) = authority.parse::<SocketAddr>() {
        return sock.ip().is_loopback() && sock.port() == stripped_port;
    }
    let default = match scheme.to_ascii_lowercase().as_str() {
        "udp" | "tcp" => Some(53),
        "tls" | "quic" => Some(853),
        "https" | "h3" => Some(443),
        "http" => Some(80),
        _ => None,
    };
    if let Ok(ip) = authority.parse::<IpAddr>() {
        return ip.is_loopback() && default == Some(stripped_port);
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) if !authority.ends_with(']') => (host, parse_strict_port(port)),
        _ => (authority, default),
    };
    let host = crate::unbracketed(host);
    port == Some(stripped_port)
        && (host.eq_ignore_ascii_case("localhost")
            || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback()))
}

fn prune_dangling_loopback_nameservers(clean: &mut Map<String, Value>, stripped_port: u16) {
    let dangling = |value: &Value| {
        value
            .as_str()
            .is_some_and(|s| nameserver_targets_loopback_port(s, stripped_port))
    };
    clean.retain(|key, value| {
        if !is_nameserver_key(key) {
            return true;
        }
        if let Value::Array(items) = value {
            items.retain(|item| !dangling(item));
            !items.is_empty()
        } else {
            !dangling(value)
        }
    });
}

fn build_subscription_dns_block(
    dns: Option<Value>,
    tun_enabled: bool,
    mixed_port: u16,
) -> Option<Value> {
    let Value::Object(mut clean) = dns? else {
        return None;
    };
    let listen = clean.remove("listen");
    clean.retain(|key, value| {
        SAFE_SUBSCRIPTION_DNS_KEYS.contains(&key.as_str()) && !value.is_null()
    });
    if let Some(Value::String(raw)) = listen {
        apply_dns_listen(&mut clean, &raw, mixed_port);
    }
    if clean.is_empty() {
        return None;
    }
    if tun_enabled || clean.get("enable") == Some(&Value::Bool(true)) {
        clean
            .get("nameserver")?
            .as_array()?
            .iter()
            .filter_map(Value::as_str)
            .find(|s| !s.trim().is_empty())?;
        for key in ["enable", "use-hosts", "use-system-hosts"] {
            clean.insert(key.into(), true.into());
        }
    }
    Some(Value::Object(clean))
}

fn subscription_hosts(raw: Value) -> Option<Map<String, Value>> {
    if meowoo_helper_proto::validate_hosts_section(&raw).is_ok()
        && let Value::Object(hosts) = raw
    {
        return (!hosts.is_empty()).then_some(hosts);
    }
    sanitize_hosts_map(&raw)
}

fn is_wildcard_hosts_key(key: &str) -> bool {
    key.starts_with("+.") || key.starts_with('.') || key.contains('*')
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

    fn domain(key: &str) -> &str {
        key.trim().trim_end_matches('.')
    }
    fn folded(key: &str) -> impl Iterator<Item = u8> + '_ {
        domain(key).bytes().map(|b| b.to_ascii_lowercase())
    }
    // Keep the original keys even after eviction so later overrides still see their patterns.
    let (patterns, mut exact): (Vec<_>, Vec<_>) = clean_hosts
        .keys()
        .cloned()
        .partition(|key| is_wildcard_hosts_key(key.trim()));
    exact.sort_unstable_by(|a, b| folded(a).cmp(folded(b)));
    let mut protected = HashSet::new();
    for (host, ips) in &system_hosts.entries {
        if ips.is_empty() {
            continue;
        }
        let target = domain(host);
        let start = exact.partition_point(|key| folded(key).lt(folded(host)));
        let matches = exact[start..]
            .iter()
            .take_while(|key| domain(key).eq_ignore_ascii_case(target));
        let mut shadowed = false;
        for key in matches.chain(patterns.iter()) {
            if domain(key).eq_ignore_ascii_case(host) {
                clean_hosts.remove(key);
                shadowed = true;
            } else if !shadowed {
                shadowed = hosts_pattern_matches_domain(key, host);
            }
        }
        if !shadowed {
            continue;
        }
        let value = match ips.as_slice() {
            [single] => Value::String(single.clone()),
            many => json!(&many[..many.len().min(MAX_HOSTS_VALUES_PER_ENTRY)]),
        };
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
        protected.insert(host.as_str());
    }
}

pub(crate) fn is_subscription_notice(name: &str) -> bool {
    if !name.contains([':', '：']) {
        return false;
    }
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

pub(crate) fn is_notice_entry(entry: &Value) -> bool {
    entry["name"].as_str().is_some_and(is_subscription_notice)
}

fn sanitize_group(
    group: &mut Value,
    removed_proxies: &HashSet<String>,
    removed_providers: &HashSet<String>,
) -> ConfigResult {
    let Some(fields) = group.as_object_mut() else {
        return Ok(());
    };
    if let Some(url) = fields.get("url").and_then(Value::as_str)
        && !url.trim().is_empty()
        && validate_delay_probe_url(url).is_err()
    {
        fields.remove("url");
    }
    let mut dropped = false;
    let mut remaining = false;
    let mut notice = false;
    for (key, removed) in [("use", removed_providers), ("proxies", removed_proxies)] {
        let Some(Value::Array(list)) = fields.get_mut(key) else {
            continue;
        };
        if !removed.is_empty() {
            list.retain(|item| {
                let Some(name) = item.as_str().filter(|name| removed.contains(*name)) else {
                    return true;
                };
                notice |= key == "proxies" && is_subscription_notice(name);
                dropped = true;
                false
            });
        }
        remaining |= !list.is_empty();
        if key == "use" && list.is_empty() && !removed.is_empty() {
            fields.remove(key);
        }
    }
    if dropped && !remaining {
        if !notice {
            group["proxies"] = json!(["DIRECT"]);
        } else if group["include-all"] != true
            && group["include-all-proxies"] != true
            && group["include-all-providers"] != true
        {
            return Err(ConfigGenError::NoticesOnly);
        }
    }
    Ok(())
}

/// Builds a complete runtime `config.yaml` using an explicit `RuleOverlay` (e.g. when validating a
/// candidate subscription before making it active).
pub fn build_runtime_config_with_overlay(
    settings: &AppSettings,
    mode: OutboundMode,
    tun_enabled: bool,
    subscription_yaml: Option<&str>,
    overlay: Option<&RuleOverlay>,
) -> ConfigResult<String> {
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
    tun: bool,
    subscription_yaml: Option<&str>,
    overlay: Option<&RuleOverlay>,
    hosts: &SystemHostsSnapshot,
) -> ConfigResult<String> {
    // A candidate profile must never inherit the currently active subscription's dialers.
    let sub = parse_subscription_map(subscription_yaml)?;
    render_config(settings, mode, tun, sub, overlay, hosts, None)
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
    mut sub: Map<String, Value>,
    overlay: Option<&RuleOverlay>,
    system_hosts: &SystemHostsSnapshot,
    dialers: Option<&BTreeMap<String, String>>,
) -> ConfigResult<String> {
    let port = settings.mixed_port.get();
    let bind = if settings.allow_lan { "*" } else { "127.0.0.1" };
    let mut out = BTreeMap::from([
        ("mixed-port", Value::from(port)),
        ("mode", mode.as_api_str().into()),
        ("log-level", settings.log_level.as_api_str().into()),
        ("ipv6", settings.ipv6.into()),
        ("allow-lan", settings.allow_lan.into()),
        ("bind-address", bind.into()),
    ]);
    if settings.allow_lan {
        out.insert("lan-allowed-ips", json!(ALLOWED_LAN_SOURCES));
    }
    if tun_enabled {
        let tun = json!({
            "enable": true, "stack": "system", "auto-route": true, "dns-hijack": ["any:53"]
        });
        out.insert("tun", tun);
    }
    let source = take_base_rules(&mut sub);
    if settings.dns_strategy == DnsConfigStrategy::Subscription {
        if let Some(mut hosts) = sub.remove("hosts").and_then(subscription_hosts) {
            apply_system_hosts_overrides(&mut hosts, system_hosts);
            out.insert("hosts", Value::Object(hosts));
        }
        if let Some(dns) = build_subscription_dns_block(sub.remove("dns"), tun_enabled, port) {
            out.insert("dns", dns);
        }
    }
    out.entry("dns")
        .or_insert_with(|| build_override_dns_block(settings));

    let removed_providers = sanitize_providers(&mut sub, "proxy-providers");
    let mut removed = HashSet::new();
    let mut proxies = take_array(&mut sub, "proxies").unwrap_or_default();
    let mut had_notice = false;
    let mut index = 0;
    proxies.retain_mut(|node| {
        let idx = index;
        index += 1;
        let notice = is_notice_entry(node);
        had_notice |= notice;
        if notice || validate_proxy_entry(node, idx).is_err() {
            if let Some(Value::String(name)) = node.get_mut("name") {
                removed.insert(std::mem::take(name));
            }
            return false;
        }
        if let Some(front) = node["name"].as_str().and_then(|name| dialers?.get(name)) {
            node["dialer-proxy"] = Value::String(front.clone());
        }
        true
    });
    if proxies.is_empty() && !sub.contains_key("proxy-providers") && had_notice {
        return Err(ConfigGenError::NoticesOnly);
    }
    out.insert("proxies", Value::Array(proxies));

    // Leave malformed non-null groups intact so the core can reject them.
    let mut groups = sub.remove("proxy-groups").unwrap_or_default();
    if groups.is_null() || groups.as_array().is_some_and(Vec::is_empty) {
        groups = json!([{"name": "节点选择", "type": "select", "proxies": ["DIRECT"]}]);
    } else if let Value::Array(items) = &mut groups {
        for group in items {
            sanitize_group(group, &removed, &removed_providers)?;
        }
    }
    out.insert("proxy-groups", groups);
    for key in ["proxy-providers", "rule-providers", "sub-rules"] {
        if let Some(value) = sub.remove(key).filter(|v| !v.is_null()) {
            out.insert(key, value);
        }
    }
    drop(sub);
    let prefix = system_hosts.direct_rules().into_iter().map(Value::String);
    let rules = if let Some(overlay) = overlay.filter(|o| !o.is_empty()) {
        let entries = source.resolve(Some(overlay)).entries;
        prefix
            .chain(entries.into_iter().map(|e| Value::String(e.id.rule)))
            .collect()
    } else {
        let lines = source.base.into_iter().filter_map(|mut line| {
            line.truncate(line.trim_end().len());
            line.drain(..line.len() - line.trim_start().len());
            (!line.is_empty()).then_some(Value::String(line))
        });
        prefix.chain(lines).collect()
    };
    out.insert("rules", Value::Array(rules));
    serde_saphyr::to_string(&out).map_err(|e| ConfigGenError::YamlSerialize(e.to_string()))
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
    let mut info = SubscriptionUserInfo::default();
    let mut upload = None;
    let mut download = None;
    for (key, value) in header.split(';').filter_map(|part| part.split_once('=')) {
        let Ok(num) = value.trim().parse::<u64>() else {
            continue;
        };
        match key.trim() {
            k if k.eq_ignore_ascii_case("upload") => upload = Some(num),
            k if k.eq_ignore_ascii_case("download") => download = Some(num),
            k if k.eq_ignore_ascii_case("total") => info.total_bytes = Some(num),
            k if k.eq_ignore_ascii_case("expire") => info.expire_unix = Some(num),
            _ => {}
        }
    }
    info.used_bytes = match (upload, download) {
        (Some(u), Some(d)) => Some(u.saturating_add(d)),
        _ => upload.or(download),
    };
    info
}

pub struct SubscriptionDownload {
    pub body: String,
    pub userinfo: SubscriptionUserInfo,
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

fn download_error(url: &str, (kind, reason): (DownloadErrorKind, String)) -> ConfigGenError {
    ConfigGenError::DownloadFailed {
        host: redact_subscription_url(url),
        kind,
        reason,
    }
}

impl SubscriptionFetcher {
    pub fn new() -> ConfigResult<Self> {
        Self::with_timeout(Duration::from_secs(20))
    }

    pub fn with_timeout(timeout: Duration) -> ConfigResult<Self> {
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
                reason: http_diagnostic(&e.without_url()).1,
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

    async fn request(&self, url: &str) -> ConfigResult<(reqwest::Response, SubscriptionUserInfo)> {
        let resp = self
            .client
            .get(url)
            .send()
            .await
            .map_err(|e| download_error(url, http_diagnostic(&e.without_url())))?;
        let received_at_unix = UNIX_EPOCH.elapsed().unwrap_or_default().as_secs();
        let status = resp.status();
        if !status.is_success() {
            let kind = DownloadErrorKind::HttpStatus(status.as_u16());
            return Err(download_error(url, (kind, format!("HTTP {status}"))));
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

    pub async fn download(&self, url: &str) -> ConfigResult<SubscriptionDownload> {
        let (resp, userinfo) = self.request(url).await?;
        let body_error = |reason| download_error(url, (DownloadErrorKind::ResponseBody, reason));
        let limit = self.max_body_bytes;
        let buf = crate::read_bounded_body(
            resp,
            limit as u64,
            |length| {
                body_error(match length {
                    Some(len) => {
                        format!("subscription response length {len} exceeds limit of {limit} bytes")
                    }
                    None => format!("subscription response stream exceeded limit of {limit} bytes"),
                })
            },
            |e| {
                let kind = if e.is_timeout() {
                    DownloadErrorKind::Timeout
                } else {
                    DownloadErrorKind::ResponseBody
                };
                download_error(url, (kind, http_diagnostic(&e.without_url()).1))
            },
            |_, _| {},
        )
        .await?;
        let body = String::from_utf8(buf)
            .map_err(|e| body_error(format!("subscription response is not valid UTF-8: {e}")))?;
        Ok(SubscriptionDownload { body, userinfo })
    }

    pub async fn fetch(&self, url: &str) -> ConfigResult<SubscriptionFetchResult> {
        let SubscriptionDownload { body, userinfo } = self.download(url).await?;
        let (body, node_count) = normalize_profile(Cow::Owned(body))?;
        Ok(SubscriptionFetchResult {
            body,
            userinfo,
            node_count,
        })
    }

    /// Probes the remote subscription URL solely for its `subscription-userinfo` HTTP header
    /// without parsing or replacing the local Clash YAML profile.
    pub async fn fetch_userinfo(&self, url: &str) -> ConfigResult<SubscriptionUserInfo> {
        let (_, userinfo) = self.request(url).await?;
        Ok(userinfo)
    }
}

fn alias_repeats_credential(name: &str, key: &str, value: &Value) -> bool {
    match value {
        Value::Object(fields) => fields
            .iter()
            .any(|(k, v)| alias_repeats_credential(name, k, v)),
        Value::Array(items) => items.iter().any(|v| alias_repeats_credential(name, key, v)),
        Value::String(opts) if normalize_key(key) == "plugin-opts" => opts
            .split(';')
            .filter_map(|pair| pair.split_once('='))
            .any(|(k, v)| alias_repeats_credential_field(name, k, v)),
        Value::String(s) => alias_repeats_credential_field(name, key, s),
        Value::Number(_) | Value::Bool(_) => {
            alias_repeats_credential_field(name, key, &value.to_string())
        }
        Value::Null => false,
    }
}

fn usable_nodes(proxies: &Value) -> impl Iterator<Item = &Value> {
    proxies
        .as_array()
        .into_iter()
        .flatten()
        .filter(|node| !is_notice_entry(node))
}

#[must_use]
pub fn single_node_name(yaml: &str) -> Option<String> {
    suggest_from_nodes(&parse_yaml_no_duplicate_keys(yaml).ok()?["proxies"])
}

fn suggest_from_nodes(profile: &Value) -> Option<String> {
    let mut nodes = usable_nodes(profile);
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
pub fn normalize_profile_content(raw: &str) -> ConfigResult<(String, usize)> {
    normalize_profile(Cow::Borrowed(raw))
}

fn normalize_profile(raw: Cow<'_, str>) -> ConfigResult<(String, usize)> {
    let (profile, count) = Profile::parse(raw)?;
    Ok((profile.into_yaml(), count))
}

// Only maps built by the URI converter have fixed keys and no aliases or merge keys.
fn reusable_link_map(root: &Map<String, Value>, yaml_bytes: usize) -> bool {
    fn consume(value: &Value, left: &mut usize, depth: usize) -> bool {
        let keys = value.as_object().map_or(0, Map::len);
        if depth == 0 || *left <= keys {
            return false;
        }
        *left -= 1 + keys;
        match value {
            Value::Object(map) => map.values().all(|v| consume(v, left, depth - 1)),
            Value::Array(items) => items.iter().all(|v| consume(v, left, depth - 1)),
            Value::String(s) => {
                s.len() <= 1024
                    && s.chars()
                        .all(|c| c.is_alphanumeric() || " /:.,_-".contains(c))
            }
            Value::Number(n) => n.is_u64(),
            Value::Null | Value::Bool(_) => true,
        }
    }
    let budget = serde_saphyr::Budget::default();
    // Reserve document events and count both the opening and closing event of every container.
    let max_nodes = budget
        .max_nodes
        .min(budget.max_events.saturating_sub(4) / 2);
    let mut left = max_nodes.saturating_sub(1 + root.len());
    yaml_bytes <= MAX_SUBSCRIPTION_BODY_BYTES.min(budget.max_total_scalar_bytes)
        && root.values().all(|v| consume(v, &mut left, 8))
}

/// Keep the source and its matching document together until the first render.
/// Rerenders always start from the unmodified source, never a sanitized projection.
pub struct Profile<'a> {
    yaml: Cow<'a, str>,
    parsed: Option<Map<String, Value>>,
}

impl<'a> Profile<'a> {
    pub fn stored(yaml: impl Into<Cow<'a, str>>) -> Self {
        Self {
            yaml: yaml.into(),
            parsed: None,
        }
    }

    pub fn parse(input: impl Into<Cow<'a, str>>) -> ConfigResult<(Self, usize)> {
        let mut raw = input.into();
        match &mut raw {
            Cow::Borrowed(s) => *s = without_bom(s),
            Cow::Owned(s) if s.starts_with('\u{feff}') => {
                s.remove(0);
            }
            _ => {}
        }
        let clean = raw.as_ref();
        // A plain ASCII link per line cannot supply a YAML profile key. Mixed input
        // (including explicit keys and block scalars) must still go through strict YAML first.
        let (parsed, count) = if clean.contains([':', '{', '?'])
            && !clean.lines().all(|line| {
                crate::looks_like_proxy_uri(line) && line.bytes().all(|b| b.is_ascii_graphic())
            })
            && let Ok(Value::Object(root)) = parse_yaml_no_duplicate_keys(clean)
            && ["proxies", "proxy-groups", "proxy-providers", "rules"]
                .iter()
                .any(|key| root.contains_key(*key))
        {
            let count = root
                .get("proxies")
                .map_or(0, |nodes| usable_nodes(nodes).count());
            (Some(root), count)
        } else {
            let (root, count) = crate::uri_convert::subscription_from_uris(clean)
                .ok_or(ConfigGenError::NotAMapping)?;
            drop(raw);
            let yaml = serde_saphyr::to_string(&root).map_err(|_| ConfigGenError::NotAMapping)?;
            let reuse = count <= 4096 && reusable_link_map(&root, yaml.len());
            raw = Cow::Owned(yaml);
            (reuse.then_some(root), count)
        };
        Ok((Self { yaml: raw, parsed }, count))
    }

    #[must_use]
    pub fn into_yaml(self) -> String {
        drop(self.parsed);
        self.yaml.into_owned()
    }

    #[must_use]
    pub fn single_node_name(&self) -> Option<String> {
        match &self.parsed {
            Some(doc) => suggest_from_nodes(doc.get("proxies")?),
            None => single_node_name(&self.yaml),
        }
    }

    pub fn render_candidate(
        &mut self,
        settings: &AppSettings,
        mode: OutboundMode,
        id: Option<&str>,
        hosts: &SystemHostsSnapshot,
        with_dialers: bool,
    ) -> ConfigResult<String> {
        let map = match self.parsed.take() {
            Some(map) => map,
            None => parse_subscription_map(Some(&self.yaml))?,
        };
        render_config(
            settings,
            mode,
            false,
            map,
            id.and_then(|scope| settings.rule_overlay_for(Some(scope))),
            hosts,
            id.filter(|_| with_dialers)
                .and_then(|scope| settings.dialer_overrides(scope)),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_candidates_match_the_saved_profile_including_aliases_and_scalar_types() {
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        let prefs = AppSettings::default();
        let hosts = SystemHostsSnapshot::default();
        let check = |raw: &str| {
            let (mut profile, count) = Profile::parse(raw).unwrap();
            let source = profile.yaml.as_ref();
            let serialized = crate::uri_convert::convert_uri_subscription_to_yaml(raw).unwrap();
            assert_eq!((serialized.0.as_str(), serialized.1), (source, count));
            if let Some(map) = &profile.parsed {
                assert_eq!(*map, parse_subscription_map(Some(source)).unwrap());
            }
            assert_eq!(profile.single_node_name(), single_node_name(source));
            let expected = build_runtime_config_with_overlay(
                &prefs,
                OutboundMode::Rule,
                false,
                Some(source),
                None,
            )
            .unwrap();
            for _ in 0..2 {
                assert_eq!(
                    profile
                        .render_candidate(&prefs, OutboundMode::Rule, None, &hosts, false)
                        .unwrap(),
                    expected
                );
            }
            assert_eq!(profile.into_yaml(), serialized.0);
        };
        let ss = STANDARD.encode("aes-128-gcm:demo");
        let vmess=STANDARD.encode(json!({"id":"id","add":"vm.example","port":443,"aid":u64::MAX,"scy":"auto","net":"ws","ps":"Tokyo 02"}).to_string());
        let list = format!(
            "ss://{ss}@host.test:443#Tokyo%2002\ntrojan://id@host.test?type=grpc&servicename=api#Tokyo%2002\nvmess://{vmess}\nhysteria2://id@host.test?obfs=salamander&obfs-password=abc\nvless://id@host.test?security=reality&pbk=test&sid=a&type=ws&path=%2Fws&host=cdn.test#上海\nanytls://id@host.test:443#DIRECT"
        );
        check(&list);
        check(&STANDARD.encode(list.as_bytes()));
        for scalar in [
            "0x3A",
            "0123",
            "1e3",
            "yes",
            "TrUe",
            "on",
            "off",
            "n",
            "null",
            "-.INF",
            "2001:db8::1",
            "2026-02-03",
            "a%3A%20b",
            "a%0Ab",
            "%EF%BB%BFa",
            "%00",
            "%E2%80%A8",
            "%2Aref",
            "%22",
            "%F0%9F%90%88",
            "%20a%20",
        ] {
            check(&format!(
                "hy2://{scalar}@host.test:443?obfs=salamander&obfs-password={scalar}#{scalar}"
            ));
        }
    }

    #[test]
    fn reuse_counts_keys_and_bounds_the_shape_even_if_the_converter_grows() {
        let value = json!({"key": true});
        let mut root = Map::new();
        root.insert("list".into(), Value::Array(vec![value; 84_000]));
        assert!(!reusable_link_map(&root, 1_000_000));
        let mut deep = Value::Bool(true);
        for _ in 0..8 {
            deep = Value::Array(vec![deep]);
        }
        root.insert("list".into(), deep);
        assert!(!reusable_link_map(&root, 32));
        root.insert("list".into(), json!(["node", 443, true]));
        assert!(!reusable_link_map(&root, MAX_SUBSCRIPTION_BODY_BYTES + 1));
        assert!(reusable_link_map(&root, 32));
    }

    #[test]
    fn only_bounded_generated_link_documents_can_skip_a_second_parse() {
        let simple =
            "vless://id@host.test:443?security=tls&type=ws&host=cdn.test&path=%2Fws#New%20York";
        assert!(Profile::parse(simple).unwrap().0.parsed.is_some());
        for input in [
            format!("{simple}%00"),
            format!("{simple}{}", "a".repeat(1024)),
            format!("{simple}\n").repeat(4097),
        ] {
            let (profile, _) = Profile::parse(input).unwrap();
            assert!(profile.parsed.is_none());
        }
        let invalid = "proxies: []\nproxies: []\nrules: [MATCH,DIRECT]\n";
        assert!(Profile::parse(invalid).is_err());
        assert!(
            Profile::stored(invalid)
                .render_candidate(
                    &AppSettings::default(),
                    OutboundMode::Rule,
                    None,
                    &SystemHostsSnapshot::default(),
                    false
                )
                .is_err()
        );
    }

    #[test]
    fn profile_projection_reuses_only_the_unmodified_document_and_its_own_scope() {
        let yaml = "\u{feff}proxies:\n  - {name: Exit, type: http, server: safe.example, port: 80}\nrules: [\"MATCH,DIRECT\"]\n";
        let mut prefs = AppSettings {
            active_subscription_id: Some("old".into()),
            ..Default::default()
        };
        prefs.set_dialer_override("old".into(), "Exit".into(), "Wrong".into());
        prefs.set_dialer_override("new".into(), "Exit".into(), "Own".into());
        let hosts = SystemHostsSnapshot::default();
        for input in [Cow::Borrowed(yaml), Cow::Owned(yaml.to_owned())] {
            let (mut profile, count) = Profile::parse(input).unwrap();
            assert!(profile.parsed.is_some());
            assert_eq!(count, 1);
            assert_eq!(profile.single_node_name().as_deref(), Some("Exit"));
            let render = |p: &mut Profile<'_>, apply| {
                p.render_candidate(&prefs, OutboundMode::Rule, Some("new"), &hosts, apply)
                    .unwrap()
            };
            let original = render(&mut profile, false);
            assert!(profile.parsed.is_none());
            assert_eq!(
                original,
                build_runtime_config_with_overlay(
                    &prefs,
                    OutboundMode::Rule,
                    false,
                    Some(yaml),
                    None
                )
                .unwrap()
            );
            assert!(runtime_dialers(&original).is_empty());
            assert_eq!(
                runtime_dialers(&render(&mut profile, true))
                    .get("Exit")
                    .map(String::as_str),
                Some("Own")
            );
            assert_eq!(render(&mut profile, false), original);
            assert_eq!(profile.into_yaml(), without_bom(yaml));
        }
    }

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
    }

    #[test]
    fn single_node_name_and_manual_names_reject_the_same_credentials() {
        use meowoo_model::settings::validate_subscription_name;
        for field in [
            "obfs-password",
            "username",
            "password",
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
            "profile_password",
            "proxy-authorization",
            "passphrase",
            "private-key-passphrase",
            "x-api-key",
            "key",
            "short-id",
            "preshared-key",
            "psk",
            "X_API_KEY",
        ] {
            let yaml = format!("proxies: [{{name: Tokyo-Lab42, {field}: Lab42}}]");
            assert_eq!(single_node_name(&yaml), None, "{field}");
            for name in [format!("Office {field}=Lab42"), format!("'{field}': Lab42")] {
                assert!(validate_subscription_name(&name).is_err(), "{field}");
                let yaml = format!("proxies: [{{name: \"{name}\"}}]");
                assert_eq!(single_node_name(&yaml), None, "{field}");
            }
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
        settings.set_dialer_override("a".into(), "Exit".into(), "Transit".into());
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
    fn notice_separator_filter_keeps_both_spellings_and_rejects_lookalikes() {
        for (label, value) in [
            ("套餐到期", "永久"),
            ("总流量", "18Gb"),
            ("到期日期", "2027/1/1"),
            ("可用流量", "3.5 MiB"),
        ] {
            for separator in [":", "："] {
                assert!(is_subscription_notice(&format!(
                    "  📊 {label} {separator} {value} (3)"
                )));
            }
            for separator in ["", "∶", " – ", "﹕"] {
                assert!(!is_subscription_notice(&format!(
                    "{label}{separator}{value}"
                )));
            }
        }
        assert!(!is_subscription_notice("HK node:443"));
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
            assert!(meowoo_helper_proto::validate_dns_listen(expected_listen).is_ok());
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

    #[test]
    fn unedited_rules_match_online_resolution_with_prefixes_and_duplicates() {
        let sub = r#"
rules: [" DOMAIN,a.test,DIRECT ", 1, "", "   ", "DOMAIN,a.test,DIRECT", " FINAL,DIRECT "]
sub-rules: {test: ["MATCH,DIRECT"]}
"#;
        let hosts = meowoo_model::parse_system_hosts("10.1.1.1 test.local\n");
        let settings = AppSettings::default();
        for overlay in [None, Some(&RuleOverlay::default())] {
            let expected =
                resolve_runtime_rules_with_system_hosts(Some(sub), overlay, &hosts).unwrap();
            let rendered = build_runtime_config_with_overlay_and_system_hosts(
                &settings,
                OutboundMode::Rule,
                false,
                Some(sub),
                overlay,
                &hosts,
            )
            .unwrap();
            let parsed: Value = serde_saphyr::from_str(&rendered).unwrap();
            assert_eq!(parsed["rules"], json!(expected.raw_rules()));
            assert_eq!(parsed["sub-rules"]["test"], json!(["MATCH,DIRECT"]));
        }
    }

    #[test]
    fn explicit_file_names_survive_import_without_silently_falling_back_to_direct() {
        let sub = r#"
proxy-providers:
  local: {type: file, path: './providers/ /.'}
proxy-groups: [{name: Route, type: select, use: [local]}]
rule-providers:
  rules: {type: file, behavior: domain, path: './providers/ /.'}
rules: ["RULE-SET,rules,REJECT", "MATCH,Route"]
"#;
        let runtime = build_runtime_config(
            &AppSettings::default(),
            OutboundMode::Rule,
            false,
            Some(sub),
        )
        .unwrap();
        let doc = parse_yaml_no_duplicate_keys(&runtime).unwrap();
        assert_eq!(doc["proxy-providers"]["local"]["path"], "providers/ ");
        assert_eq!(doc["proxy-groups"][0]["use"], json!(["local"]));
        assert_eq!(doc["rule-providers"]["rules"]["path"], "providers/ ");
        assert_eq!(
            doc["rules"],
            json!(["RULE-SET,rules,REJECT", "MATCH,Route"])
        );
        assert!(meowoo_helper_proto::verify_and_canonicalize_privileged_config(&runtime).is_err());
    }

    #[test]
    fn legacy_http_aliases_keep_group_and_block_rule_on_initial_render_and_reloads() {
        let sub = r#"
proxy-providers:
  edges: {type: http, url: https://example.org/edges, Path: ./cache/edges.yaml}
proxy-groups:
  - {name: Route, type: select, use: [edges]}
rule-providers:
  feed: {TYPE: HTTP, behavior: domain, URL: https://example.org/feed, PATH: cache.yaml}
rules: ["RULE-SET,feed,REJECT", "MATCH,Route"]
"#;
        let settings = AppSettings::default();
        let hosts = SystemHostsSnapshot::default();
        let (mut profile, _) = Profile::parse(sub).unwrap();
        let stored = profile.yaml.to_string();
        let imported = profile
            .render_candidate(&settings, OutboundMode::Rule, None, &hosts, false)
            .unwrap();
        let reload = build_runtime_config_with_overlay_and_system_hosts(
            &settings,
            OutboundMode::Rule,
            false,
            Some(&stored),
            None,
            &hosts,
        )
        .unwrap();
        assert_eq!(imported, reload);
        assert_eq!(profile.into_yaml(), stored);
        for yaml in [
            &imported,
            &meowoo_helper_proto::verify_and_canonicalize_privileged_config(&imported)
                .unwrap()
                .canonical_yaml,
        ] {
            let doc = parse_yaml_no_duplicate_keys(yaml).unwrap();
            assert_eq!(
                doc["proxy-providers"]["edges"]["path"],
                "providers/cache/edges.yaml"
            );
            assert_eq!(doc["proxy-groups"][0]["use"], json!(["edges"]));
            assert!(doc["proxy-groups"][0].get("proxies").is_none());
            assert_eq!(
                doc["rule-providers"]["feed"]["path"],
                "providers/cache.yaml"
            );
            assert_eq!(doc["rules"], json!(["RULE-SET,feed,REJECT", "MATCH,Route"]));
        }
        assert_eq!(
            extract_base_rules(Some(sub)).unwrap(),
            ["RULE-SET,feed,REJECT", "MATCH,Route"]
        );
    }

    #[test]
    fn undo_with_a_missing_provider_restores_the_last_visible_order_after_reload() {
        use meowoo_model::RulePlacement::*;
        let news = "RULE-SET,news,REJECT";
        let [a, b, c, d, e, f] =
            ["a", "b", "c", "d", "e", "f"].map(|name| format!("DOMAIN,{name}.test,DIRECT"));
        let rules = [&a[..], &b, &c, &d, &e, &f, "MATCH,DIRECT"];
        for (index, prior) in [
            (None, vec![6, 5, 4, 3, 2]),
            (Some(0), vec![1]),
            (Some(1), vec![4, 2, 1, 1]),
        ] {
            let mut rows = rules.to_vec();
            if let Some(i) = index {
                rows.insert(i, news);
            }
            let valid = format!(
                "rule-providers: {{news: {{type: http, url: 'https://example.org/news'}}}}\nrules: {}",
                serde_json::to_string(&rows).unwrap()
            );
            let conflict = valid.replace("type: http", "type: http, Type: file");
            let full = RuleSource::parse(Some(&valid)).unwrap();
            let filtered = RuleSource::parse(Some(&conflict)).unwrap();
            let press = |source: &RuleSource, overlay: &mut RuleOverlay, from: usize, to: usize| {
                let current = source.resolve(Some(overlay));
                let anchor = current.entries[to].id.clone();
                let placement = if from < to {
                    After { anchor }
                } else if to == 0 {
                    Top
                } else {
                    Before { anchor }
                };
                let mut expected = current.raw_rules();
                expected.swap(from, to);
                source.record_move(overlay, current.entries[from].id.clone(), placement);
                *overlay = serde_json::from_slice(&serde_json::to_vec(overlay).unwrap()).unwrap();
                assert_eq!(source.resolve(Some(overlay)).raw_rules(), expected);
            };
            let mut original = RuleOverlay::default();
            if index.is_none() {
                original.insert_user_rule(news, &full.base);
            }
            for i in prior {
                press(&full, &mut original, i, i - 1);
            }
            let expected = full.resolve(Some(&original));
            assert_eq!(
                expected.entries[if index == Some(1) { 2 } else { 1 }].raw(),
                news
            );
            for i in 1..rules.len() {
                for (from, to) in [(i, i - 1), (i - 1, i)] {
                    for (undo_from, undo_to) in [(from, to), (to, from)] {
                        let mut overlay = original.clone();
                        press(&filtered, &mut overlay, from, to);
                        press(&filtered, &mut overlay, undo_from, undo_to);
                        assert_eq!(
                            full.resolve(Some(&overlay)),
                            expected,
                            "index={index:?}, {from}->{to}, {undo_from}->{undo_to}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn rejected_providers_keep_interleaved_priorities_when_visible_moves_cancel() {
        use meowoo_model::{RulePlacement, RuleRef};
        let a = "DOMAIN,local.test,DIRECT";
        let b = "DOMAIN,b.test,DIRECT";
        let hidden = "RULE-SET,news,REJECT";
        let valid = format!(
            "rule-providers: {{news: {{type: http, url: 'https://example.org/news'}}}}\nrules: ['{a}', '{hidden}', '{b}', 'MATCH,DIRECT']"
        );
        let conflict = valid.replace("type: http", "type: http, Type: file");
        let source = RuleSource::parse(Some(&conflict)).unwrap();
        let mut overlay = RuleOverlay::default();
        overlay.set_disabled(RuleRef::new("MATCH,DIRECT", 0), true);
        let expected = resolve_runtime_rules(Some(&valid), Some(&overlay)).unwrap();
        let id = RuleRef::new(b, 0);
        source.record_move(&mut overlay, id.clone(), RulePlacement::Top);
        assert_eq!(
            source.resolve(Some(&overlay)).raw_rules(),
            [b, a, "MATCH,DIRECT"]
        );
        source.record_move(
            &mut overlay,
            id,
            RulePlacement::After {
                anchor: RuleRef::new(a, 0),
            },
        );
        let saved = serde_json::to_vec(&overlay).unwrap();
        let restored = serde_json::from_slice(&saved).unwrap();
        assert_eq!(
            source.resolve(Some(&restored)).raw_rules(),
            [a, b, "MATCH,DIRECT"]
        );
        assert_eq!(
            resolve_runtime_rules(Some(&valid), Some(&restored)).unwrap(),
            expected
        );
    }

    #[test]
    fn rejected_providers_preserve_legacy_priority_when_visible_moves_cancel() {
        use meowoo_model::{RulePlacement, RuleRef};
        let a = "DOMAIN,a.test,DIRECT";
        let b = "DOMAIN,b.test,DIRECT";
        let direct = "RULE-SET,news,DIRECT";
        let reject = "RULE-SET,news,REJECT";
        let valid = format!(
            "rule-providers: {{news: {{type: http, behavior: domain, url: 'https://example.org/news'}}}}\nrules: ['{a}', '{b}', '{direct}', 'MATCH,DIRECT']"
        );
        let original = RuleSource::parse(Some(&valid)).unwrap();
        let mut overlay = RuleOverlay::default();
        overlay.record_append(reject);
        overlay.record_move(
            RuleRef::new(reject, 0),
            RulePlacement::Before {
                anchor: RuleRef::new(direct, 0),
            },
            &original.base,
        );
        let conflict = valid.replace("type: http", "type: http, Type: file");
        let source = RuleSource::parse(Some(&conflict)).unwrap();
        let id = RuleRef::new(b, 0);
        source.record_move(&mut overlay, id.clone(), RulePlacement::Top);
        assert_eq!(
            source.resolve(Some(&overlay)).raw_rules(),
            [b, a, "MATCH,DIRECT"]
        );
        source.record_move(
            &mut overlay,
            id,
            RulePlacement::After {
                anchor: RuleRef::new(a, 0),
            },
        );
        let saved = serde_json::to_vec(&overlay).unwrap();
        let restored = serde_json::from_slice(&saved).unwrap();
        assert_eq!(
            source.resolve(Some(&restored)).raw_rules(),
            [a, b, "MATCH,DIRECT"]
        );
        assert_eq!(
            original.resolve(Some(&restored)).raw_rules(),
            [a, b, reject, direct, "MATCH,DIRECT"]
        );
    }

    #[test]
    fn rejected_providers_match_trimmed_rule_set_members_unless_a_valid_sibling_exists() {
        let direct = "RULE-SET, news ,REJECT";
        let nested = "AND,((NETWORK,tcp),(RULE-SET, news )),DIRECT";
        let mut overlay = RuleOverlay::default();
        overlay.record_append(nested);
        for valid in [false, true] {
            let sibling = if valid {
                "  news: {type: http, behavior: domain, url: 'https://example.org/news'}\n"
            } else {
                ""
            };
            let yaml = format!(
                "rule-providers:\n  ' news ': {{type: file, path: providers/old}}\n{sibling}dns: {{nameserver-policy: {{'rule-set: news ': '1.1.1.1'}}}}\nrules: ['{direct}', 'MATCH,DIRECT']"
            );
            let source = RuleSource::parse(Some(&yaml)).unwrap();
            assert_eq!(source.rejects(direct), !valid);
            assert_eq!(source.rejects(nested), !valid);
            let resolved = source.resolve(Some(&overlay));
            assert_eq!(
                resolved.raw_rules(),
                if valid {
                    vec![direct, "MATCH,DIRECT", nested]
                } else {
                    vec!["MATCH,DIRECT"]
                }
            );
            let mut doc = parse_subscription_map(Some(&yaml)).unwrap();
            take_base_rules(&mut doc);
            assert_eq!(
                doc["dns"]["nameserver-policy"]["rule-set: news "].is_string(),
                valid
            );
            assert_eq!(
                extract_base_rules(Some(&yaml)).unwrap(),
                if valid {
                    vec![direct, "MATCH,DIRECT"]
                } else {
                    vec!["MATCH,DIRECT"]
                }
            );
        }
    }

    #[test]
    fn rejected_providers_hide_saved_rules_until_the_subscription_recovers() {
        let yaml = r#"
proxies: [{name: edge, type: http, server: edge.example.org, port: 8080}]
rule-providers:
  news: {type: http, behavior: domain, url: https://example.org/news, path: providers/news}
rules: ['RULE-SET,news,REJECT', 'MATCH,DIRECT']
"#;
        let conflict = yaml.replace("type: http, behavior", "type: http, Type: file, behavior");
        let base = extract_base_rules(Some(yaml)).unwrap();
        let mut prefs = AppSettings {
            active_subscription_id: Some("daily".into()),
            subscriptions: vec![meowoo_model::SubscriptionMeta {
                id: "daily".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let overlay = prefs.active_rule_overlay_mut();
        let nested = "AND,((NETWORK,tcp),(RULE-SET,news)),REJECT";
        let direct = "RULE-SET,news,DIRECT";
        let local = "DOMAIN,local.example,DIRECT";
        for rule in [nested, direct, local] {
            overlay.insert_user_rule(rule, &base);
        }
        overlay.set_disabled(meowoo_model::RuleRef::new(direct, 0), true);
        overlay.set_disabled(meowoo_model::RuleRef::new(local, 0), true);
        let saved = serde_json::to_vec(&prefs).unwrap();
        let prefs: AppSettings = serde_json::from_slice(&saved).unwrap();
        let hosts = SystemHostsSnapshot::default();
        for (body, expected, flags) in [
            (
                conflict.as_str(),
                vec![local, "MATCH,DIRECT"],
                vec![true, false],
            ),
            (
                yaml,
                vec![
                    "RULE-SET,news,REJECT",
                    nested,
                    direct,
                    local,
                    "MATCH,DIRECT",
                ],
                vec![false, false, true, true, false],
            ),
        ] {
            let (mut profile, _) = Profile::parse(body).unwrap();
            let candidate = profile
                .render_candidate(&prefs, OutboundMode::Rule, Some("daily"), &hosts, false)
                .unwrap();
            let reload = build_runtime_config_with_system_hosts(
                &prefs,
                OutboundMode::Rule,
                false,
                Some(body),
                &hosts,
            )
            .unwrap();
            for runtime in [candidate, reload] {
                let doc = parse_yaml_no_duplicate_keys(&runtime).unwrap();
                assert_eq!(doc["rules"], json!(expected));
                assert_eq!(doc["rule-providers"]["news"].is_object(), body == yaml);
            }
            let resolved = resolve_runtime_rules(Some(body), prefs.active_rule_overlay()).unwrap();
            assert_eq!(resolved.raw_rules(), expected);
            assert!(resolved.entries.iter().map(|e| e.disabled).eq(flags));
        }
        assert_eq!(serde_json::to_vec(&prefs).unwrap(), saved);
    }

    #[test]
    fn removed_rule_providers_do_not_survive_inside_sub_rules_or_logical_conditions() {
        let sub = r#"
proxies: [{name: edge, type: http, server: edge.example.org, port: 8080}]
rule-providers:
  news: {type: http, behavior: domain, url: https://example.org/news, path: providers/a, Path: providers/b}
  sports: {type: http, behavior: domain, url: https://example.org/sports, path: providers/sports}
rules:
  - SUB-RULE,(NETWORK,tcp),traffic
  - SUB-RULE,(RULE-SET,news),traffic
  - AND,((DOMAIN,z.test),(RULE-SET,news)),REJECT
  - RULE-SET,news,edge
  - MATCH,DIRECT
sub-rules:
  traffic:
    - RULE-SET,news,edge
    - RULE-SET,sports,edge
    - NOT,((RULE-SET,news)),REJECT
    - OR,((NETWORK,udp),(AND,((RULE-SET,news),(DOMAIN,x.test)))),edge
    - MATCH,REJECT
  independent:
    - RULE-SET,sports,edge
    - MATCH,DIRECT
"#;
        let rendered = build_runtime_config(
            &AppSettings::default(),
            OutboundMode::Rule,
            false,
            Some(sub),
        )
        .unwrap();
        let verified =
            meowoo_helper_proto::verify_and_canonicalize_privileged_config(&rendered).unwrap();
        let doc = parse_yaml_no_duplicate_keys(&verified.canonical_yaml).unwrap();
        assert!(doc["rule-providers"].get("news").is_none());
        assert!(doc["rule-providers"].get("sports").is_some());
        assert_eq!(
            doc["sub-rules"]["traffic"],
            json!(["RULE-SET,sports,edge", "MATCH,REJECT"])
        );
        assert_eq!(
            doc["sub-rules"]["independent"],
            json!(["RULE-SET,sports,edge", "MATCH,DIRECT"])
        );
        assert_eq!(
            doc["rules"],
            json!(["SUB-RULE,(NETWORK,tcp),traffic", "MATCH,DIRECT"])
        );
        assert_eq!(doc["rules"], json!(extract_base_rules(Some(sub)).unwrap()));
    }

    #[test]
    fn rejected_rule_providers_leave_no_dns_references_after_import_or_reload() {
        let sub = r#"
proxies: [{name: edge, type: http, server: edge.example.org, port: 8080}]
rule-providers:
  news: {type: http, behavior: domain, url: https://example.org/news, path: providers/a, Path: providers/b}
  sports: {type: http, behavior: domain, url: https://example.org/sports, path: providers/sports}
  News: {type: http, behavior: domain, url: https://example.org/News, path: providers/other}
dns:
  enable: true
  enhanced-mode: fake-ip
  nameserver: [192.0.2.1]
  nameserver-policy:
    'rule-set:news': 192.0.2.2
    'rule-set:sports': 192.0.2.3
    'rule-set: news, sports': 192.0.2.4
    'RULE-SET:News,news, sports': [192.0.2.5]
    'geosite:news': 192.0.2.6
    '+.news': 192.0.2.7
  proxy-server-nameserver-policy:
    'rUle-seT:news': 192.0.2.8
    'rule-set:sports, news': 192.0.2.9
  fake-ip-filter-mode: rule
  fake-ip-filter:
    - RULE-SET,news,real-ip
    - RULE-SET,sports,real-ip
    - NOT,((RULE-SET,news)),fake-ip
    - DOMAIN,news,real-ip
    - MATCH,fake-ip
rules: ['MATCH,edge']
"#;
        let settings = AppSettings::default();
        let (mut profile, _) = Profile::parse(sub).unwrap();
        let first = profile
            .render_candidate(
                &settings,
                OutboundMode::Rule,
                None,
                &Default::default(),
                false,
            )
            .unwrap();
        let raw = profile.into_yaml();
        assert_eq!(raw, sub);
        let reload =
            build_runtime_config(&settings, OutboundMode::Rule, false, Some(&raw)).unwrap();
        assert_eq!(first, reload);
        let verified =
            meowoo_helper_proto::verify_and_canonicalize_privileged_config(&reload).unwrap();
        for config in [first, verified.canonical_yaml] {
            let doc = parse_yaml_no_duplicate_keys(&config).unwrap();
            let dns = &doc["dns"];
            assert!(doc["rule-providers"].get("news").is_none());
            assert_eq!(
                dns["nameserver-policy"],
                json!({
                    "rule-set:sports": "192.0.2.3",
                    "rule-set:News,sports": ["192.0.2.5"],
                    "geosite:news": "192.0.2.6",
                    "+.news": "192.0.2.7"
                })
            );
            assert_eq!(
                dns["proxy-server-nameserver-policy"],
                json!({"rule-set:sports":"192.0.2.9"})
            );
            assert_eq!(
                dns["fake-ip-filter"],
                json!([
                    "RULE-SET,sports,real-ip",
                    "DOMAIN,news,real-ip",
                    "MATCH,fake-ip"
                ])
            );
        }
    }

    #[test]
    fn explicit_dns_policy_wins_even_with_equivalent_prefix_case_and_spacing() {
        let mut dns = json!({
            "nameserver-policy": {
                "rule-set:one,old,two": ["192.0.2.1"],
                " RULE-SET: one, two ": ["192.0.2.2"],
                "rule-set:One,old,two": "192.0.2.3"
            },
            "proxy-server-nameserver-policy": {
                "rule-set:old,docs": "192.0.2.1",
                "Rule-set:docs": "192.0.2.4"
            },
            "fake-ip-filter": [format!("rule-set:old,{}video", "live,".repeat(8192))]
        });
        prune_dns_sets(dns.as_object_mut().unwrap(), &HashSet::from(["old".into()]));
        assert_eq!(
            dns["nameserver-policy"],
            json!({
                " RULE-SET: one, two ": ["192.0.2.2"],
                "rule-set:One,two":"192.0.2.3"
            })
        );
        assert_eq!(
            dns["proxy-server-nameserver-policy"],
            json!({"Rule-set:docs":"192.0.2.4"})
        );
        assert_eq!(
            dns["fake-ip-filter"][0],
            format!("rule-set:{}video", "live,".repeat(8192))
        );
    }

    #[test]
    fn provider_pruning_preserves_dns_patterns_and_unrelated_colon_keys() {
        let mut map = json!({
            "rule-providers":{"old":{"type":"http","url":"https://localhost/private"}},
            "dns": {
                "fake-ip-filter":["*.old","geosite:old","rule-set:old","rule-set:one,old,two","rule-set:Old","old"],
                "nameserver-policy":{"localhost":"old","RULE-SET:one":"ok","rule-set:other":"keep"},
                "fallback-filter":{"domain":["+.old", "rule-set:old", "rule-set:one,old"]}
            }
        });
        take_base_rules(map.as_object_mut().unwrap());
        assert_eq!(
            map["dns"]["fake-ip-filter"],
            json!([
                "*.old",
                "geosite:old",
                "rule-set:one,two",
                "rule-set:Old",
                "old"
            ])
        );
        assert_eq!(
            map["dns"]["nameserver-policy"],
            json!({"localhost":"old","RULE-SET:one":"ok","rule-set:other":"keep"})
        );
        assert_eq!(
            map["dns"]["fallback-filter"]["domain"],
            json!(["+.old", "rule-set:one"])
        );
    }

    #[test]
    fn provider_aliases_cannot_promote_local_files_or_leave_dangling_references() {
        let sub = r#"
proxy-providers:
  local: {TYPE: FILE, path: repo}
  hidden: {path: 'a/. /'}
  remote: {TYPE: http, URL: 'https://example.org', path: repo}
proxy-groups:
  - {name: g, type: select, use: [local, hidden, remote]}
rule-providers:
  local: {tYpE: ' File ', path: repo}
  hidden: {path: 'secret/. /./'}
  safe: {TYPE: file, PATH: './providers//ok'}
rules: ['RULE-SET,local,DIRECT', 'RULE-SET,hidden,DIRECT', 'RULE-SET,safe,DIRECT', 'MATCH,g']
"#;
        let rendered = build_runtime_config(
            &AppSettings::default(),
            OutboundMode::Rule,
            false,
            Some(sub),
        )
        .unwrap();
        let doc = parse_yaml_no_duplicate_keys(&rendered).unwrap();
        assert_eq!(
            doc["proxy-providers"],
            json!({"remote":{"type":"http","url":"https://example.org","path":"providers/repo"}})
        );
        assert_eq!(doc["proxy-groups"][0]["use"], json!(["remote"]));
        assert_eq!(
            doc["rule-providers"],
            json!({"safe":{"type":"file","path":"providers/ok"}})
        );
        assert_eq!(doc["rules"], json!(["RULE-SET,safe,DIRECT", "MATCH,g"]));
        assert_eq!(doc["rules"], json!(extract_base_rules(Some(sub)).unwrap()));
        meowoo_helper_proto::verify_and_canonicalize_privileged_config(&rendered).unwrap();
    }

    #[test]
    fn provider_paths_reuse_helper_validation_without_promoting_unsafe_local_files() {
        for section in ["rule-providers", "proxy-providers"] {
            let mut map = Map::new();
            map.insert(section.into(), json!({
                "legacy": {"type":"http","url":"https://sample.test/rules","path":" ./cache//./a.yaml "},
                "scoped": {"type":"file","path":"./providers//b.yaml"},
                "hidden": {"path":"cache/.private"},
                "escape": {"path":"a/../b"},
                "reserved": {"path":"./CoNfIg.YaMl/"},
                "root": {"path":"/absolute"},
                "home": {"path":"~/secret"},
                "local": {"type":" FILE ","path":"cache/a.yaml"},
                "bare": {"path":"./providers/"},
                "trailing": {"path":"cache/data /./"},
                "empty": {"path":"providers/ /."},
                "wrong": "bad"
            }));
            let removed = sanitize_providers(&mut map, section);
            assert_eq!(map[section]["trailing"]["path"], "providers/cache/data");
            assert!(removed.contains("empty"));
            assert_eq!(removed.len(), 9);
            assert_eq!(map[section]["legacy"]["path"], "providers/cache/a.yaml");
            assert_eq!(map[section]["scoped"]["path"], "providers/b.yaml");
        }
    }

    #[test]
    fn group_fallback_distinguishes_notices_and_provider_membership() {
        let notice = "剩余流量: 10 GB";
        let proxies = HashSet::from([notice.to_owned(), "bad".to_owned()]);
        let providers = HashSet::from(["gone".to_owned()]);
        let mut group = json!({"use":["gone","kept"],"proxies":[notice]});
        sanitize_group(&mut group, &proxies, &providers).unwrap();
        assert_eq!(group, json!({"use":["kept"],"proxies":[]}));
        let mut group = json!({"use":["gone"],"proxies":[notice,"bad"]});
        assert!(matches!(
            sanitize_group(&mut group, &proxies, &providers),
            Err(ConfigGenError::NoticesOnly)
        ));
        for key in [
            "include-all",
            "include-all-proxies",
            "include-all-providers",
        ] {
            let mut group = json!({"use":["gone"],"proxies":[notice],key:true});
            sanitize_group(&mut group, &proxies, &providers).unwrap();
            assert_eq!(group, json!({"proxies":[],key:true}));
        }
        let mut group = json!({"use":["gone"],"proxies":["bad"]});
        sanitize_group(&mut group, &proxies, &providers).unwrap();
        assert_eq!(group, json!({"proxies":["DIRECT"]}));
    }

    #[test]
    fn large_hosts_merge_preserves_case_collisions_wildcards_and_entry_limit() {
        let mut hosts = Map::new();
        let mut system = SystemHostsSnapshot::default();
        for i in 0..MAX_HOSTS_ENTRIES - 2 {
            hosts.insert(format!("H{i}.EXAMPLE."), "192.0.2.1".into());
            system
                .entries
                .insert(format!("h{i}.example"), vec!["127.0.0.1".into()]);
        }
        hosts.insert("*.dev.test".into(), "192.0.2.1".into());
        hosts.insert("z.example".into(), "192.0.2.2".into());
        system.entries.insert(
            "web.dev.test".into(),
            vec!["::1".into(), "127.0.0.1".into()],
        );
        system
            .entries
            .insert("notdev.test".into(), vec!["::1".into()]);
        apply_system_hosts_overrides(&mut hosts, &system);
        assert_eq!(hosts.len(), MAX_HOSTS_ENTRIES);
        assert_eq!(hosts["web.dev.test"], json!(["::1", "127.0.0.1"]));
        assert_eq!(hosts["*.dev.test"], "192.0.2.1");
        assert!(!hosts.contains_key("notdev.test"));
        assert!(!hosts.contains_key("z.example"));
        for i in 0..MAX_HOSTS_ENTRIES - 2 {
            assert_eq!(hosts[&format!("h{i}.example")], "127.0.0.1");
        }
    }

    #[test]
    fn plain_and_wrapped_links_share_notice_filtering_and_stable_names() {
        use base64::Engine as _;
        let mut links = String::from("trojan://token@host.test#剩余流量%3A%201%20GB\n");
        for i in 0..768 {
            links.push_str(&format!(
                "trojan://token@host-{i}.test:443?type=ws&host=ws.test&path=%2Fx#node\n"
            ));
        }
        let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&links);
        let (plain, count) = normalize_profile_content(&links).unwrap();
        assert_eq!(count, 768);
        assert!(plain.contains("node (768)"));
        assert_eq!(normalize_profile_content(&encoded).unwrap(), (plain, count));
    }

    #[test]
    fn explicit_yaml_keys_win_over_embedded_links_for_owned_and_borrowed_profiles() {
        let yaml = concat!(
            "? proxies\n",
            ": [{name: normal, dialer-proxy: upstream}, {name: '剩余流量: 3 GB'}]\n",
            "description: |\n  trojan://token@host.test#embedded\n",
            "rules: ['  MATCH,DIRECT  ']\n"
        );
        let source = format!("\u{feff}{yaml}");
        let borrowed = normalize_profile_content(&source).unwrap();
        assert_eq!(borrowed, (yaml.into(), 1));
        assert_eq!(normalize_profile(Cow::Owned(source)).unwrap(), borrowed);
        assert_eq!(single_node_name(yaml).as_deref(), Some("normal"));
        assert_eq!(runtime_dialers(yaml)["normal"], "upstream");
        assert_eq!(
            extract_base_rules(Some(yaml)).unwrap(),
            ["  MATCH,DIRECT  "]
        );
    }

    #[test]
    fn nameserver_pruning_distinguishes_implicit_ports_fragments_and_invalid_ports() {
        for (uri, port) in [
            ("[::1]", 53),
            ("::1#proxy", 53),
            ("UDP://LOCALHOST/", 53),
            ("tls://127.0.0.2", 853),
            ("quic://[::1]#fallback", 853),
            ("https://[::1]/dns-query", 443),
            ("h3://localhost?param=1", 443),
            ("unknown://[localhost]:1199", 1199),
            ("http://localhost:53/dns", 53),
        ] {
            assert!(nameserver_targets_loopback_port(uri, port), "{uri}");
            assert!(!nameserver_targets_loopback_port(uri, port + 1), "{uri}");
        }
        for invalid in [
            "[::1]:+53",
            "localhost:+53",
            "localhost:５３",
            "unknown://127.0.0.1",
            "localhost.example:53",
        ] {
            assert!(!nameserver_targets_loopback_port(invalid, 53), "{invalid}");
        }
    }

    #[test]
    fn link_lists_never_override_explicit_or_escaped_yaml_keys() {
        let link = "trojan://user@edge.example#first";
        let yaml = format!("{link}: ignored\n\"pro\\u0078ies\": [{{name: from-yaml}}]\n");
        assert_eq!(normalize_profile_content(&yaml).unwrap(), (yaml, 1));
        let plain = format!("{link}\r\n{link}\r\n");
        assert_eq!(
            normalize_profile_content(&plain).unwrap(),
            crate::uri_convert::convert_uri_subscription_to_yaml(&plain).unwrap()
        );
        let nested = "description: {rules: [], proxies: [{name: hidden}]}";
        assert!(normalize_profile_content(nested).is_err());
    }

    #[test]
    fn owned_hosts_match_filtered_hosts_even_for_malformed_and_overlong_lists() {
        for raw in [
            Value::Null,
            json!({}),
            json!({"a":"::1","*.A":"test.example."}),
            json!({"valid":["127.0.0.1",null,"bad","::1"],"bad key":"::1","empty":[]}),
            json!({"overflow":vec!["::1";MAX_HOSTS_VALUES_PER_ENTRY+1]}),
        ] {
            let filtered = sanitize_hosts_map(&raw);
            assert_eq!(subscription_hosts(raw), filtered);
        }
    }

    #[test]
    fn download_summaries_keep_target_position_and_status_specific_advice() {
        use DownloadErrorKind::*;
        for (kind, expected) in [
            (ClientInit, "初始化网络下载客户端失败，请稍后重试。"),
            (InvalidUrl, "订阅链接格式无效，请检查后重新输入。"),
            (
                Timeout,
                "连接订阅服务器（站点）超时，请检查网络连接或稍后重试。",
            ),
            (
                DnsLookup,
                "无法解析订阅域名（站点），请检查订阅链接是否正确以及当前 DNS 设置。",
            ),
            (
                ConnectionRefused,
                "无法连接到订阅服务器（站点），目标地址拒绝连接，请检查链接或服务状态。",
            ),
            (
                Tls,
                "与订阅服务器（站点）建立安全连接（TLS）失败，请检查系统时间或证书配置。",
            ),
            (
                Connection,
                "无法连接到订阅服务器（站点），请检查网络连接后重试。",
            ),
            (
                HttpStatus(401),
                "订阅服务器（站点）拒绝访问（HTTP 401），请检查订阅链接是否有效或已过期。",
            ),
            (
                HttpStatus(403),
                "订阅服务器（站点）拒绝访问（HTTP 403），请检查订阅链接是否有效或已过期。",
            ),
            (
                HttpStatus(404),
                "订阅地址不存在（HTTP 404，站点），请核对订阅链接是否正确。",
            ),
            (
                HttpStatus(429),
                "订阅服务器（站点）请求过于频繁（HTTP 429），请稍后再试。",
            ),
            (
                HttpStatus(499),
                "订阅请求被服务器拒绝（HTTP 499，站点），请检查订阅链接是否有效。",
            ),
            (
                HttpStatus(500),
                "订阅服务器暂时不可用（HTTP 500，站点），请稍后重试。",
            ),
            (
                HttpStatus(302),
                "订阅服务器返回异常状态（HTTP 302，站点），请稍后重试。",
            ),
            (
                Redirect,
                "订阅地址（站点）重定向异常，请检查订阅链接是否有效。",
            ),
            (
                ResponseBody,
                "读取订阅服务器（站点）返回内容失败，请检查网络连接后重试。",
            ),
            (Other, "下载订阅失败（站点），请检查链接或网络连接后重试。"),
        ] {
            assert_eq!(format_download_kind_zh("站点", kind), expected);
        }
    }
}
