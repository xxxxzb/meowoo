//! Shared privileged and user-mode configuration validation, SSRF guards, and canonical YAML
//! serialization.
//!
//! Security boundary:
//! - Rejects duplicate YAML mapping keys and excessive nesting during deserialization to prevent
//!   parser differentials between Meowoo and `meow-rs`.
//! - Re-serializes every validated configuration into canonical sorted YAML so downstream cores
//!   only ever execute the exact structure that passed policy checks.

use std::collections::BTreeMap;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Component, Path};

use serde::de::{
    self, Deserialize, DeserializeSeed as _, Deserializer, MapAccess, SeqAccess, Visitor,
};
use serde_json::{Map, Number, Value};
use url::{Host, Url};

use crate::{ALLOWED_LAN_SOURCES, is_loopback_bind, validate_dns_listen, validate_hosts_section};

const MAX_YAML_DEPTH: usize = 32;
const MAX_PROXY_DEPTH: usize = 16;

/// Maximum timeout (in milliseconds) accepted by delay probe endpoints.
pub const MAX_DELAY_TIMEOUT_MS: u32 = 60_000;

/// Strict top-level YAML allowlist matching `meowoo_core_manager::build_runtime_config`.
pub const ALLOWED_TOP_LEVEL_KEYS: &[&str] = &[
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

/// Strict `dns` subkey allowlist under the privileged helper.
pub const ALLOWED_PRIVILEGED_DNS_KEYS: &[&str] = &[
    "enable",
    "ipv6",
    "listen",
    "enhanced-mode",
    "fake-ip-range",
    "fake-ip-range6",
    "fake-ip-filter",
    "fake-ip-filter-mode",
    "default-nameserver",
    "nameserver",
    "fallback",
    "fallback-filter",
    "proxy-server-nameserver",
    "proxy-server-nameserver-policy",
    "direct-nameserver",
    "direct-nameserver-follow-policy",
    "nameserver-policy",
    "nameserver-policy-exclusive",
    "prefer-h3",
    "use-hosts",
    "use-system-hosts",
];

/// Strict `tun` subkey allowlist under the privileged helper.
pub const ALLOWED_PRIVILEGED_TUN_KEYS: &[&str] = &[
    "enable",
    "stack",
    "auto-route",
    "auto-detect-interface",
    "dns-hijack",
    "mtu",
    "strict-route",
    "endpoint-independent-nat",
    "udp-timeout",
    "device",
    "inet4-address",
    "inet6-address",
    "route-address",
    "route-exclude-address",
    "include-interface",
    "exclude-interface",
];

/// In-process built-in Shadowsocks plugins supported by `meow-rs` without spawning external binaries.
pub const BUILTIN_SS_PLUGINS: &[&str] = &[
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

pub const RESERVED_HOME_FILENAMES: &[&str] = &[
    "country.mmdb",
    "geoip.dat",
    "geosite.dat",
    "asn.mmdb",
    "config.yaml",
    "meow.pid",
    "current.json",
    "secret",
    "ctl.sock",
];

/// Verified and canonically re-serialized runtime configuration ready for `meow-rs`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedPrivilegedConfig {
    pub canonical_yaml: String,
    pub mixed_port: Option<u16>,
    pub tun_enabled: bool,
    pub provider_paths: Vec<String>,
}

/// Parses a YAML document into a JSON [`Value`] while rejecting duplicate mapping keys at every
/// depth, non-string mapping keys, non-finite floats, and excessive nesting depth.
///
/// # Errors
/// Returns a diagnostic string when YAML syntax is invalid or violates duplicate-key / depth rules.
pub fn parse_yaml_no_duplicate_keys(raw_yaml: &str) -> Result<Value, String> {
    let options = serde_saphyr::options! {
        duplicate_keys: serde_saphyr::DuplicateKeyPolicy::Error,
        with_snippet: false,
    };
    let wrapped: StrictYamlValue =
        serde_saphyr::from_str_with_options(raw_yaml, options).map_err(|e| match e.location() {
            Some(loc) => format!(
                "YAML parse error at line {}, column {}",
                loc.line(),
                loc.column()
            ),
            None => "YAML parse error".to_owned(),
        })?;
    Ok(wrapped.0)
}

struct StrictYamlValue(Value);

impl<'de> Deserialize<'de> for StrictYamlValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        StrictYamlSeed { depth: 0 }
            .deserialize(deserializer)
            .map(Self)
    }
}

#[derive(Clone, Copy)]
struct StrictYamlSeed {
    depth: usize,
}

impl<'de> de::DeserializeSeed<'de> for StrictYamlSeed {
    type Value = Value;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        if self.depth > MAX_YAML_DEPTH {
            return Err(de::Error::custom(format!(
                "YAML nesting depth exceeds limit of {MAX_YAML_DEPTH}"
            )));
        }
        deserializer.deserialize_any(StrictYamlVisitor { depth: self.depth })
    }
}

struct StrictYamlVisitor {
    depth: usize,
}

impl<'de> Visitor<'de> for StrictYamlVisitor {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a valid YAML value without duplicate mapping keys")
    }

    fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E> {
        Ok(Value::Bool(v))
    }

    fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
        Ok(Value::Number(v.into()))
    }

    fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
        Ok(Value::Number(v.into()))
    }

    fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
        Number::from_f64(v)
            .map(Value::Number)
            .ok_or_else(|| de::Error::custom("non-finite floating point value is not allowed"))
    }

    fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
        Ok(Value::String(v.to_string()))
    }

    fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
        Ok(Value::String(v))
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(Value::Null)
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(Value::Null)
    }

    fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        StrictYamlSeed {
            depth: self.depth + 1,
        }
        .deserialize(deserializer)
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let mut items = Vec::new();
        while let Some(elem) = seq.next_element_seed(StrictYamlSeed {
            depth: self.depth + 1,
        })? {
            items.push(elem);
        }
        Ok(Value::Array(items))
    }

    fn visit_map<A>(self, mut access: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut map = Map::new();
        while let Some(key) = access.next_key::<String>()? {
            if map.contains_key(&key) {
                return Err(de::Error::custom(format!(
                    "duplicate YAML mapping key '{key}'"
                )));
            }
            let val = access.next_value_seed(StrictYamlSeed {
                depth: self.depth + 1,
            })?;
            map.insert(key, val);
        }
        Ok(Value::Object(map))
    }
}

