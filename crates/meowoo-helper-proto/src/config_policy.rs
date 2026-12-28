//! Shared privileged and user-mode configuration validation, SSRF guards, and canonical YAML
//! serialization.
//!
//! Security boundary:
//! - Rejects duplicate YAML mapping keys and excessive nesting during deserialization to prevent
//!   parser differentials between Meowoo and `meow-rs`.
//! - Re-serializes every validated configuration into canonical sorted YAML so downstream cores
//!   only ever execute the exact structure that passed policy checks.

use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt::{self, Write as _};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Component, Path};

use serde::de::{
    self, Deserialize, DeserializeSeed as _, Deserializer, MapAccess, SeqAccess, Visitor,
};
use serde_json::{Map, Number, Value};
use serde_saphyr::granit_parser::{Event, Marker, Parser, ScalarStyle, StrInput};
use url::{Host, Url};

use crate::{
    ALLOWED_LAN_SOURCES, SAFE_SUBSCRIPTION_DNS_KEYS, dns_listen_addr, is_loopback_bind,
    validate_hosts_section,
};

const MAX_VALUE_DEPTH: usize = 32;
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
pub const ALLOWED_PRIVILEGED_DNS_KEYS: &[&str] = &{
    let mut keys = [""; SAFE_SUBSCRIPTION_DNS_KEYS.len() + 2];
    let (head, shared) = keys.split_at_mut(3);
    head.copy_from_slice(&[SAFE_SUBSCRIPTION_DNS_KEYS[0], "ipv6", "listen"]);
    shared.copy_from_slice(SAFE_SUBSCRIPTION_DNS_KEYS.split_at(1).1);
    keys
};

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
    simple_yaml(raw_yaml, serde_saphyr::Budget::default()).unwrap_or_else(|| full_yaml(raw_yaml))
}

fn full_yaml(raw_yaml: &str) -> Result<Value, String> {
    let options = serde_saphyr::options! {
        duplicate_keys: serde_saphyr::DuplicateKeyPolicy::Error,
        with_snippet: false,
    };
    let wrapped: StrictValue =
        serde_saphyr::from_str_with_options(raw_yaml, options).map_err(|e| match e.location() {
            Some(loc) => yaml_error(loc.line(), loc.column()),
            None => "YAML parse error".to_owned(),
        })?;
    Ok(wrapped.0)
}

fn yaml_error(line: impl fmt::Display, column: impl fmt::Display) -> String {
    format!("YAML parse error at line {line}, column {column}")
}

// Use serde-saphyr's own scanner for a single untagged, anchor-free document.
// None always discards the partial result and delegates semantics and diagnostics.
fn simple_yaml(input: &str, budget: serde_saphyr::Budget) -> Option<Result<Value, String>> {
    // Avoid a retry for late node properties. The event checks remain authoritative.
    let property = |(i, _): (usize, &str)| {
        i == 0 || input[..i].ends_with([' ', '\t', '\r', '\n', '[', '{', ','])
    };
    if budget.max_documents == 0
        || input.match_indices('!').any(property)
        || input.match_indices('&').any(property)
    {
        return None;
    }
    let options = serde_saphyr::granit_parser::options! {
        simple_key_max_lookahead: budget.simple_key_max_lookahead,
        flow_nesting_limit: budget.flow_nesting_limit,
        emit_comments: false,
    };
    let depth = MAX_VALUE_DEPTH.min(budget.max_depth.checked_sub(1)?);
    let mut doc = YamlDocument {
        parser: Parser::new_from_str_with_options(input, options).take(budget.max_events),
        budget,
        duplicate: None,
    };
    if !matches!(doc.parser.next()?, Ok((Event::StreamStart, _)))
        || !matches!(doc.parser.next()?, Ok((Event::DocumentStart(..), _)))
    {
        return None;
    }
    let (root, _) = doc.parser.next()?.ok()?;
    let value = doc.value(root, depth);
    if let Some(pos) = doc.duplicate {
        return Some(Err(yaml_error(pos.line(), pos.col() + 1)));
    }
    let value = value?;
    (matches!(doc.parser.next()?, Ok((Event::DocumentEnd, _)))
        && matches!(doc.parser.next()?, Ok((Event::StreamEnd, _))))
    .then_some(Ok(value))
}

struct YamlDocument<'a> {
    parser: std::iter::Take<Parser<'a, StrInput<'a>>>,
    budget: serde_saphyr::Budget,
    duplicate: Option<Marker>,
}

impl YamlDocument<'_> {
    fn charge(&mut self, bytes: usize) -> Option<()> {
        let budget = &mut self.budget;
        budget.max_nodes = budget.max_nodes.checked_sub(1)?;
        budget.max_total_scalar_bytes = budget.max_total_scalar_bytes.checked_sub(bytes)?;
        Some(())
    }

    fn value(&mut self, event: Event<'_>, depth: usize) -> Option<Value> {
        self.charge(event.scalar().map_or(0, |(s, _)| s.len()))?;
        match event {
            Event::Scalar(text, ScalarStyle::Plain, 0, None) => plain_scalar(text),
            Event::Scalar(text, _, 0, None) => Some(Value::String(text.into_owned())),
            Event::MappingStart(_, 0, None) => {
                let mut map = Map::new();
                while let Some(Ok((event, span))) = self.parser.next() {
                    let Event::Scalar(key, style, 0, None) = event else {
                        return matches!(event, Event::MappingEnd).then_some(Value::Object(map));
                    };
                    if style == ScalarStyle::Plain && !simple_key(&key) {
                        return None;
                    }
                    self.charge(key.len())?;
                    if map.contains_key(key.as_ref()) {
                        self.duplicate = Some(span.start);
                        return None;
                    }
                    let Some(Ok((event, _))) = self.parser.next() else {
                        return None;
                    };
                    let value = self.value(event, depth.checked_sub(1)?)?;
                    map.insert(key.into_owned(), value);
                }
                None
            }
            Event::SequenceStart(_, 0, None) => {
                let mut items = Vec::new();
                while let Some(Ok((event, _))) = self.parser.next() {
                    if matches!(event, Event::SequenceEnd) {
                        return Some(Value::Array(items));
                    }
                    items.push(self.value(event, depth.checked_sub(1)?)?);
                }
                None
            }
            _ => None,
        }
    }
}

fn plain_scalar(text: Cow<'_, str>) -> Option<Value> {
    match text.as_bytes() {
        b"" | b"~" => Some(Value::Null),
        b"0" => Some(0.into()),
        [b'1'..=b'9', ..] if let Ok(n) = text.parse::<u64>() => Some(n.into()),
        [b'0'..=b'9' | b'+' | b'-' | b'.', ..] if possible_number(&text) => None,
        _ if text.trim().len() != text.len() => None,
        _ => Some(implicit_word(&text).unwrap_or_else(|| Value::String(text.into_owned()))),
    }
}

// Includes radix prefixes, separators, exponents and signed .inf/.nan.
fn possible_number(token: &str) -> bool {
    let mut dot = false;
    token.bytes().all(|b| match b {
        b'.' => !std::mem::replace(&mut dot, true),
        _ => b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'_'),
    })
}

// Integer spellings can collide across radices. Merge and null keys are special too.
fn simple_key(text: &str) -> bool {
    text.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        && !text.eq_ignore_ascii_case("null")
}

fn implicit_word(text: &str) -> Option<Value> {
    if text.len() > 5 {
        return None;
    }
    let is = |s: &str| text.eq_ignore_ascii_case(s);
    if is("null") {
        return Some(Value::Null);
    }
    if is("true") || is("y") || is("yes") || is("on") {
        return Some(Value::Bool(true));
    }
    (is("false") || is("n") || is("no") || is("off")).then_some(Value::Bool(false))
}

// Write block collections and short identifiers from the validated tree only.
// Delegate quoting, floats and documents needing block scalars to serde-saphyr.
fn block_yaml(value: &Value, out: &mut String, indent: usize) -> Option<()> {
    let wrap = serde_saphyr::SerializerOptions::default().folded_wrap_chars;
    let pad = |out: &mut String| {
        if out.ends_with('\n') {
            out.extend(std::iter::repeat_n(' ', indent));
        }
    };
    match value {
        Value::Object(map) if !map.is_empty() => {
            for (key, child) in map {
                if key.len() > wrap || !plain_identifier(key, true) {
                    return None;
                }
                pad(out);
                out.push_str(key);
                out.push(':');
                let nested = match child {
                    Value::Object(m) if !m.is_empty() => Some(indent + 2),
                    Value::Array(a) if !a.is_empty() => Some(indent),
                    _ => None,
                };
                out.push(if nested.is_some() { '\n' } else { ' ' });
                block_yaml(child, out, nested.unwrap_or(indent))?;
            }
        }
        Value::Array(seq) if !seq.is_empty() => {
            for child in seq {
                pad(out);
                out.push_str("- ");
                block_yaml(child, out, indent + 2)?;
            }
        }
        Value::String(text) if text.len() > wrap || text.contains('\n') => return None,
        Value::String(text) if plain_identifier(text, false) => {
            out.push_str(text);
            out.push('\n');
        }
        Value::Number(n) if n.is_i64() || n.is_u64() => writeln!(out, "{n}").ok()?,
        Value::Bool(flag) => out.push_str(if *flag { "true\n" } else { "false\n" }),
        Value::Null => out.push_str("null\n"),
        _ => serde_saphyr::to_fmt_writer(out, value).ok()?,
    }
    Some(())
}

// A block value may contain commas and interior colons. Keys stay conservative.
fn plain_identifier(text: &str, key: bool) -> bool {
    (simple_key(text) || text.starts_with('/'))
        && !text.ends_with(':')
        && text.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(b, b'-' | b'_' | b'.' | b'/')
                || (!key && matches!(b, b':' | b','))
        })
        && implicit_word(text).is_none()
        && !text.eq_ignore_ascii_case("inf")
        && !text.eq_ignore_ascii_case("nan")
}

/// Parses one JSON API object with the same duplicate-key and depth checks as YAML.
///
/// # Errors
/// Rejects non-objects, duplicate keys, excessive nesting, and trailing data.
pub fn parse_json_object_no_dups(body: &[u8]) -> Result<Map<String, Value>, serde_json::Error> {
    match serde_json::from_slice::<StrictValue>(body)? {
        StrictValue(Value::Object(mut map)) => {
            map.sort_keys();
            Ok(map)
        }
        _ => Err(de::Error::custom("expected a JSON object")),
    }
}

struct StrictValue(Value);

impl<'de> Deserialize<'de> for StrictValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Depth(0).deserialize(deserializer).map(Self)
    }
}

#[derive(Clone, Copy)]
struct Depth(usize);

impl<'de> de::DeserializeSeed<'de> for Depth {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        if self.0 > MAX_VALUE_DEPTH {
            return Err(de::Error::custom(format!(
                "nesting depth exceeds limit of {MAX_VALUE_DEPTH}"
            )));
        }
        deserializer.deserialize_any(Self(self.0 + 1))
    }
}

impl<'de> Visitor<'de> for Depth {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a value without duplicate mapping keys")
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

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        self.deserialize(deserializer)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut items = Vec::new();
        while let Some(elem) = seq.next_element_seed(self)? {
            items.push(elem);
        }
        Ok(Value::Array(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Self::Value, A::Error> {
        let mut map = Map::new();
        while let Some(key) = access.next_key::<String>()? {
            let serde_json::map::Entry::Vacant(slot) = map.entry(key) else {
                return Err(de::Error::custom("duplicate mapping key"));
            };
            slot.insert(access.next_value_seed(self)?);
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
    use UrlPolicyError::{Forbidden, InvalidSyntax};
    let trimmed = raw.trim();
    if trimmed.is_empty() || crate::has_control_or_space(trimmed) {
        return Err(InvalidSyntax(
            "URL must be non-empty and free of control or whitespace characters".into(),
        ));
    }

    let parsed =
        Url::parse(trimmed).map_err(|_| InvalidSyntax("invalid URL syntax".to_string()))?;
    let scheme = parsed.scheme();
    if scheme != "https" && !(allow_http && scheme == "http") {
        let allowed = if allow_http {
            "http:// or https://"
        } else {
            "https://"
        };
        return Err(Forbidden(format!(
            "URL scheme '{scheme}' is forbidden; only {allowed} is permitted"
        )));
    }

    if parsed.port() == Some(0) {
        return Err(Forbidden("URL port 0 is forbidden".into()));
    }

    let ip = match parsed.host() {
        Some(Host::Ipv4(ip)) => IpAddr::V4(ip),
        Some(Host::Ipv6(ip)) => IpAddr::V6(ip),
        Some(Host::Domain(domain)) => {
            let normalized = domain.trim_end_matches('.');
            let Ok(ip) = normalized.parse() else {
                return validate_public_domain(normalized);
            };
            ip
        }
        None => return Err(InvalidSyntax("URL must specify a host".into())),
    };
    let forbidden = match ip {
        IpAddr::V4(v4) => is_forbidden_ipv4(v4),
        IpAddr::V6(v6) => is_forbidden_ipv6(v6),
    };
    if forbidden {
        return Err(Forbidden(format!(
            "URL target IP '{ip}' is forbidden by SSRF policy"
        )));
    }
    Ok(())
}

fn validate_public_domain(normalized: &str) -> Result<(), UrlPolicyError> {
    if normalized.is_empty() {
        return Err(UrlPolicyError::InvalidSyntax(
            "URL domain must not be empty".into(),
        ));
    }
    if !normalized.contains('.')
        || normalized == "metadata.goog"
        || [".localhost", ".local", ".internal", ".home.arpa"]
            .iter()
            .any(|suffix| normalized.ends_with(suffix))
    {
        return Err(UrlPolicyError::Forbidden(format!(
            "URL target host '{normalized}' is forbidden by SSRF policy"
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
    let bytes = ip.octets();
    let embedded = match segs {
        // NAT64 well-known prefix and 6to4, respectively.
        [0x64, 0xff9b, 0, 0, 0, 0, _, _] => {
            Some(Ipv4Addr::new(bytes[12], bytes[13], bytes[14], bytes[15]))
        }
        [0x2002, ..] => Some(Ipv4Addr::new(bytes[2], bytes[3], bytes[4], bytes[5])),
        _ => ip.to_ipv4(),
    };
    embedded.is_some_and(is_forbidden_ipv4)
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
        || name.contains(['/', '\\'])
        || name.contains("..")
        || name.chars().any(char::is_control)
    {
        return Err(format!(
            "{section} provider name '{name}' contains forbidden path characters"
        ));
    }
    if reserved_filename(name) {
        return Err(format!(
            "{section} provider name '{name}' collides with a reserved helper home file"
        ));
    }
    Ok(())
}

fn reserved_filename(name: &str) -> bool {
    RESERVED_HOME_FILENAMES
        .iter()
        .any(|file| name.eq_ignore_ascii_case(file))
}

/// Validates and normalizes a provider `path`, strictly restricting it to
/// `providers/<safe-relative-path>` so files directly inside `<root>/home/` can never be
/// overwritten.
///
/// # Errors
/// Returns a diagnostic string when `raw` escapes `providers/`, is absolute, contains `..`, or
/// targets hidden/reserved segments.
pub fn validate_provider_path(raw: &str, section: &str, name: &str) -> Result<String, String> {
    Ok(provider_path_change(raw, section, name, false)?.unwrap_or_else(|| raw.to_owned()))
}

fn provider_path_change(
    raw: &str,
    section: &str,
    name: &str,
    legacy: bool,
) -> Result<Option<String>, String> {
    let trimmed = raw.trim();
    let invalid = |reason: &str| format!("{section}.{name}.path '{raw}' {reason}");
    if trimmed.is_empty()
        || trimmed.starts_with(['/', '~'])
        || trimmed.contains('\\')
        || trimmed.chars().any(char::is_control)
    {
        return Err(invalid("must be a safe relative path under providers/"));
    }
    if let Some(tail) = raw.strip_prefix("providers/")
        && trimmed == raw
        && tail
            .split('/')
            .all(|part| !part.is_empty() && !part.starts_with('.'))
    {
        return Ok(None);
    }

    let mut path = String::new();
    for part in Path::new(trimmed).components() {
        let segment = match part {
            Component::CurDir => continue,
            Component::Normal(s) => s.to_str().ok_or_else(|| invalid("must be valid UTF-8"))?,
            _ => return Err(invalid("escapes helper providers/ directory")),
        };
        if segment.starts_with('.') {
            return Err(invalid("contains forbidden hidden or empty segment"));
        }
        if !path.is_empty() {
            path.push('/');
        }
        path.push_str(segment);
    }
    if legacy {
        if path != "providers" && !path.starts_with("providers/") && !reserved_filename(&path) {
            path.insert_str(0, "providers/");
        }
        // Import historically trimmed the joined path on a second, strict pass.
        path.truncate(path.trim_end().trim_end_matches('/').len());
    }
    if !path.starts_with("providers/") {
        return Err(invalid(
            "must reside strictly under providers/<relative-path>",
        ));
    }
    Ok(Some(path))
}

fn string_field(value: &Value, field: impl fmt::Display) -> Result<&str, String> {
    value
        .as_str()
        .ok_or_else(|| format!("{field} must be a string"))
}

fn is_empty_yaml_value(val: &Value) -> bool {
    match val {
        Value::Null => true,
        Value::String(s) => s.trim().is_empty(),
        Value::Array(a) => a.is_empty(),
        _ => false,
    }
}

fn canonical_choice<'a>(value: &str, allowed: &[&'a str]) -> Option<&'a str> {
    let trimmed = value.trim();
    allowed
        .iter()
        .copied()
        .find(|s| trimmed.eq_ignore_ascii_case(s))
}

/// Field aliases use case-insensitive ASCII and treat underscores as hyphens.
#[must_use]
pub fn normalize_key(key: &str) -> Cow<'_, str> {
    let key = key.trim();
    if key.bytes().all(|b| b != b'_' && !b.is_ascii_uppercase()) {
        return Cow::Borrowed(key);
    }
    let mut normalized = key.replace('_', "-");
    normalized.make_ascii_lowercase();
    Cow::Owned(normalized)
}

fn is_file_path_key(key: &str) -> bool {
    key != "ws-path" && (key == "file" || key.ends_with("-file") || key.ends_with("-path"))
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
    let key = raw.trim();
    let data = key.strip_suffix('=').unwrap_or(key);
    data.len() == 43
        && data
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'-' | b'_'))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ProxyScope {
    Normal,
    WireGuard,
    KcptunOptions,
}

fn check_proxy_string(
    key: &str,
    value: &str,
    context: fmt::Arguments<'_>,
    scope: ProxyScope,
) -> Result<(), String> {
    let val = value.trim();
    if val.is_empty() {
        return Ok(());
    }
    if key == "plugin" && !BUILTIN_SS_PLUGINS.contains(&val) {
        return Err(format!(
            "external proxy plugin '{value}' in {context} is forbidden under privileged helper"
        ));
    }
    if is_file_path_key(key) {
        return Err(format!(
            "{context} file paths are forbidden under privileged helper"
        ));
    }
    if scope == ProxyScope::WireGuard && key == "private-key" {
        return is_valid_wireguard_base64_key(val)
            .then_some(())
            .ok_or_else(|| {
                format!("{context} must be a valid base64 WireGuard key, not a file path")
            });
    }
    let psk = scope == ProxyScope::KcptunOptions && key == "key";
    if !psk && is_pem_only_key(key) {
        if val.contains('\0') || !val.starts_with("-----BEGIN ") {
            return Err(format!(
                "{context} file paths are forbidden under privileged helper; only inline PEM is permitted"
            ));
        }
        return Ok(());
    }
    if (psk || key == "ws-path" || is_fingerprint_key(key))
        && (val.contains('\\')
            || val.contains("..")
            || val.chars().any(char::is_control)
            || (key != "ws-path" && val.contains(['/', '~']))
            || (psk && val.starts_with("-----BEGIN ")))
    {
        let forbidden = if psk {
            "path, PEM, or control"
        } else {
            "path or control"
        };
        return Err(format!(
            "{context} contains forbidden {forbidden} characters"
        ));
    }
    Ok(())
}

fn check_proxy_field(
    key: &str,
    value: &Value,
    field: fmt::Arguments<'_>,
    scope: ProxyScope,
) -> Result<(), String> {
    if is_empty_yaml_value(value) {
        return Ok(());
    }
    check_proxy_string(key, string_field(value, field)?, field, scope)
}

fn validate_plugin_opts_string(
    raw: &str,
    context: fmt::Arguments<'_>,
    scope: ProxyScope,
) -> Result<(), String> {
    for (k, v) in raw.split(';').filter_map(|part| part.split_once('=')) {
        let key = normalize_key(k);
        let field = format_args!("{context}.{}", k.trim());
        if key == "allow-external-plugin" && !v.trim().eq_ignore_ascii_case("false") {
            return Err(format!(
                "{field} must be false or omitted under privileged helper"
            ));
        }
        check_proxy_string(&key, v.trim(), field, scope)?;
    }
    Ok(())
}

fn validate_proxy_value(
    val: &Value,
    context: fmt::Arguments<'_>,
    scope: ProxyScope,
    depth: usize,
) -> Result<(), String> {
    if depth > MAX_PROXY_DEPTH {
        return Err(format!("{context} exceeds maximum nesting depth"));
    }
    let child = |item: &Value, field: fmt::Arguments<'_>| {
        if depth == MAX_PROXY_DEPTH || item.is_array() || item.is_object() {
            validate_proxy_value(item, field, ProxyScope::Normal, depth + 1)?;
        }
        Ok(())
    };
    let map = match val {
        Value::Object(map) => map,
        Value::Array(items) => {
            return items
                .iter()
                .enumerate()
                .try_for_each(|(i, item)| child(item, format_args!("{context}[{i}]")));
        }
        _ => return Ok(()),
    };
    for (raw_key, v) in map {
        let normalized = normalize_key(raw_key);
        let key = normalized.as_ref();
        let field = format_args!("{context}.{raw_key}");
        match key {
            "allow-external-plugin" if !matches!(v, Value::Null | Value::Bool(false)) => {
                return Err(format!(
                    "{field} must be false or omitted under privileged helper"
                ));
            }
            "allow-external-plugin" => {}
            "plugin-opts" => {
                let options = match map.get("plugin").and_then(Value::as_str).map(str::trim) {
                    Some("kcptun") => ProxyScope::KcptunOptions,
                    _ => ProxyScope::Normal,
                };
                match v {
                    Value::Null => {}
                    Value::Object(_) => validate_proxy_value(v, field, options, depth + 1)?,
                    Value::String(raw) => validate_plugin_opts_string(raw, field, options)?,
                    _ => return Err(format!("{field} must be a mapping or string")),
                }
            }
            "plugin" | "ws-path" => check_proxy_field(key, v, field, scope)?,
            _ if is_file_path_key(key) || is_pem_only_key(key) || is_fingerprint_key(key) => {
                check_proxy_field(key, v, field, scope)?;
            }
            _ => child(v, field)?,
        }
    }
    Ok(())
}

/// Checks a single proxy including nested options and plugin strings.
///
/// # Errors
/// Returns the invalid field or nesting limit violation.
pub fn validate_proxy_entry(proxy: &Value, proxy_idx: usize) -> Result<(), String> {
    let context = format_args!("proxies[{proxy_idx}]");
    let Some(obj) = proxy.as_object() else {
        return Err(format!("{context} must be a mapping"));
    };
    let scope = match obj.get("type").and_then(Value::as_str) {
        Some(t) if t.trim().eq_ignore_ascii_case("wireguard") => ProxyScope::WireGuard,
        _ => ProxyScope::Normal,
    };
    validate_proxy_value(proxy, context, scope, 0)
}

/// Filters a `proxies` YAML array, keeping only entries that pass [`validate_proxy_entry`].
#[must_use]
pub fn sanitize_proxies_array(proxies: &Value) -> Vec<Value> {
    proxies
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .filter_map(|(idx, entry)| validate_proxy_entry(entry, idx).ok().map(|_| entry.clone()))
        .collect()
}

fn validate_probe(
    mapping: &Value,
    context: fmt::Arguments<'_>,
    last_probe: &mut String,
) -> Result<(), String> {
    let map = mapping
        .as_object()
        .ok_or_else(|| format!("{context} must be a mapping"))?;
    let mut probe = None;
    for (key, value) in map {
        if key.trim().eq_ignore_ascii_case("url") && probe.replace(value).is_some() {
            return Err(format!("{context}.{key} duplicates 'url'"));
        }
    }
    if let Some(url) = probe.filter(|url| !is_empty_yaml_value(url)) {
        let raw = string_field(url, format_args!("{context}.url"))?;
        if raw != last_probe {
            validate_delay_probe_url(raw).map_err(|e| format!("{context}.url: {e}"))?;
            // Keep just one short, already validated probe URL for this section.
            if raw.len() <= 256 {
                raw.clone_into(last_probe);
            }
        }
    }
    Ok(())
}

fn collect_provider_path(entry: &Value, paths: &mut Vec<String>) {
    if let Some(Value::String(path)) = entry.get("path") {
        paths.push(path.clone());
    }
}

struct ProviderPolicy<'a> {
    section: &'a str,
    subscription: bool,
    last_probe: String,
}

impl<'a> ProviderPolicy<'a> {
    fn strict(section: &'a str) -> Self {
        Self {
            section,
            subscription: false,
            last_probe: String::new(),
        }
    }