/// Structured error returned by [`validate_provider_url`] and [`validate_delay_probe_url`].
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum UrlPolicyError {
    #[error("{0}")]
    InvalidSyntax(String),
    #[error("{0}")]
    Forbidden(String),
}

/// Validates a `proxy-providers` or `rule-providers` remote URL (`https://` only, blocking
/// loopback, RFC1918 private, link-local, cloud metadata, CGNAT, unique-local, and unspecified
/// hosts).
///
/// # Errors
/// Returns [`UrlPolicyError`] when the URL syntax, scheme, or target host violates SSRF policy.
pub fn validate_provider_url(raw: &str) -> Result<(), UrlPolicyError> {
    validate_public_url(raw, false)
}

/// Validates a connectivity/delay probe URL (`http://` or `https://`, blocking loopback, RFC1918
/// private, link-local, cloud metadata, CGNAT, unique-local, and unspecified hosts).
///
/// # Errors
/// Returns [`UrlPolicyError`] when the URL syntax, scheme, or target host violates SSRF policy.
pub fn validate_delay_probe_url(raw: &str) -> Result<(), UrlPolicyError> {
    validate_public_url(raw, true)
}

fn validate_public_url(raw: &str, allow_http: bool) -> Result<(), UrlPolicyError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed
            .chars()
            .any(|c| c == '\0' || c.is_control() || c.is_whitespace())
    {
        return Err(UrlPolicyError::InvalidSyntax(
            "URL must be non-empty and free of control or whitespace characters".into(),
        ));
    }

    let parsed = Url::parse(trimmed)
        .map_err(|_| UrlPolicyError::InvalidSyntax("invalid URL syntax".to_string()))?;
    let scheme = parsed.scheme();
    let scheme_ok = if allow_http {
        matches!(scheme, "https" | "http")
    } else {
        scheme == "https"
    };
    if !scheme_ok {
        return Err(UrlPolicyError::Forbidden(if allow_http {
            format!("URL scheme '{scheme}' is forbidden; only http:// or https:// is permitted")
        } else {
            format!("URL scheme '{scheme}' is forbidden; only https:// is permitted")
        }));
    }

    if parsed.port() == Some(0) {
        return Err(UrlPolicyError::Forbidden("URL port 0 is forbidden".into()));
    }

    let Some(host) = parsed.host() else {
        return Err(UrlPolicyError::InvalidSyntax(
            "URL must specify a host".into(),
        ));
    };

    match host {
        Host::Ipv4(ip) => {
            if is_forbidden_ipv4(ip) {
                return Err(UrlPolicyError::Forbidden(format!(
                    "URL target IPv4 address '{ip}' is forbidden by SSRF policy"
                )));
            }
        }
        Host::Ipv6(ip) => {
            if is_forbidden_ipv6(ip) {
                return Err(UrlPolicyError::Forbidden(format!(
                    "URL target IPv6 address '{ip}' is forbidden by SSRF policy"
                )));
            }
        }
        Host::Domain(domain) => {
            validate_public_domain(domain)?;
        }
    }

    Ok(())
}

fn validate_public_domain(domain: &str) -> Result<(), UrlPolicyError> {
    let normalized = domain.trim_end_matches('.').to_ascii_lowercase();
    if normalized.is_empty() {
        return Err(UrlPolicyError::InvalidSyntax(
            "URL domain must not be empty".into(),
        ));
    }
    if let Ok(ip) = normalized.parse::<IpAddr>() {
        let forbidden = match ip {
            IpAddr::V4(v4) => is_forbidden_ipv4(v4),
            IpAddr::V6(v6) => is_forbidden_ipv6(v6),
        };
        if forbidden {
            return Err(UrlPolicyError::Forbidden(format!(
                "URL target IP '{ip}' is forbidden by SSRF policy"
            )));
        }
        return Ok(());
    }
    if normalized == "localhost"
        || normalized.ends_with(".localhost")
        || normalized.ends_with(".local")
        || normalized.ends_with(".internal")
        || normalized.ends_with(".home.arpa")
        || normalized == "metadata.goog"
        || normalized == "instance-data"
        || !normalized.contains('.')
    {
        return Err(UrlPolicyError::Forbidden(format!(
            "URL target host '{domain}' is forbidden by SSRF policy"
        )));
    }
    Ok(())
}

#[must_use]
fn is_forbidden_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || a == 0
        // RFC 6598 CGNAT (`100.64.0.0/10`, includes cloud metadata `100.100.100.200`).
        || (a == 100 && (b & 0b1100_0000) == 64)
        // Benchmarking / Clash fake-ip space (`198.18.0.0/15`).
        || (a == 198 && (b & 0b1111_1110) == 18)
        // Reserved (`240.0.0.0/4`).
        || a >= 240
}