    fn normalize(&mut self, name: &str, entry: Cow<'_, Value>) -> Result<Value, String> {
        let section = self.section;
        validate_provider_name(name, section)?;
        let context = format_args!("{section}.{name}");
        let map = entry
            .as_object()
            .ok_or_else(|| format!("{context} must be a mapping"))?;
        let mut kind = None;
        let mut changed_type = None;
        let mut path = None;
        let mut has_url = false;
        let mut aliases: Vec<(String, String)> = Vec::new();
        for (raw, v) in map {
            let key = normalize_key(raw);
            let field = format_args!("{context}.{raw}");
            if key != *raw
                && matches!(
                    key.as_ref(),
                    "type" | "url" | "path" | "allow-external-plugin" | "health-check" | "override"
                )
            {
                if map.contains_key(&*key) || aliases.iter().any(|(_, canonical)| canonical == &key)
                {
                    return Err(format!("{field} duplicates '{key}'"));
                }
                aliases.push((raw.clone(), key.to_string()));
            }
            let string = || string_field(v, field);
            match key.as_ref() {
                "plugin" | "plugin-opts" => {
                    return Err(format!("{field} is forbidden under privileged helper"));
                }
                _ if v.is_null() => continue,
                "type" => {
                    let s = string()?;
                    kind = canonical_choice(s, &["http", "file", "inline"]);
                    changed_type = kind.filter(|k| *k != s);
                    if kind.is_none() {
                        return Err(format!(
                            "{field} '{s}' is not permitted under privileged helper"
                        ));
                    }
                }
                "url" => {
                    validate_provider_url(string()?).map_err(|e| format!("{field}: {e}"))?;
                    has_url = true;
                }
                "path" => path = Some((string()?, raw == "path")),
                "allow-external-plugin" if v.as_bool() != Some(false) => {
                    return Err(format!(
                        "{field} must be false or omitted under privileged helper"
                    ));
                }
                "health-check" => validate_probe(v, field, &mut self.last_probe)?,
                "override" => {
                    if !v.is_object() {
                        return Err(format!("{field} must be a mapping"));
                    }
                    validate_proxy_value(v, field, ProxyScope::Normal, 0)?;
                }
                k if is_file_path_key(k) || is_pem_only_key(k) => {
                    check_proxy_field(k, v, field, ProxyScope::Normal)?;
                }
                _ => {}
            }
        }
        let missing = |kind: &str, field: &str| {
            format!("{context}.{field} is required for {kind} provider under privileged helper")
        };
        if kind == Some("http") && !has_url {
            return Err(missing("http", "url"));
        }
        let changed_path = match path {
            Some((raw, canonical_key)) => {
                let file = kind == Some("file");
                let migrate_cache =
                    self.subscription && !file && (canonical_key || kind == Some("http"));
                let change = provider_path_change(raw, section, name, migrate_cache)?;
                if self.subscription
                    && let Some(path) = &change
                    && path.ends_with(char::is_whitespace)
                {
                    // A second pass must not collapse the path to providers/ or retarget an alias.
                    let target = path.trim_end_matches(|c: char| c == '/' || c.is_whitespace());
                    if (kind == Some("http") && target == "providers")
                        || (file && (!canonical_key || !map.contains_key("type")))
                    {
                        return Err(format!("{context}.path is ambiguous after normalization"));
                    }
                }
                change
            }
            None if kind == Some("file") => return Err(missing("file", "path")),
            None => None,
        };
        let mut entry = entry.into_owned();
        if let Value::Object(map) = &mut entry {
            for (raw, key) in aliases {
                if let Some(value) = map.remove(&raw) {
                    map.insert(key, value);
                }
            }
        }
        if let Some(kind) = changed_type {
            entry["type"] = kind.into();
        }
        if let Some(path) = changed_path {
            entry["path"] = Value::String(path);
        }
        Ok(entry)
    }