#[must_use]
fn is_forbidden_ipv6(ip: Ipv6Addr) -> bool {
    let segs = ip.segments();
    if ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || ip.is_unique_local()
        || ip.is_unicast_link_local()
        // Deprecated site-local `fec0::/10`
        || (segs[0] & 0xffc0) == 0xfec0
    {
        return true;
    }
    if let Some(v4) = ip.to_ipv4()
        && is_forbidden_ipv4(v4)
    {
        return true;
    }
    // NAT64 well-known prefix `64:ff9b::/96`
    if segs[0] == 0x0064 && segs[1] == 0xff9b && segs[2..6] == [0, 0, 0, 0] {
        let embedded = Ipv4Addr::new(
            (segs[6] >> 8) as u8,
            segs[6] as u8,
            (segs[7] >> 8) as u8,
            segs[7] as u8,
        );
        if is_forbidden_ipv4(embedded) {
            return true;
        }
    }
    // 6to4 prefix `2002::/16`
    if segs[0] == 0x2002 {
        let embedded = Ipv4Addr::new(
            (segs[1] >> 8) as u8,
            segs[1] as u8,
            (segs[2] >> 8) as u8,
            segs[2] as u8,
        );
        if is_forbidden_ipv4(embedded) {
            return true;
        }
    }
    false
}

/// Validates a provider map key name against path traversal and reserved home filenames.
///
/// # Errors
/// Returns a diagnostic string when `name` contains unsafe path characters or reserved names.
pub fn validate_provider_name(name: &str, section: &str) -> Result<(), String> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || name != trimmed
        || name.starts_with('.')
        || name.contains('\0')
        || name.contains('/')
        || name.contains('\\')
        || name.contains("..")
        || name.chars().any(char::is_control)
    {
        return Err(format!(
            "{section} provider name '{name}' contains forbidden path characters"
        ));
    }
    if RESERVED_HOME_FILENAMES.contains(&trimmed.to_ascii_lowercase().as_str()) {
        return Err(format!(
            "{section} provider name '{name}' collides with a reserved helper home file"
        ));
    }
    Ok(())
}

/// Validates and normalizes a provider `path`, strictly restricting it to
/// `providers/<safe-relative-path>` so files directly inside `<root>/home/` can never be
/// overwritten.
///
/// # Errors
/// Returns a diagnostic string when `raw` escapes `providers/`, is absolute, contains `..`, or
/// targets hidden/reserved segments.
pub fn validate_provider_path(raw: &str, section: &str, name: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.contains('\0')
        || trimmed.starts_with('/')
        || trimmed.starts_with('~')
        || trimmed.contains('\\')
        || trimmed.chars().any(char::is_control)
    {
        return Err(format!(
            "{section}.{name}.path '{raw}' must be a safe relative path under providers/"
        ));
    }
    let path = Path::new(trimmed);
    if path.is_absolute() {
        return Err(format!(
            "{section}.{name}.path '{raw}' must be a relative path under providers/"
        ));
    }

    let mut segments = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => {
                let Some(seg_str) = seg.to_str() else {
                    return Err(format!("{section}.{name}.path must be valid UTF-8"));
                };
                if seg_str.is_empty() || seg_str.starts_with('.') {
                    return Err(format!(
                        "{section}.{name}.path '{raw}' contains forbidden hidden or empty segment"
                    ));
                }
                segments.push(seg_str);
            }
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "{section}.{name}.path '{raw}' escapes helper providers/ directory"
                ));
            }
        }
    }

    if segments.len() < 2 || segments[0] != "providers" {
        return Err(format!(
            "{section}.{name}.path '{raw}' must reside strictly under providers/<relative-path>"
        ));
    }

    Ok(segments.join("/"))
}

fn is_empty_yaml_value(val: &Value) -> bool {
    match val {
        Value::Null => true,
        Value::String(s) => s.trim().is_empty(),
        Value::Array(a) => a.is_empty(),
        _ => false,
    }
}

fn normalize_key(key: &str) -> String {
    key.trim().to_ascii_lowercase().replace('_', "-")
}

fn is_http_request_path_key(key_norm: &str) -> bool {
    matches!(key_norm, "ws-path")
}

fn is_file_path_key(key_norm: &str) -> bool {
    if is_http_request_path_key(key_norm) {
        return false;
    }
    key_norm == "file" || key_norm.ends_with("-file") || key_norm.ends_with("-path")
}

fn check_http_request_path(val: &str, context: &str) -> Result<(), String> {
    let trimmed = val.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    if trimmed.contains('\0')
        || trimmed.contains('\\')
        || trimmed.contains("..")
        || trimmed.chars().any(char::is_control)
    {
        return Err(format!(
            "{context} contains forbidden path or control characters"
        ));
    }
    Ok(())
}

fn check_kcptun_psk(val: &str, context: &str) -> Result<(), String> {
    let trimmed = val.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    if trimmed.contains('\0')
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('~')
        || trimmed.contains("..")
        || trimmed.starts_with("-----BEGIN ")
        || trimmed.chars().any(char::is_control)
    {
        return Err(format!(
            "{context} contains forbidden path, PEM, or control characters"
        ));
    }
    Ok(())
}

fn is_pem_only_key(key_norm: &str) -> bool {
    matches!(
        key_norm,
        "certificate"
            | "private-key"
            | "cert"
            | "key"
            | "ca"
            | "ca-str"
            | "client-cert"
            | "client-key"
            | "root-ca"
    )
}

fn is_fingerprint_key(key_norm: &str) -> bool {
    key_norm.contains("fingerprint") || key_norm == "pinned-peer-certificate-chain-sha256"
}

fn is_valid_wireguard_base64_key(raw: &str) -> bool {
    let trimmed = raw.trim();
    if !(43..=44).contains(&trimmed.len()) {
        return false;
    }
    let bytes = trimmed.as_bytes();
    let pad = bytes.iter().rev().take_while(|&&b| b == b'=').count();
    if pad > 1 {
        return false;
    }
    let data = &bytes[..bytes.len() - pad];
    if !data
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'-' | b'_'))
    {
        return false;
    }
    // 32 raw bytes encode to 43 base64url chars (no pad) or 44 base64 chars with 1 '='.
    (trimmed.len() == 43 && pad == 0) || (trimmed.len() == 44 && pad == 1)
}

fn check_inline_pem(val: &str, context: &str) -> Result<(), String> {
    let trimmed = val.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    if trimmed.contains('\0') || !trimmed.starts_with("-----BEGIN ") {
        return Err(format!(
            "{context} file paths are forbidden under privileged helper; only inline PEM is permitted"
        ));
    }
    Ok(())
}

fn check_fingerprint_value(val: &str, context: &str) -> Result<(), String> {
    let trimmed = val.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    if trimmed.contains('\0')
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('~')
        || trimmed.contains("..")
        || trimmed.chars().any(char::is_control)
    {
        return Err(format!(
            "{context} contains forbidden path or control characters"
        ));
    }
    Ok(())
}

fn validate_plugin_opts_string(raw: &str, context: &str, is_kcptun: bool) -> Result<(), String> {
    for part in raw.split(';') {
        let Some((raw_k, raw_v)) = part.split_once('=') else {
            continue;
        };
        let key_norm = normalize_key(raw_k);
        let val = raw_v.trim();
        let field_ctx = format!("{context}.{}", raw_k.trim());
        if key_norm == "allow-external-plugin" && !val.eq_ignore_ascii_case("false") {
            return Err(format!(
                "{field_ctx} must be false or omitted under privileged helper"
            ));
        }
        if key_norm == "plugin" && !val.is_empty() && !BUILTIN_SS_PLUGINS.contains(&val) {
            return Err(format!(
                "external proxy plugin '{val}' in {field_ctx} is forbidden under privileged helper"
            ));
        }
        if is_http_request_path_key(&key_norm) {
            check_http_request_path(val, &field_ctx)?;
        }
        if is_file_path_key(&key_norm) && !val.is_empty() {
            return Err(format!(
                "{field_ctx} file paths are forbidden under privileged helper"
            ));
        }
        if is_pem_only_key(&key_norm) {
            if is_kcptun && key_norm == "key" {
                check_kcptun_psk(val, &field_ctx)?;
            } else {
                check_inline_pem(val, &field_ctx)?;
            }
        }
        if is_fingerprint_key(&key_norm) {
            check_fingerprint_value(val, &field_ctx)?;
        }
    }
    Ok(())
}

fn validate_proxy_object_fields(
    map: &Map<String, Value>,
    context: &str,
    is_wireguard_top: bool,
    is_kcptun_plugin_opts: bool,
    depth: usize,
) -> Result<(), String> {
    if depth > MAX_PROXY_DEPTH {
        return Err(format!("{context} exceeds maximum nesting depth"));
    }
    let is_kcptun_proxy = map
        .get("plugin")
        .and_then(Value::as_str)
        .is_some_and(|p| p.trim() == "kcptun");
    for (k, v) in map {
        let key_norm = normalize_key(k);
        let field_ctx = format!("{context}.{k}");

        if key_norm == "plugin" {
            if !is_empty_yaml_value(v) {
                let Some(plugin) = v.as_str() else {
                    return Err(format!("{field_ctx} must be a string"));
                };
                if !BUILTIN_SS_PLUGINS.contains(&plugin.trim()) {
                    return Err(format!(
                        "external proxy plugin '{plugin}' in {field_ctx} is forbidden under privileged helper"
                    ));
                }
            }
            continue;
        }

        if key_norm == "allow-external-plugin" {
            if !v.is_null() && v.as_bool() != Some(false) {
                return Err(format!(
                    "{field_ctx} must be false or omitted under privileged helper"
                ));
            }
            continue;
        }

        if key_norm == "plugin-opts" {
            match v {
                Value::Null => {}
                Value::Object(sub) => {
                    validate_proxy_object_fields(
                        sub,
                        &field_ctx,
                        false,
                        is_kcptun_proxy,
                        depth + 1,
                    )?;
                }
                Value::String(raw) => {
                    validate_plugin_opts_string(raw, &field_ctx, is_kcptun_proxy)?;
                }
                _ => {
                    return Err(format!("{field_ctx} must be a mapping or string"));
                }
            }
            continue;
        }

        if is_http_request_path_key(&key_norm) {
            if !is_empty_yaml_value(v) {
                let Some(s) = v.as_str() else {
                    return Err(format!("{field_ctx} must be a string"));
                };
                check_http_request_path(s, &field_ctx)?;
            }
            continue;
        }

        if is_file_path_key(&key_norm) {
            if !is_empty_yaml_value(v) {
                return Err(format!(
                    "{field_ctx} file paths are forbidden under privileged helper"
                ));
            }
            continue;
        }

        if is_pem_only_key(&key_norm) {
            if !is_empty_yaml_value(v) {
                let Some(s) = v.as_str() else {
                    return Err(format!("{field_ctx} must be an inline PEM string"));
                };
                if is_wireguard_top && key_norm == "private-key" {
                    if !is_valid_wireguard_base64_key(s) {
                        return Err(format!(
                            "{field_ctx} must be a valid base64 WireGuard key, not a file path"
                        ));
                    }
                } else if is_kcptun_plugin_opts && key_norm == "key" {
                    check_kcptun_psk(s, &field_ctx)?;
                } else {
                    check_inline_pem(s, &field_ctx)?;
                }
            }
            continue;
        }

        if is_fingerprint_key(&key_norm) {
            if !is_empty_yaml_value(v) {
                let Some(s) = v.as_str() else {
                    return Err(format!("{field_ctx} must be a string"));
                };
                check_fingerprint_value(s, &field_ctx)?;
            }
            continue;
        }

        validate_proxy_nested_value(v, &field_ctx, depth + 1)?;
    }
    Ok(())
}