    fn normalize_in_place(&mut self, name: &str, entry: &mut Value) -> Result<(), String> {
        *entry = self.normalize(name, Cow::Owned(entry.take()))?;
        Ok(())
    }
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
    let providers = providers
        .as_object()
        .ok_or_else(|| format!("{section_key} must be a mapping"))?;
    let mut policy = ProviderPolicy::strict(section_key);
    let mut paths = Vec::new();
    let mut map = Map::with_capacity(providers.len());
    for (name, entry) in providers {
        let copy = policy.normalize(name, Cow::Borrowed(entry))?;
        collect_provider_path(&copy, &mut paths);
        map.insert(name.clone(), copy);
    }
    Ok((map, paths))
}

/// Filters a `proxy-providers` or `rule-providers` YAML mapping for user-mode config generation,
/// dropping any entry that fails provider security validation.
#[must_use]
pub fn sanitize_providers_section(
    providers: &Value,
    section_key: &str,
) -> Option<Map<String, Value>> {
    let map = providers.as_object()?;
    let mut policy = ProviderPolicy::strict(section_key);
    let mut clean = Map::new();
    for (name, entry) in map {
        if let Ok(valid_entry) = policy.normalize(name, Cow::Borrowed(entry)) {
            clean.insert(name.clone(), valid_entry);
        }
    }
    (!clean.is_empty()).then_some(clean)
}

/// Normalize only subscription cache paths. Explicit file providers and helper requests
/// must already be scoped. Return rejected names to prune dangling group and rule references.
#[must_use]
pub fn sanitize_subscription_providers(
    sub: &mut Map<String, Value>,
    section: &str,
) -> HashSet<String> {
    let mut removed = HashSet::new();
    if let Some(Value::Object(entries)) = sub.get_mut(section) {
        let mut policy = ProviderPolicy {
            subscription: true,
            ..ProviderPolicy::strict(section)
        };
        let rule_sets = section == "rule-providers";
        entries.retain(|name, entry| {
            let valid = policy.normalize_in_place(name, entry).is_ok();
            if !valid {
                let key = if rule_sets { name.trim() } else { name };
                removed.insert(key.to_owned());
            }
            valid
        });
        if !entries.is_empty() {
            removed.retain(|key| !entries.contains_key(key));
            return removed;
        }
    }
    sub.remove(section);
    removed
}

/// Validates the `tun` section against [`ALLOWED_PRIVILEGED_TUN_KEYS`] and strict field types.
///
/// # Errors
/// Returns a diagnostic string when `tun` contains unlisted keys or invalid value types.
pub fn validate_tun_section(tun: &Value) -> Result<(), String> {
    validate_network_section(tun, "tun", ALLOWED_PRIVILEGED_TUN_KEYS, None)
}

/// Validates the DNS allowlist, field types and loopback listener.
///
/// # Errors
/// Returns a diagnostic for unsupported fields, invalid types or unsafe listeners.
pub fn validate_dns_section(dns: &Value) -> Result<(), String> {
    validate_network_section(dns, "dns", ALLOWED_PRIVILEGED_DNS_KEYS, None)
}

/// DNS values that can contain one upstream or a list of upstreams.
#[must_use]
pub fn is_nameserver_key(key: &str) -> bool {
    matches!(
        key,
        "default-nameserver"
            | "nameserver"
            | "fallback"
            | "proxy-server-nameserver"
            | "direct-nameserver"
    )
}

fn validate_network_section(
    value: &Value,
    section: &str,
    allowed: &[&str],
    mixed_port: Option<u16>,
) -> Result<(), String> {
    let map = value
        .as_object()
        .ok_or_else(|| format!("{section} section must be a mapping"))?;
    for (k, v) in map {
        if !allowed.contains(&k.as_str()) {
            return Err(format!(
                "{section}.{k} is not permitted under privileged helper"
            ));
        }
        if v.is_null() {
            continue;
        }
        let string = || string_field(v, format_args!("{section}.{k}"));
        match k.as_str() {
            "stack" | "enhanced-mode" => {
                let s = string()?;
                let choices = if k == "stack" {
                    ["system", "gvisor", "mixed"]
                } else {
                    ["fake-ip", "redir-host", "normal"]
                };
                if canonical_choice(s, &choices).is_none() {
                    return Err(format!("unsupported {section}.{k} '{s}'"));
                }
            }
            "mtu" | "udp-timeout" => {
                let number = v
                    .as_u64()
                    .ok_or_else(|| format!("tun.{k} must be an unsigned integer"))?;
                if k == "mtu" && !(576..=65_535).contains(&number) {
                    return Err(format!("tun.mtu {number} out of range (576..=65535)"));
                }
            }
            "device" => {
                let dev = string()?;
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
            | "exclude-interface"
            | "fake-ip-filter" => validate_string_array(v, format_args!("{section}.{k}"))?,
            "listen" => {
                if !is_empty_yaml_value(v) {
                    let port = dns_listen_addr(string()?)?.port();
                    if Some(port) == mixed_port {
                        return Err(format!("dns.listen port {port} conflicts with mixed-port"));
                    }
                }
            }
            "fake-ip-range" | "fake-ip-range6" | "fake-ip-filter-mode" => {
                let s = string()?;
                if s.contains('\0') {
                    return Err(format!("dns.{k} must not contain NUL bytes"));
                }
            }
            key if matches!(key, "inet4-address" | "inet6-address") || is_nameserver_key(key) => {
                match v {
                    Value::String(s)
                        if !s.contains('\0') && (section == "dns" || !s.trim().is_empty()) => {}
                    Value::Array(_) => validate_string_array(v, format_args!("{section}.{k}"))?,
                    _ => return Err(format!("{section}.{k} must be a string or string array")),
                }
            }
            "fallback-filter" | "proxy-server-nameserver-policy" | "nameserver-policy" => {
                v.as_object()
                    .ok_or_else(|| format!("dns.{k} must be a mapping"))?;
            }
            _ if !v.is_boolean() => return Err(format!("{section}.{k} must be a boolean")),
            _ => {}
        }
    }
    Ok(())
}

fn validate_string_array(val: &Value, field: impl fmt::Display) -> Result<(), String> {
    let arr = val
        .as_array()
        .ok_or_else(|| format!("{field} must be an array of strings"))?;
    for item in arr {
        if !item.as_str().is_some_and(|s| !s.contains('\0')) {
            return Err(format!("{field} entries must be strings without NUL bytes"));
        }
    }
    Ok(())
}

/// Canonicalizes a mutable core option for both privileged YAML and HTTP PATCH.
///
/// # Errors
/// Rejects unknown keys and values outside the shared allowlist.
pub fn normalize_runtime_option(key: &str, value: &mut String) -> Result<(), String> {
    let allowed: &[&str] = match key {
        "mode" => &["rule", "global", "direct"],
        "log-level" => &["silent", "error", "warning", "info", "debug"],
        _ => return Err(format!("unsupported option '{key}'")),
    };
    let Some(canonical) = canonical_choice(value, allowed) else {
        return Err(format!("unsupported {key} '{value}'"));
    };
    value.clear();
    value.push_str(canonical);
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
    let Value::Object(mut map) = parse_yaml_no_duplicate_keys(config_yaml)? else {
        return Err("config must be a mapping".into());
    };
    let mixed_port = match map.get("mixed-port") {
        None | Some(Value::Null) => None,
        Some(value) => match value.as_u64() {
            None => return Err("'mixed-port' must be an unsigned integer".into()),
            Some(0) => None,
            Some(port @ 1..=1023) => {
                return Err(format!(
                    "privileged port {port} in 'mixed-port' is forbidden under helper"
                ));
            }
            Some(port) => Some(
                u16::try_from(port)
                    .map_err(|_| format!("port {port} in 'mixed-port' out of range"))?,
            ),
        },
    };
    let allow_lan = matches!(map.get("allow-lan"), Some(Value::Bool(true)));
    if allow_lan
        && !map
            .get("lan-allowed-ips")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
    {
        return Err("allow-lan requires an explicit non-empty lan-allowed-ips allowlist".into());
    }

    let mut tun_enabled = false;
    let mut provider_paths = Vec::new();
    map.sort_keys();
    for (key, value) in &mut map {
        let key = key.as_str();
        if !ALLOWED_TOP_LEVEL_KEYS.contains(&key) {
            return Err(format!(
                "top-level directive '{key}' is not permitted under privileged helper"
            ));
        }
        if value.is_null() {
            continue;
        }
        match key {
            "mixed-port" => {}
            "mode" | "log-level" => {
                let Value::String(s) = value else {
                    return Err(format!("'{key}' must be a string"));
                };
                normalize_runtime_option(key, s)?;
            }
            "ipv6" | "allow-lan" => {
                if !value.is_boolean() {
                    return Err(format!("'{key}' must be a boolean"));
                }
            }
            "lan-allowed-ips" => {
                for item in value.as_array().ok_or("lan-allowed-ips must be an array")? {
                    let cidr = item
                        .as_str()
                        .ok_or("lan-allowed-ips entries must be strings")?;
                    if !ALLOWED_LAN_SOURCES.contains(&cidr) {
                        return Err(format!(
                            "CIDR '{cidr}' is outside the helper's permitted private LAN ranges"
                        ));
                    }
                }
            }
            "bind-address" => {
                let addr = value
                    .as_str()
                    .ok_or("'bind-address' must be a string")?
                    .trim();
                if !addr.is_empty()
                    && !is_loopback_bind(addr)
                    && !(allow_lan && matches!(addr, "*" | "0.0.0.0" | "::"))
                {
                    return Err(format!(
                        "unsupported bind-address '{addr}' when allow-lan is {allow_lan}"
                    ));
                }
            }
            "tun" => {
                validate_tun_section(value)?;
                tun_enabled = value.get("enable") == Some(&Value::Bool(true));
            }
            "dns" => {
                validate_network_section(value, "dns", ALLOWED_PRIVILEGED_DNS_KEYS, mixed_port)?
            }
            "hosts" => validate_hosts_section(value)?,
            "proxies" | "proxy-groups" => {
                let entries = value
                    .as_array()
                    .ok_or_else(|| format!("{key} must be an array"))?;
                let mut last_probe = String::new();
                for (idx, entry) in entries.iter().enumerate() {
                    if key == "proxies" {
                        validate_proxy_entry(entry, idx)?;
                    } else {
                        validate_probe(entry, format_args!("{key}[{idx}]"), &mut last_probe)?;
                    }
                }
            }
            "rules" => validate_string_array(value, key)?,
            "sub-rules" => {
                for (name, rules) in value.as_object().ok_or("sub-rules must be a mapping")? {
                    if !rules.is_null() {
                        validate_string_array(rules, format_args!("sub-rules.{name}"))?;
                    }
                }
            }
            "proxy-providers" | "rule-providers" => {
                let providers = value
                    .as_object_mut()
                    .ok_or_else(|| format!("{key} must be a mapping"))?;
                let mut policy = ProviderPolicy::strict(key);
                for (name, entry) in providers {
                    policy.normalize_in_place(name, entry)?;
                    collect_provider_path(entry, &mut provider_paths);
                }
            }
            _ => return Err(format!("unsupported directive '{key}'")),
        }
    }
    let root = Value::Object(map);
    let mut canonical_yaml = String::new();
    if block_yaml(&root, &mut canonical_yaml, 0).is_none() {
        canonical_yaml.clear();
        serde_saphyr::to_fmt_writer(&mut canonical_yaml, &root)
            .map_err(|e| format!("failed to serialize canonical YAML: {e}"))?;
    }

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

    #[test]
    fn only_root_wireguard_and_direct_kcptun_options_get_key_exceptions() {
        let key = "A".repeat(43);
        for value in [key.clone(), format!("{key}=")] {
            assert!(
                validate_proxy_entry(&json!({"type":"WireGuard","private-key":value}), 0).is_ok()
            );
        }
        for proxy in [
            json!({"type":"wireguard","private-key":format!("{key}==")}),
            json!({"type":"wireguard","nested":[{"private-key":key}]}),
            json!({"type":"ss","private_key":key}),
            json!({"plugin":"kcptun","plugin-opts":{"nested":{"key":"opaque"}}}),
            json!({"plugin":"kcptun","plugin-opts":"CA_FILE=/etc/pem"}),
            json!({"plugin":"kcptun","plugin-opts":{"Allow_External_Plugin":true}}),
        ] {
            assert!(validate_proxy_entry(&proxy, 0).is_err(), "{proxy}");
        }
    }

    #[test]
    fn provider_paths_only_allocate_replacements_for_noncanonical_spelling() {
        let change = |raw| provider_path_change(raw, "proxy-providers", "p", false);
        assert_eq!(change("providers/香港/a.yaml").unwrap(), None);
        for raw in [
            " providers/香港/a.yaml ",
            "providers/香港/a.yaml/.",
            "./providers//香港/./a.yaml",
        ] {
            assert_eq!(
                change(raw).unwrap().as_deref(),
                Some("providers/香港/a.yaml")
            );
        }
        for raw in [
            "./providers/.",
            "providers//.private",
            "providers/../bad",
            "/providers/a",
        ] {
            assert!(change(raw).is_err());
        }
    }

    #[test]
    fn provider_normalization_matches_across_privileged_and_filtered_configs() {
        let section = "proxy-providers";
        let providers = json!({"safe":{"type":" FILE ","path":"./providers//x/./test.yaml"}});
        let (map, paths) = validate_providers_section(&providers, section).unwrap();
        assert_eq!(paths, ["providers/x/test.yaml"]);
        assert_eq!(map["safe"]["type"], "file");
        assert_eq!(
            map,
            sanitize_providers_section(&providers, section).unwrap()
        );
        let config =
            verify_and_canonicalize_privileged_config(&format!("{section}: {providers}")).unwrap();
        assert_eq!(config.provider_paths, paths);
        assert_eq!(
            parse_yaml_no_duplicate_keys(&config.canonical_yaml).unwrap()[section],
            Value::Object(map.clone())
        );
        for invalid in [
            json!({"type":"file"}),
            json!({"Path":"../escape"}),
            json!({"Allow_External_Plugin":true}),
            json!({"health_check":{"url":"http://localhost/"}}),
            json!({"type":"http","url":"https://[64:ff9b::7f00:1]/"}),
            json!({"health-check":{"url":"http://[2002:c0a8:0101::1]/"}}),
        ] {
            let mut mixed = providers.clone();
            mixed["unsafe"] = invalid;
            assert!(validate_providers_section(&mixed, section).is_err());
            assert_eq!(
                sanitize_providers_section(&mixed, section),
                Some(map.clone())
            );
        }
    }

    #[test]
    fn safe_provider_aliases_are_validated_before_normalization_and_headers_survive() {
        let headers =
            json!({"Authorization":["fixture-auth"],"User-Agent":["fixture"],"Path":["/metadata"]});
        let providers = json!({
            "remote": {
                "Type":" Http ", "URL":"https://example.com/proxies",
                "Path":"./providers//remote.yaml", "allow_external_plugin":false,
                "health_check":{"url":"http://example.org/check"},
                "Override":{"udp":true}, "header":headers
            }
        });
        let section = "proxy-providers";
        let (clean, paths) = validate_providers_section(&providers, section).unwrap();
        assert_eq!(clean["remote"]["type"], "http");
        assert_eq!(clean["remote"]["url"], "https://example.com/proxies");
        assert_eq!(clean["remote"]["header"], headers);
        assert_eq!(clean["remote"]["allow-external-plugin"], false);
        assert_eq!(
            clean["remote"]["health-check"]["url"],
            "http://example.org/check"
        );
        assert_eq!(clean["remote"]["override"]["udp"], true);
        assert_eq!(paths, ["providers/remote.yaml"]);
        assert_eq!(
            sanitize_providers_section(&providers, section).as_ref(),
            Some(&clean)
        );
        let verified =
            verify_and_canonicalize_privileged_config(&format!("{section}: {providers}")).unwrap();
        assert_eq!(verified.provider_paths, paths);
        let canonical = parse_yaml_no_duplicate_keys(&verified.canonical_yaml).unwrap();
        assert_eq!(canonical[section], Value::Object(clean));
        let rules = json!({"rules":{"TYPE":"file","PATH":"./providers/rules"}});
        assert_eq!(
            validate_providers_section(&rules, "rule-providers")
                .unwrap()
                .1,
            ["providers/rules"]
        );
    }

    #[test]
    fn conflicting_or_unsafe_provider_aliases_never_bypass_policy() {
        for value in [
            json!({"url":"https://example.com", "URL":"https://example.org"}),
            json!({"TYPE":"http","Type":"inline","url":"https://example.com"}),
            json!({"URL":"https://localhost/admin"}),
            json!({"PATH":"providers/../secret"}),
            json!({"health_check":{"URL":"http://127.0.0.1"}}),
            json!({"Allow_External_Plugin":"false"}),
            json!({"Override":{"CA_FILE":"private"}}),
            json!({"Plugin_Opts":null}),
        ] {
            let providers = json!({"bad":value});
            for section in ["proxy-providers", "rule-providers"] {
                assert!(
                    validate_providers_section(&providers, section).is_err(),
                    "{providers}"
                );
                assert!(sanitize_providers_section(&providers, section).is_none());
                assert!(
                    verify_and_canonicalize_privileged_config(&format!("{section}: {providers}"))
                        .is_err()
                );
            }
        }
    }

    #[test]
    fn shared_network_validation_keeps_allowlists_and_value_types_separate() {
        assert_eq!(
            &ALLOWED_PRIVILEGED_DNS_KEYS[..3],
            &["enable", "ipv6", "listen"]
        );
        assert_eq!(
            ALLOWED_PRIVILEGED_DNS_KEYS
                .iter()
                .copied()
                .filter(|k| !matches!(*k, "ipv6" | "listen"))
                .collect::<Vec<_>>(),
            SAFE_SUBSCRIPTION_DNS_KEYS
        );

        assert!(validate_tun_section(&json!({"listen":null})).is_err());
        assert!(validate_dns_section(&json!({"stack":null})).is_err());
        assert!(validate_dns_section(&json!({"fallback-filter":false})).is_err());
        assert!(
            validate_dns_section(
                &json!({"nameserver":"","enhanced-mode":"REDIR-HOST","fallback-filter":{}})
            )
            .is_ok()
        );
        assert!(validate_tun_section(&json!({"inet4-address":" ","stack":"system"})).is_err());
        assert!(
            validate_tun_section(&json!({"stack":"GVisor","auto-route":true,"mtu":576})).is_ok()
        );
        assert!(validate_tun_section(&json!({"auto-route":"true"})).is_err());
        assert!(validate_dns_section(&json!({"listen":"[::1]:1023"})).is_err());
    }

    #[test]
    fn json_objects_require_unique_decoded_keys_and_a_single_document() {
        for invalid in [
            r#"{"mode":1,"\u006dode":2}"#,
            r#"{"nested":[{"a":0,"a":1}]}"#,
            "[]",
            "true",
            "null",
            "{} {}",
        ] {
            assert!(
                parse_json_object_no_dups(invalid.as_bytes()).is_err(),
                "{invalid}"
            );
        }
        let json = br#"{"max":18446744073709551615, "list":[1,null,false]} "#;
        let map = parse_json_object_no_dups(json).unwrap();
        assert_eq!(map["max"].as_u64(), Some(u64::MAX));
        assert_eq!(map["list"], json!([1, null, false]));
    }

    #[test]
    fn simple_documents_match_the_full_yaml_deserializer() {
        for raw in [
            "\u{feff}---\r\na: 18446744073709551615\r\nb: [0, 12, {}, [], ~, null, '']\r\n...\r\n",
            "values: [fALSe, Yes, n, y, NO, on, OFF, true, NULL, 'null', \"~\", '001']",
            "outer: [{a: x, b: [1, 2]}, {a: \"\\u4e2d\\n\\t\"}]",
            "raw: 'https://example.org/?a=1&b=2!'",
            "message: >-\n  a\n  b\ntext: |\n  on\n  true\n",
            "a: # comment\n'<<': { '1': one, '0x1': hex, 'null': null }",
            "server: 192.0.2.1\nip: 198.18.0.1/16\naddress: 2001:db8::1\nitems: [NaN, Infinity, inf]",
        ] {
            let expected = full_yaml(raw).unwrap();
            assert_eq!(
                simple_yaml(raw, serde_saphyr::Budget::default()),
                Some(Ok(expected)),
                "{raw:?}"
            );
        }
    }

    #[test]
    fn special_nodes_and_parse_errors_keep_full_yaml_semantics_and_locations() {
        for raw in [
            "",
            "a: 1\n---\nb: 2",
            "a: x\n...\n[",
            "a: [01, +01, -0, 0x10, 0o10, 0b10, 1_000, 1e3, .5, 18446744073709551616]",
            "a: !!str null",
            "\u{feff}!!str true",
            "\u{feff}&v {a: 1}",
            "\u{feff}!!seq [1, 2]",
            "a: [!foo x]",
            "a: {b: &name text, c: *name}",
            "a: [tag,!!str null]",
            "a: !!binary SGk=",
            "a: {b: &str 'alias', c: *str}",
            "a: [0x1_2, -0xA, +0xB, -1, +01, -.NaN, .Inf]",
            "a: \u{a0}null",
            "a: !custom 'v'",
            "!!map {a: 1}",
            "a: &v [1, 2]\nb: *v",
            "a: &r [*r]",
            "a: !!seq [1, 2]",
            "a: *missing",
            "a: &base {x: 1, b: 2}\nb: {<<: *base, b: 3}",
            "a: {<<: [{x: 1}, {x: 2}]}",
            "a: {<<: {x: 1, x: 2}}",
            "a: [1, {x: 0, \"\\u0078\": !!str 2}]",
            "1: a\n0x1: b",
            "null: 1",
            "? [a, b]\n: 1",
            "a: .NaN",
            "a: -.Inf",
            "a: !!float .inf",
            "a: 1e999",
        ] {
            assert!(
                simple_yaml(raw, serde_saphyr::Budget::default()).is_none(),
                "{raw:?}"
            );
            assert_eq!(parse_yaml_no_duplicate_keys(raw), full_yaml(raw), "{raw:?}");
        }
        for (raw, line, column) in [
            ("outer: [{a: 1, a: 2}]", 1, 16),
            ("1: a\n0x1: b", 2, 1),
            ("a: .NaN", 1, 4),
            ("a: 1e999", 1, 4),
        ] {
            assert_eq!(
                parse_yaml_no_duplicate_keys(raw),
                Err(format!("YAML parse error at line {line}, column {column}"))
            );
        }
    }

    #[test]
    fn borrowed_and_unescaped_duplicate_keys_are_refused_before_charging_their_value() {
        let limits = serde_saphyr::budget! { max_nodes: 6 }.unwrap();
        for raw in [
            "outer:\n  key: 1\n  \"\\x6bey\": [new, value]",
            "outer:\n  \"\\u006bey\": 1\n  key: {inner: value}",
        ] {
            let error = Err(yaml_error(3, 3));
            assert_eq!(simple_yaml(raw, limits.clone()), Some(error.clone()));
            assert_eq!(full_yaml(raw), error);
        }
        let raw = "outer:\n  key: 1\n  different: [new, value]";
        assert!(simple_yaml(raw, limits).is_none());
        assert_eq!(parse_yaml_no_duplicate_keys(raw), full_yaml(raw));
    }

    #[test]
    fn duplicate_keys_report_the_original_span_without_reparsing_the_document() {
        let large = format!(
            "mixed-port: 8123\na:\n{}mixed-port: 9000",
            "- ok\n".repeat(4096)
        );
        for input in [
            &large[..],
            "a: 1\na: [",
            "a: [1, {x: 0, \"\\u0078\": 2}]",
            "outer: [{a: 1, a: 2}]",
            "a: {x: 2, y: 3}\n? a\n: 1",
            "\u{feff}---\r\nt: 测试\r\nx: [1, {a: 2, a: 3}]",
            "a: 1\n'a': 2",
            "\"x\": 1\nx: 2",
        ] {
            let expected = full_yaml(input);
            assert!(expected.is_err());
            assert_eq!(
                simple_yaml(input, serde_saphyr::Budget::default()),
                Some(expected.clone())
            );
            assert_eq!(parse_yaml_no_duplicate_keys(input), expected);
        }
    }

    #[test]
    fn document_limits_count_keys_containers_and_decoded_scalar_bytes() {
        let input = "a: [\"\\u4e2d\"]";
        let limits =
            serde_saphyr::budget! { max_events: 10, max_nodes: 4, max_total_scalar_bytes: 4 }
                .unwrap();
        assert_eq!(
            simple_yaml(input, limits.clone()),
            Some(Ok(json!({"a":["中"]})))
        );
        let mut docs = limits.clone();
        docs.max_documents = 0;
        let mut flow = limits.clone();
        flow.flow_nesting_limit = 0;
        let mut key = limits.clone();
        key.simple_key_max_lookahead = 0;
        let mut depth = limits.clone();
        depth.max_depth = 1;
        let mut nodes = limits.clone();
        nodes.max_nodes -= 1;
        let mut events = limits.clone();
        events.max_events -= 1;
        let mut bytes = limits;
        bytes.max_total_scalar_bytes -= 1;
        for budget in [docs, flow, key, depth, nodes, events, bytes] {
            assert!(simple_yaml(input, budget).is_none());
        }
        let input = "- 0\n".repeat(serde_saphyr::Budget::default().max_nodes);
        assert!(parse_yaml_no_duplicate_keys(&input).is_err());
    }

    #[test]
    fn decimal_probe_keeps_dotted_strings_and_defers_ambiguous_numbers() {
        for token in [
            "1.2.3",
            "192.0.2.1",
            "1..",
            "1.0/8",
            "1:20",
            "1e-7",
            "1.0",
            ".nan",
            "+.INF",
            "0xFF",
            "1_000",
            "001",
            "18446744073709551616",
        ] {
            let raw = format!("value: {token}");
            let expected = full_yaml(&raw);
            assert_eq!(parse_yaml_no_duplicate_keys(&raw), expected, "{token}");
            let simple = simple_yaml(&raw, serde_saphyr::Budget::default());
            if matches!(token, "1.2.3" | "192.0.2.1" | "1.." | "1.0/8" | "1:20") {
                assert_eq!(simple, Some(Ok(json!({"value":token}))));
            } else {
                assert_eq!(simple, None, "{token}");
            }
        }
    }

    #[test]
    fn duplicate_span_requires_a_fully_budgeted_prefix_including_the_key() {
        let raw = "x: [中]\r\n\"\\u0078\": [";
        let limits = serde_saphyr::budget! {
            max_events: 8, max_nodes: 5, max_total_scalar_bytes: 5
        }
        .unwrap();
        assert_eq!(
            full_yaml(raw),
            Err("YAML parse error at line 2, column 1".into())
        );
        assert_eq!(simple_yaml(raw, limits.clone()), Some(full_yaml(raw)));
        let mut events = limits.clone();
        events.max_events -= 1;
        let mut nodes = limits.clone();
        nodes.max_nodes -= 1;
        let mut bytes = limits;
        bytes.max_total_scalar_bytes -= 1;
        for budget in [events, nodes, bytes] {
            assert_eq!(simple_yaml(raw, budget), None);
        }
    }

    #[test]
    fn mixed_containers_and_special_events_keep_full_yaml_boundaries() {
        for depth in [
            MAX_VALUE_DEPTH / 2 - 1,
            MAX_VALUE_DEPTH / 2,
            MAX_VALUE_DEPTH / 2 + 1,
        ] {
            for leaf in [
                "{}",
                "[]",
                "0",
                "18446744073709551615",
                "18446744073709551616",
                "!!str true",
                "&id [*id]",
                "{x: 1, x: 2}",
                "[*missing]",
            ] {
                let raw = format!("{}{leaf}{}", "[{a: ".repeat(depth), "}]".repeat(depth));
                let expected = full_yaml(&raw);
                assert_eq!(parse_yaml_no_duplicate_keys(&raw), expected, "{raw}");
                let simple = simple_yaml(&raw, serde_saphyr::Budget::default());
                if depth * 2 > MAX_VALUE_DEPTH
                    || leaf.starts_with(['!', '&'])
                    || leaf == "18446744073709551616"
                    || leaf == "[*missing]"
                {
                    assert_eq!(simple, None, "{raw}");
                } else if expected.is_ok() {
                    assert_eq!(simple, Some(expected), "{raw}");
                }
            }
        }
    }

    #[test]
    fn plain_and_anchored_documents_apply_identical_privileged_policy() {
        let valid = "mixed-port: 0
allow-lan: On
bind-address: '::'
lan-allowed-ips: [10.0.0.0/8]
ipv6: n
tun: {device: utun8, enable: yes, mtu: 1500}
sub-rules: {local: ['MATCH,DIRECT'], empty: ~}";
        for raw in [
            valid,
            "mixed-port: 1023",
            "mixed-port: '7890'",
            "mixed-port: 65536",
            "allow-lan: y",
            "allow-lan: 'On'",
            "allow-lan: true\nlan-allowed-ips: [0.0.0.0/0]",
            "bind-address: '::'\nallow-lan: no",
            "tun: {device: '../utun8'}",
            "tun: {mtu: 575}",
            "sub-rules: {local: [\"MATCH,\\0DIRECT\"]}",
            "external-controller: null",
        ] {
            let anchored = format!("&root\n{raw}");
            let parsed = full_yaml(raw).unwrap();
            assert_eq!(
                simple_yaml(raw, serde_saphyr::Budget::default()),
                Some(Ok(parsed.clone()))
            );
            assert_eq!(full_yaml(&anchored).unwrap(), parsed);
            let verified = verify_and_canonicalize_privileged_config(raw);
            assert_eq!(
                verified,
                verify_and_canonicalize_privileged_config(&anchored),
                "{raw}"
            );
            if raw == valid {
                let config = verified.unwrap();
                assert_eq!(config.mixed_port, None);
                assert!(config.tun_enabled);
                assert_eq!(
                    config.canonical_yaml,
                    serde_saphyr::to_string(&parsed).unwrap()
                );
            } else {
                assert!(verified.is_err(), "{raw}");
            }
        }
    }

    #[test]
    fn block_values_keep_colons_and_commas_distinct_from_mapping_keys() {
        let mut values = Vec::new();
        for prefix in ["a", "https", "/", "yes", "null", "nAn", "1", ""] {
            for sep in [":", ",", "::", ":,", ",:", ": ", " #"] {
                for tail in ["", "a", "//example.org/a", "1", " true"] {
                    values.push(format!("{prefix}{sep}{tail}"));
                }
            }
        }
        let tree = json!({"rules": values});
        let mut yaml = String::new();
        block_yaml(&tree, &mut yaml, 0).unwrap();
        assert_eq!(yaml, serde_saphyr::to_string(&tree).unwrap());
        assert_eq!(full_yaml(&yaml).unwrap(), tree);
        for key in ["a:b", "a,b", "a:", "a: b"] {
            let object = json!({(key): "a:b,c"});
            assert_eq!(block_yaml(&object, &mut String::new(), 0), None);
        }
    }

    #[test]
    fn canonical_output_matches_saphyr_for_quoting_and_block_layout() {
        let mut strings = vec![
            "y",
            "n",
            "NO",
            "yes",
            "oFF",
            "TrUe",
            "Null",
            "nAN",
            "INF",
            "~",
            "<<",
            "---",
            "...",
            "1.0",
            "/",
            "/a.b/c-d_f",
            "/foo # bar",
            "-0",
            "0x10",
            "1e999",
            "2024-02-01",
            "a: b",
            "a # b",
            "✈",
            "*alias",
            "!tag",
            "\t",
            "\r",
            "\u{2028}",
            "\u{feff}",
        ];
        let width = serde_saphyr::SerializerOptions::default().folded_wrap_chars;
        let short = "x".repeat(width);
        strings.push(&short);
        let tree = json!({
            "proxies": [{"name":"a", "extra": [[{}, []], [{"abc":true, "next":[1,2,i64::MIN,u64::MAX,1.25]}], strings]}, {"name":"b","extra":null}],
            "proxy-groups":[{"name":"group","proxies":["a","b"]}],
            "rules":["MATCH,DIRECT"]
        });
        let mut direct = String::new();
        block_yaml(&tree, &mut direct, 0).unwrap();
        assert_eq!(direct, serde_saphyr::to_string(&tree).unwrap());
        assert_eq!(full_yaml(&direct).unwrap(), tree);
        for extra in [
            json!({"yes":"value"}),
            json!({"!tag":1}),
            json!("x".repeat(width + 1)),
            json!({("x".repeat(width + 1)):1}),
            json!("line 1\nline 2"),
        ] {
            let doc = json!({"proxies":[{"name":"first"},{"name":"second","other":extra}]});
            let verified = verify_and_canonicalize_privileged_config(&doc.to_string()).unwrap();
            assert_eq!(
                verified.canonical_yaml,
                serde_saphyr::to_string(&doc).unwrap()
            );
        }
    }

    #[test]
    fn inherited_fields_and_escaped_keys_cannot_skip_privileged_policy() {
        for raw in [
            "proxy-providers:\n  remote:\n    <<: {type: http, url: https://127.0.0.1/}",
            "proxy-providers:\n  remote:\n    <<: {type: file, path: providers/../secret}",
            "proxies: [{\"ca\\u005ffile\": /private/key}]",
            "proxy-groups: [{url: https://example.org, \"U\\u0052L\": https://localhost}]",
            "proxies: [{name: &p /private/key}, {cert: *p}]",
        ] {
            assert!(parse_yaml_no_duplicate_keys(raw).is_ok(), "{raw}");
            assert!(
                verify_and_canonicalize_privileged_config(raw).is_err(),
                "{raw}"
            );
        }
    }

    #[test]
    fn nesting_limits_are_inclusive_and_duplicate_keys_are_never_accepted() {
        let array = |depth| format!("{}1{}", "[".repeat(depth), "]".repeat(depth));
        assert!(parse_yaml_no_duplicate_keys(&array(MAX_VALUE_DEPTH)).is_ok());
        assert!(parse_yaml_no_duplicate_keys(&array(MAX_VALUE_DEPTH + 1)).is_err());
        assert!(parse_yaml_no_duplicate_keys("outer: [{v: 1, v: 2}]").is_err());
        let mut nested = Value::Null;
        for _ in 1..MAX_PROXY_DEPTH {
            nested = Value::Array(vec![nested]);
        }
        assert!(validate_proxy_entry(&json!({"x":nested}), 0).is_ok());
        assert!(validate_proxy_entry(&json!({"x":[nested]}), 0).is_err());
    }

    #[test]
    fn provider_path_errors_identify_the_first_unsafe_component_before_scope() {
        for section in ["proxy-providers", "rule-providers"] {
            for (path, reason) in [
                ("secret/. /./", "contains forbidden hidden or empty segment"),
                (
                    "./.hidden/../file",
                    "contains forbidden hidden or empty segment",
                ),
                ("foo/../.hidden", "escapes helper providers/ directory"),
                ("providers/../x", "escapes helper providers/ directory"),
                (
                    "providers//.",
                    "must reside strictly under providers/<relative-path>",
                ),
                ("~/foo", "must be a safe relative path under providers/"),
            ] {
                let error = format!("{section}.p.path '{path}' {reason}");
                assert_eq!(
                    validate_provider_path(path, section, "p"),
                    Err(error.clone())
                );
                let doc = json!({"p":{"path":path}});
                assert_eq!(validate_providers_section(&doc, section), Err(error));
            }
        }
    }

    #[test]
    fn provider_path_import_checks_hidden_segments_before_trimming() {
        for section in ["proxy-providers", "rule-providers"] {
            for prefix in ["a", "secret", "providers/a", "./cache//dir"] {
                for suffix in [". /", ". //.", ".  /./", ". /.//.//", ".\u{2003}/.", ".. /"] {
                    let path = format!("{prefix}/{suffix}");
                    let mut sub = Map::from_iter([(section.into(), json!({"p":{"path":path}}))]);
                    assert!(
                        sanitize_subscription_providers(&mut sub, section).contains("p"),
                        "{path}"
                    );
                    assert!(sub.is_empty());
                }
            }
        }
    }

    #[test]
    fn http_caches_and_file_aliases_require_an_unambiguous_target() {
        for section in ["rule-providers", "proxy-providers"] {
            let mut sub = Map::from_iter([(
                section.to_owned(),
                json!({
                    "bare":{"type":"http","url":"https://example.net","path":"./ / /./"},
                    "blank":{"type":"file","PATH":"./providers/ /."},
                    "deep":{"type":"http","url":"https://example.net","path":"./providers/\u{2003}/ / /."},
                    "cache":{"type":"http","url":"https://example.net","Path":"./ / /./"},
                    "ambiguous":{"type":"file","Path":"./providers/local /./"},
                    "named":{"type":"file","path":"./providers/ /local file"},
                    "scoped":{"type":"file","Path":"./providers/ /file"},
                    "safe":{"Type":"HTTP","URL":"https://example.net","Path":"./a /./"}
                }),
            )]);
            let dropped = sanitize_subscription_providers(&mut sub, section);
            assert_eq!(dropped.len(), 5, "{dropped:?}");
            assert_eq!(sub[section]["named"]["path"], "providers/ /local file");
            assert_eq!(sub[section]["scoped"]["path"], "providers/ /file");
            assert_eq!(sub[section]["safe"]["path"], "providers/a");
            validate_providers_section(&sub[section], section).unwrap();
        }
    }

    #[test]
    fn aliased_file_import_never_changes_the_target_by_trimming_a_segment() {
        for section in ["proxy-providers", "rule-providers"] {
            let input = json!({
                "blank":{"TYPE":"file","path":"providers/ /."},
                "ambiguous":{"tYpE":"File","path":"./providers/a /./"},
                "unicode":{" Type ":" FILE ","path":"providers/b\u{2003}/"},
                "explicit":{"type":"file","path":"./providers/a /./"},
                "scoped":{"TYPE":"file","path":"./providers//b.yaml"},
                "remote":{"TYPE":"http","URL":"https://example.org","path":"./providers/a /./"}
            });
            let mut sub = Map::from_iter([(section.into(), input)]);
            let removed = sanitize_subscription_providers(&mut sub, section);
            assert_eq!(
                removed,
                HashSet::from(["blank".into(), "ambiguous".into(), "unicode".into()])
            );
            assert_eq!(sub[section]["explicit"]["path"], "providers/a ");
            assert_eq!(sub[section]["scoped"]["path"], "providers/b.yaml");
            assert_eq!(sub[section]["remote"]["path"], "providers/a");
        }
    }

    #[test]
    fn provider_security_fields_reject_conflicts_even_with_safe_or_empty_values() {
        for section in ["proxy-providers", "rule-providers"] {
            for value in [
                json!({"path":"providers/a", "PATH":"providers/a"}),
                json!({"type":null, " Type ":"file", "path":"providers/a"}),
                json!({"health_check":null, "health-check":{}}),
                json!({"health-check":{"url":"https://a.test", "URL":"https://b.test"}}),
                json!({"health_check":{" Url ":null, "URL":"https://b.test"}}),
                json!({"health-check":{"URL":"https://localhost"}}),
                json!({"HEALTH_CHECK":{"URL":"http://localhost"}}),
                json!({"health-check":{"url":"http://a.test","URL":"https://localhost"}}),
                json!({"health-check":{"url":"http://127.0.0.1"}}),
                json!({"allow-external-plugin":"false"}),
                json!({"override":{"ca-file":"private"}}),
                json!({"URL":"https://localhost"}),
                json!({"URL":"https://127.0.0.1"}),
                json!({"TYPE":"http", "URL":null}),
                json!({"TYPE":"file", "path":null}),
            ] {
                let doc = json!({"p":value});
                assert!(
                    validate_providers_section(&doc, section).is_err(),
                    "{section}: {doc}"
                );
                assert!(sanitize_providers_section(&doc, section).is_none());
                assert!(
                    verify_and_canonicalize_privileged_config(&format!("{section}: {doc}"))
                        .is_err()
                );
                let mut sub = Map::from_iter([(section.into(), doc)]);
                assert!(sanitize_subscription_providers(&mut sub, section).contains("p"));
                assert!(sub.is_empty());
            }
        }
    }

    #[test]
    fn privileged_group_probes_reject_the_same_url_conflicts_as_providers() {
        let yaml = "proxy-groups: [{url: 'http://a.test', URL: 'http://b.test'}]";
        let error = verify_and_canonicalize_privileged_config(yaml).unwrap_err();
        assert!(error.contains("duplicates 'url'"), "{error}");
    }

    #[test]
    fn legacy_http_aliases_only_migrate_safe_subscription_caches() {
        for section in ["proxy-providers", "rule-providers"] {
            for field in ["path", "Path", "PATH", " paTh "] {
                let entry = json!({"Type":" HTTP ", "URL":"https://example.net/feed"});
                let make = |path: &str| {
                    let mut provider = entry.clone();
                    provider[field] = path.into();
                    provider
                };
                let inputs = json!({
                    "safe": make("./cache/edges.yaml"),
                    "escape": make("cache/../edges.yaml"),
                    "hidden": make("cache/.edges.yaml"),
                    "reserved": make("Config.YAML"),
                    "conflict":{"type":"http","url":"https://example.net","Path":"a","path":"b"},
                    "file":{"TYPE":"FILE", (field): "cache/edges.yaml"},
                    "badurl":{"Type":"http","URL":"http://127.0.0.1/edges", (field): "cache/edges.yaml"}
                });
                assert!(
                    validate_providers_section(&json!({"safe": inputs["safe"]}), section).is_err()
                );
                let mut sub = Map::from_iter([(section.to_owned(), inputs)]);
                let dropped = sanitize_subscription_providers(&mut sub, section);
                assert_eq!(dropped.len(), 6, "{section} {field} {dropped:?}");
                let valid = &sub[section];
                let (_, paths) = validate_providers_section(valid, section).unwrap();
                assert_eq!(paths, ["providers/cache/edges.yaml"]);
                assert_eq!(valid["safe"]["path"], paths[0]);
                assert_eq!(valid["safe"]["type"], "http");
                assert!(sanitize_subscription_providers(&mut sub, section).is_empty());
            }
        }
    }

    #[test]
    fn legacy_paths_are_confined_to_subscription_import() {
        for section in ["proxy-providers", "rule-providers"] {
            let input = json!({
                "relative": {"path":"cache//one/./"},
                "scoped":{"path":"./providers/a /./"},
                "local":{"type":" File ","path":"cache/one"},
                "alias":{"Path":"cache/one"},
                "reserved":{"path":"./sEcReT/."},
                "ambiguous":{"path":"cache/a","PATH":"providers/b"},
                "parent":{"path":"./cache//../one"},
                "root":{"path":"providers//."},
                "hidden":{"path":".hidden/x"},
            });
            let mut sub = Map::new();
            sub.insert(section.into(), input.clone());
            let removed = sanitize_subscription_providers(&mut sub, section);
            assert_eq!(removed.len(), 7);
            assert_eq!(
                sub[section],
                json!({
                    "relative":{"path":"providers/cache/one"},
                    "scoped":{"path":"providers/a"}
                })
            );
            let strict = sanitize_providers_section(&input, section).unwrap();
            assert_eq!(strict.len(), 1);
            assert_eq!(strict["scoped"]["path"], "providers/a ");
            assert!(validate_provider_path("cache/one", section, "relative").is_err());
            assert!(
                verify_and_canonicalize_privileged_config(&format!(
                    "{section}: {{relative: {{path: cache/one}}}}"
                ))
                .is_err()
            );
        }
    }

    #[test]
    fn repeated_health_probes_never_authorize_provider_urls_or_similar_strings() {
        let probe = "http://example.org/check";
        let section = "proxy-providers";
        let providers = json!({
            "a":{"health-check":{"url":probe}},
            "b":{"health-check":{"url":probe},"type":"http","url":probe},
            "c":{"health-check":{"URL":probe,"url":"http://example.org@127.0.0.1/check"}},
            "d":{"health_check":{"URL":probe},"override":{"ca-file":"x"}},
            "e":{"health-check":{"url":probe}},
            "f":{"health-check":{"url":format!("{probe}\u{85}x")}},
            "g":{"health-check":{"url":format!("{probe}\u{7f}x")}}
        });
        let clean = sanitize_providers_section(&providers, section).unwrap();
        assert_eq!(
            clean.keys().map(String::as_str).collect::<Vec<_>>(),
            ["a", "e"]
        );
        let err = validate_providers_section(&providers, section).unwrap_err();
        assert!(
            err.contains("proxy-providers.b.url: URL scheme 'http' is forbidden"),
            "{err}"
        );
    }
}