fn validate_proxy_nested_value(val: &Value, context: &str, depth: usize) -> Result<(), String> {
    if depth > MAX_PROXY_DEPTH {
        return Err(format!("{context} exceeds maximum nesting depth"));
    }
    match val {
        Value::Object(sub) => validate_proxy_object_fields(sub, context, false, false, depth),
        Value::Array(items) => {
            for (i, item) in items.iter().enumerate() {
                validate_proxy_nested_value(item, &format!("{context}[{i}]"), depth + 1)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Validates a single proxy entry from `proxies[*]` (top-level and arbitrarily nested fields) so
/// no proxy can read arbitrary root filesystem paths or execute external SIP003 plugins.
///
/// # Errors
/// Returns a diagnostic string when the proxy is not a mapping or contains forbidden plugins or
/// filesystem-path fields.
pub fn validate_proxy_entry(proxy: &Value, proxy_idx: usize) -> Result<(), String> {
    let context = format!("proxies[{proxy_idx}]");
    let Some(obj) = proxy.as_object() else {
        return Err(format!("{context} must be a mapping"));
    };
    let is_wireguard = obj
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|t| t.trim().eq_ignore_ascii_case("wireguard"));
    validate_proxy_object_fields(obj, &context, is_wireguard, false, 0)
}

/// Filters a `proxies` YAML array, keeping only entries that pass [`validate_proxy_entry`].
#[must_use]
pub fn sanitize_proxies_array(proxies: &Value) -> Vec<Value> {
    let Some(items) = proxies.as_array() else {
        return Vec::new();
    };
    items
        .iter()
        .enumerate()
        .filter_map(|(idx, entry)| {
            validate_proxy_entry(entry, idx)
                .ok()
                .map(|()| entry.clone())
        })
        .collect()
}

fn validate_provider_entry(
    name: &str,
    entry: &Value,
    section_key: &str,
) -> Result<(Value, Option<String>), String> {
    validate_provider_name(name, section_key)?;
    let Some(entry_map) = entry.as_object() else {
        return Err(format!("{section_key}.{name} must be a mapping"));
    };
    let mut clean_entry = entry_map.clone();
    let entry_ctx = format!("{section_key}.{name}");

    let provider_type = match entry_map.get("type") {
        Some(v) if !v.is_null() => {
            let Some(s) = v.as_str() else {
                return Err(format!("{entry_ctx}.type must be a string"));
            };
            let lowered = s.trim().to_ascii_lowercase();
            if !matches!(lowered.as_str(), "http" | "file" | "inline") {
                return Err(format!(
                    "{entry_ctx}.type '{s}' is not permitted under privileged helper"
                ));
            }
            clean_entry.insert("type".into(), Value::String(lowered.clone()));
            Some(lowered)
        }
        _ => None,
    };

    if let Some(url_val) = entry_map.get("url")
        && !url_val.is_null()
    {
        let Some(url_str) = url_val.as_str() else {
            return Err(format!("{entry_ctx}.url must be a string"));
        };
        validate_provider_url(url_str).map_err(|e| format!("{entry_ctx}.url: {e}"))?;
    } else if provider_type.as_deref() == Some("http") {
        return Err(format!(
            "{entry_ctx}.url is required for http provider under privileged helper"
        ));
    }

    let mut normalized_path = None;
    if let Some(path_val) = entry_map.get("path")
        && !path_val.is_null()
    {
        let Some(path_str) = path_val.as_str() else {
            return Err(format!("{entry_ctx}.path must be a string"));
        };
        let canonical_path = validate_provider_path(path_str, section_key, name)?;
        clean_entry.insert("path".into(), Value::String(canonical_path.clone()));
        normalized_path = Some(canonical_path);
    } else if provider_type.as_deref() == Some("file") {
        return Err(format!(
            "{entry_ctx}.path is required for file provider under privileged helper"
        ));
    }

    if section_key == "proxy-providers" {
        if let Some(ext_val) = entry_map.get("allow-external-plugin")
            && !ext_val.is_null()
            && ext_val.as_bool() != Some(false)
        {
            return Err(format!(
                "{entry_ctx}.allow-external-plugin must be false or omitted under privileged helper"
            ));
        }
        if let Some(hc_val) = entry_map.get("health-check")
            && !hc_val.is_null()
        {
            let Some(hc_map) = hc_val.as_object() else {
                return Err(format!("{entry_ctx}.health-check must be a mapping"));
            };
            if let Some(hc_url) = hc_map.get("url")
                && !is_empty_yaml_value(hc_url)
            {
                let Some(s) = hc_url.as_str() else {
                    return Err(format!("{entry_ctx}.health-check.url must be a string"));
                };
                validate_delay_probe_url(s)
                    .map_err(|e| format!("{entry_ctx}.health-check.url: {e}"))?;
            }
        }
        if let Some(ov_val) = entry_map.get("override")
            && !ov_val.is_null()
        {
            let Some(ov_map) = ov_val.as_object() else {
                return Err(format!("{entry_ctx}.override must be a mapping"));
            };
            validate_proxy_object_fields(
                ov_map,
                &format!("{entry_ctx}.override"),
                false,
                false,
                0,
            )?;
        }
    }

    for (k, v) in entry_map {
        let key_norm = normalize_key(k);
        if matches!(
            key_norm.as_str(),
            "type" | "url" | "path" | "allow-external-plugin" | "health-check" | "override"
        ) {
            continue;
        }
        let field_ctx = format!("{entry_ctx}.{k}");
        if key_norm == "plugin" || key_norm == "plugin-opts" {
            return Err(format!("{field_ctx} is forbidden under privileged helper"));
        }
        if is_file_path_key(&key_norm) && !is_empty_yaml_value(v) {
            return Err(format!(
                "{field_ctx} file paths are forbidden under privileged helper"
            ));
        }
        if is_pem_only_key(&key_norm) && !is_empty_yaml_value(v) {
            let Some(s) = v.as_str() else {
                return Err(format!("{field_ctx} must be an inline PEM string"));
            };
            check_inline_pem(s, &field_ctx)?;
        }
    }

    Ok((Value::Object(clean_entry), normalized_path))
}

/// Validates a `proxy-providers` or `rule-providers` section and returns the normalized mapping
/// together with every canonical `providers/...` relative path referenced.
///
/// # Errors
/// Returns a diagnostic string on invalid provider names, SSRF-violating URLs, escaping paths,
/// `allow-external-plugin: true`, or unsafe nested fields.
pub fn validate_providers_section(
    providers: &Value,
    section_key: &str,
) -> Result<(Map<String, Value>, Vec<String>), String> {
    let Some(map) = providers.as_object() else {
        return Err(format!("{section_key} must be a mapping"));
    };

    let mut normalized = Map::new();
    let mut paths = Vec::new();
    for (name, entry) in map {
        let (clean_entry, maybe_path) = validate_provider_entry(name, entry, section_key)?;
        if let Some(p) = maybe_path {
            paths.push(p);
        }
        normalized.insert(name.clone(), clean_entry);
    }

    Ok((normalized, paths))
}

/// Filters a `proxy-providers` or `rule-providers` YAML mapping for user-mode config generation,
/// dropping any entry that fails provider security validation.
#[must_use]
pub fn sanitize_providers_section(
    providers: &Value,
    section_key: &str,
) -> Option<Map<String, Value>> {
    let map = providers.as_object()?;
    let mut clean = Map::new();
    for (name, entry) in map {
        if let Ok((valid_entry, _)) = validate_provider_entry(name, entry, section_key) {
            clean.insert(name.clone(), valid_entry);
        }
    }
    if clean.is_empty() { None } else { Some(clean) }
}

/// Validates the `tun` section against [`ALLOWED_PRIVILEGED_TUN_KEYS`] and strict field types.
///
/// # Errors
/// Returns a diagnostic string when `tun` contains unlisted keys or invalid value types.
pub fn validate_tun_section(tun: &Value) -> Result<(), String> {
    let Some(tun_map) = tun.as_object() else {
        return Err("tun section must be a mapping".into());
    };
    for (k, v) in tun_map {
        if !ALLOWED_PRIVILEGED_TUN_KEYS.contains(&k.as_str()) {
            return Err(format!("tun.{k} is not permitted under privileged helper"));
        }
        if v.is_null() {
            continue;
        }
        match k.as_str() {
            "enable"
            | "auto-route"
            | "auto-detect-interface"
            | "strict-route"
            | "endpoint-independent-nat" => {
                if !v.is_boolean() {
                    return Err(format!("tun.{k} must be a boolean"));
                }
            }
            "stack" => {
                let Some(s) = v.as_str() else {
                    return Err("tun.stack must be a string".into());
                };
                if !matches!(
                    s.trim().to_ascii_lowercase().as_str(),
                    "system" | "gvisor" | "mixed"
                ) {
                    return Err(format!("unsupported tun.stack '{s}'"));
                }
            }
            "mtu" => {
                let Some(mtu) = v.as_u64() else {
                    return Err("tun.mtu must be an unsigned integer".into());
                };
                if !(576..=65_535).contains(&mtu) {
                    return Err(format!("tun.mtu {mtu} out of range (576..=65535)"));
                }
            }
            "udp-timeout" => {
                if v.as_u64().is_none() {
                    return Err("tun.udp-timeout must be an unsigned integer".into());
                }
            }
            "device" => {
                let Some(dev) = v.as_str() else {
                    return Err("tun.device must be a string".into());
                };
                let trimmed = dev.trim();
                if trimmed.is_empty()
                    || trimmed.len() > 32
                    || !trimmed
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                {
                    return Err(format!("invalid tun.device '{dev}'"));
                }
            }
            "dns-hijack"
            | "route-address"
            | "route-exclude-address"
            | "include-interface"
            | "exclude-interface" => {
                validate_string_array(v, &format!("tun.{k}"))?;
            }
            "inet4-address" | "inet6-address" => match v {
                Value::String(s) if !s.trim().is_empty() && !s.contains('\0') => {}
                Value::Array(_) => validate_string_array(v, &format!("tun.{k}"))?,
                _ => {
                    return Err(format!("tun.{k} must be a string or string array"));
                }
            },
            _ => {}
        }
    }
    Ok(())
}

/// Validates the `dns` section against [`ALLOWED_PRIVILEGED_DNS_KEYS`] and strict field types.
///
/// # Errors
/// Returns a diagnostic string when `dns` contains unlisted keys (including `nftset`), invalid
/// `dns.listen`, or invalid value types.
pub fn validate_dns_section(dns: &Value) -> Result<(), String> {
    let Some(dns_map) = dns.as_object() else {
        return Err("dns section must be a mapping".into());
    };
    for (k, v) in dns_map {
        if !ALLOWED_PRIVILEGED_DNS_KEYS.contains(&k.as_str()) {
            return Err(format!("dns.{k} is not permitted under privileged helper"));
        }
        if v.is_null() {
            continue;
        }
        match k.as_str() {
            "enable"
            | "ipv6"
            | "prefer-h3"
            | "use-hosts"
            | "use-system-hosts"
            | "direct-nameserver-follow-policy"
            | "nameserver-policy-exclusive" => {
                if !v.is_boolean() {
                    return Err(format!("dns.{k} must be a boolean"));
                }
            }
            "listen" => {
                if !is_empty_yaml_value(v) {
                    let Some(listen) = v.as_str() else {
                        return Err("dns.listen must be a string".into());
                    };
                    validate_dns_listen(listen)?;
                }
            }
            "enhanced-mode" => {
                let Some(mode) = v.as_str() else {
                    return Err("dns.enhanced-mode must be a string".into());
                };
                if !matches!(
                    mode.trim().to_ascii_lowercase().as_str(),
                    "fake-ip" | "redir-host" | "normal"
                ) {
                    return Err(format!("unsupported dns.enhanced-mode '{mode}'"));
                }
            }
            "fake-ip-range" | "fake-ip-range6" | "fake-ip-filter-mode" => {
                let Some(s) = v.as_str() else {
                    return Err(format!("dns.{k} must be a string"));
                };
                if s.contains('\0') {
                    return Err(format!("dns.{k} must not contain NUL bytes"));
                }
            }
            "fake-ip-filter" => {
                validate_string_array(v, "dns.fake-ip-filter")?;
            }
            "default-nameserver"
            | "nameserver"
            | "fallback"
            | "proxy-server-nameserver"
            | "direct-nameserver" => match v {
                Value::String(s) if !s.contains('\0') => {}
                Value::Array(_) => validate_string_array(v, &format!("dns.{k}"))?,
                _ => return Err(format!("dns.{k} must be a string or string array")),
            },
            "fallback-filter" | "proxy-server-nameserver-policy" | "nameserver-policy"
                if !v.is_object() =>
            {
                return Err(format!("dns.{k} must be a mapping"));
            }
            _ => {}
        }
    }
    Ok(())
}

fn validate_string_array(val: &Value, field: &str) -> Result<(), String> {
    let Some(arr) = val.as_array() else {
        return Err(format!("{field} must be an array of strings"));
    };
    for item in arr {
        let Some(s) = item.as_str() else {
            return Err(format!("{field} entries must be strings"));
        };
        if s.contains('\0') {
            return Err(format!("{field} entries must not contain NUL bytes"));
        }
    }
    Ok(())
}

/// Validates a configuration against the privileged helper's full security policy and returns a
/// canonically re-serialized YAML document with no duplicate keys or parser differentials.
///
/// # Errors
/// Returns a human-readable diagnostic on any syntax, schema, SSRF, path-escape, or policy violation.
pub fn verify_and_canonicalize_privileged_config(
    config_yaml: &str,
) -> Result<VerifiedPrivilegedConfig, String> {
    let parsed = parse_yaml_no_duplicate_keys(config_yaml)?;
    let Value::Object(mut map) = parsed else {
        return Err("config must be a mapping".into());
    };

    for key in map.keys() {
        if !ALLOWED_TOP_LEVEL_KEYS.contains(&key.as_str()) {
            return Err(format!(
                "top-level directive '{key}' is not permitted under privileged helper"
            ));
        }
    }

    let mut mixed_port = None;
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
        let Ok(port_u16) = u16::try_from(port) else {
            return Err(format!("port {port} in 'mixed-port' out of range"));
        };
        if port_u16 > 0 {
            mixed_port = Some(port_u16);
        }
    }

    if let Some(mode_val) = map.get("mode")
        && !mode_val.is_null()
    {
        let Some(mode) = mode_val.as_str() else {
            return Err("'mode' must be a string".into());
        };
        let lowered = mode.trim().to_ascii_lowercase();
        if !matches!(lowered.as_str(), "rule" | "global" | "direct") {
            return Err(format!("unsupported mode '{mode}'"));
        }
        map.insert("mode".into(), Value::String(lowered));
    }

    if let Some(level_val) = map.get("log-level")
        && !level_val.is_null()
    {
        let Some(level) = level_val.as_str() else {
            return Err("'log-level' must be a string".into());
        };
        let lowered = level.trim().to_ascii_lowercase();
        if !matches!(
            lowered.as_str(),
            "silent" | "error" | "warning" | "info" | "debug"
        ) {
            return Err(format!("unsupported log-level '{level}'"));
        }
        map.insert("log-level".into(), Value::String(lowered));
    }

    if let Some(ipv6_val) = map.get("ipv6")
        && !ipv6_val.is_null()
        && !ipv6_val.is_boolean()
    {
        return Err("'ipv6' must be a boolean".into());
    }

    let mut tun_enabled = false;
    if let Some(tun) = map.get("tun")
        && !tun.is_null()
    {
        validate_tun_section(tun)?;
        tun_enabled = tun
            .as_object()
            .and_then(|t| t.get("enable"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
    }

    if let Some(dns) = map.get("dns")
        && !dns.is_null()
    {
        validate_dns_section(dns)?;
        if let Some(mp) = mixed_port
            && let Some(listen) = dns
                .as_object()
                .and_then(|d| d.get("listen"))
                .and_then(Value::as_str)
            && let Ok(addr) = listen.trim().parse::<std::net::SocketAddr>()
            && addr.port() == mp
        {
            return Err(format!("dns.listen port {mp} conflicts with mixed-port"));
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
            validate_proxy_entry(proxy, idx)?;
        }
    }

    if let Some(groups_val) = map.get("proxy-groups")
        && !groups_val.is_null()
    {
        let Some(groups) = groups_val.as_array() else {
            return Err("proxy-groups must be an array".into());
        };
        for (idx, group) in groups.iter().enumerate() {
            let Some(group_map) = group.as_object() else {
                return Err(format!("proxy-groups[{idx}] must be a mapping"));
            };
            if let Some(url_val) = group_map.get("url")
                && !is_empty_yaml_value(url_val)
            {
                let Some(url_str) = url_val.as_str() else {
                    return Err(format!("proxy-groups[{idx}].url must be a string"));
                };
                validate_delay_probe_url(url_str)
                    .map_err(|e| format!("proxy-groups[{idx}].url: {e}"))?;
            }
        }
    }

    if let Some(rules_val) = map.get("rules")
        && !rules_val.is_null()
    {
        validate_string_array(rules_val, "rules")?;
    }

    if let Some(sub_rules) = map.get("sub-rules")
        && !sub_rules.is_null()
    {
        let Some(sr_map) = sub_rules.as_object() else {
            return Err("sub-rules must be a mapping".into());
        };
        for (k, v) in sr_map {
            if !v.is_null() {
                validate_string_array(v, &format!("sub-rules.{k}"))?;
            }
        }
    }

    let mut provider_paths = Vec::new();
    for section_key in ["proxy-providers", "rule-providers"] {
        if let Some(providers_val) = map.get(section_key)
            && !providers_val.is_null()
        {
            let (normalized, mut paths) = validate_providers_section(providers_val, section_key)?;
            provider_paths.append(&mut paths);
            map.insert(section_key.into(), Value::Object(normalized));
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

    let ordered: BTreeMap<String, Value> = map.into_iter().collect();
    let canonical_yaml = serde_saphyr::to_string(&ordered)
        .map_err(|e| format!("failed to serialize canonical YAML: {e}"))?;

    Ok(VerifiedPrivilegedConfig {
        canonical_yaml,
        mixed_port,
        tun_enabled,
        provider_paths,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn kcptun_psk_key_and_legacy_ws_path_are_permitted_while_paths_and_pem_misuse_are_rejected() {
        let valid = [
            json!({
                "name": "ss-kcp-obj",
                "type": "ss",
                "plugin": "kcptun",
                "plugin-opts": { "key": "my-secret-psk-123", "mode": "fast" }
            }),
            json!({
                "name": "ss-kcp-str",
                "type": "ss",
                "plugin": "kcptun",
                "plugin-opts": "key=it's a secrect;mode=fast"
            }),
            json!({
                "name": "legacy-ws",
                "type": "vmess",
                "server": "example.com",
                "port": 443,
                "network": "ws",
                "ws-path": "/ray?ed=2048"
            }),
            json!({
                "name": "legacy-ws-underscore",
                "type": "vless",
                "server": "example.com",
                "port": 443,
                "ws_path": "/v2/ws"
            }),
        ];
        for (idx, p) in valid.iter().enumerate() {
            assert!(
                validate_proxy_entry(p, idx).is_ok(),
                "legitimate proxy {idx} rejected: {p}"
            );
        }

        let rejected = [
            json!({
                "name": "ss-kcp-path",
                "type": "ss",
                "plugin": "kcptun",
                "plugin-opts": { "key": "/etc/passwd" }
            }),
            json!({
                "name": "ss-kcp-traversal",
                "type": "ss",
                "plugin": "kcptun",
                "plugin-opts": { "key": "../secret.key" }
            }),
            json!({
                "name": "ss-kcp-pem-misuse",
                "type": "ss",
                "plugin": "kcptun",
                "plugin-opts": { "key": "-----BEGIN PRIVATE KEY-----\nabc" }
            }),
            json!({
                "name": "ss-kcp-str-path",
                "type": "ss",
                "plugin": "kcptun",
                "plugin-opts": "key=/var/root/secret"
            }),
            json!({
                "name": "ss-other-plugin-key",
                "type": "ss",
                "plugin": "v2ray-plugin",
                "plugin-opts": { "key": "not-a-pem-psk" }
            }),
            json!({
                "name": "ws-path-crlf",
                "type": "vmess",
                "ws-path": "/ws\r\nX-Injected: 1"
            }),
            json!({
                "name": "ca-path-still-blocked",
                "type": "trojan",
                "ca-path": "/etc/ssl/cert.pem"
            }),
        ];
        for (idx, p) in rejected.iter().enumerate() {
            assert!(
                validate_proxy_entry(p, idx).is_err(),
                "unsafe proxy {idx} must be rejected: {p}"
            );
        }
    }

    #[test]
    fn privileged_config_rejects_dns_listen_port_matching_mixed_port() {
        let yaml = r#"
mixed-port: 7890
dns:
  enable: true
  listen: 127.0.0.1:7890
  nameserver:
    - https://223.5.5.5/dns-query
"#;
        let err = verify_and_canonicalize_privileged_config(yaml)
            .expect_err("dns.listen port colliding with mixed-port must fail");
        assert!(err.contains("conflicts with mixed-port"), "err={err}");
    }

    #[test]
    fn privileged_dns_allows_boolean_use_system_hosts_and_rejects_non_boolean() {
        let valid_yaml = r#"
mixed-port: 17890
dns:
  enable: true
  use-hosts: true
  use-system-hosts: true
  nameserver:
    - https://223.5.5.5/dns-query
"#;
        let verified = verify_and_canonicalize_privileged_config(valid_yaml)
            .expect("boolean dns.use-system-hosts must pass");
        assert!(verified.canonical_yaml.contains("use-system-hosts: true"));

        let invalid_yaml = r#"
mixed-port: 17890
dns:
  enable: true
  use-system-hosts: "yes"
  nameserver:
    - https://223.5.5.5/dns-query
"#;
        let err = verify_and_canonicalize_privileged_config(invalid_yaml)
            .expect_err("non-boolean dns.use-system-hosts must be rejected");
        assert!(
            err.contains("dns.use-system-hosts must be a boolean"),
            "err={err}"
        );
    }
}
