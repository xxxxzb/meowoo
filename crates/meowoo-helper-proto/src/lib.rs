//! Versioned IPC protocol between `meowoo` and the privileged `meowoo-helper` daemon.
//!
//! Security boundary:
//! - The desktop app NEVER passes an executable binary path, control socket path, secret file
//!   path, or core home directory to the helper; `meowoo-helper` exclusively owns its root-only
//!   internal `meow` control socket and bearer secret (`<root>/priv/`).
//! - `HelperStatus.control_socket_path` points ONLY to the helper's peer-UID-authenticated,
//!   allowlisting HTTP/WebSocket reverse proxy socket (`<root>/run/api.sock`), NEVER to `meow`'s
//!   raw control socket or bearer secret. All configuration mutations must go through
//!   `HelperRequest::ApplyCore` and `verify_privileged_config`.
//! - Unverified caller-submitted core archives are rejected fail-closed so an unprivileged caller
//!   can never achieve arbitrary code execution as `root`.

pub mod config_policy;

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use thiserror::Error;

pub use config_policy::{
    ALLOWED_PRIVILEGED_DNS_KEYS, ALLOWED_PRIVILEGED_TUN_KEYS, ALLOWED_TOP_LEVEL_KEYS,
    BUILTIN_SS_PLUGINS, MAX_DELAY_TIMEOUT_MS, UrlPolicyError, VerifiedPrivilegedConfig,
    parse_yaml_no_duplicate_keys, sanitize_providers_section, sanitize_proxies_array,
    validate_delay_probe_url, validate_dns_section, validate_provider_name, validate_provider_path,
    validate_provider_url, validate_providers_section, validate_proxy_entry, validate_tun_section,
    verify_and_canonicalize_privileged_config,
};

/// Bump whenever request/response framing or privileged boundary rules change.
pub const PROTOCOL_VERSION: u32 = 2;

/// Maximum number of entries allowed in a top-level `hosts` mapping.
pub const MAX_HOSTS_ENTRIES: usize = 4096;

/// Maximum UTF-8 byte length for a single `hosts` key or value token (matches DNS name limit).
pub const MAX_HOSTS_VALUE_LEN: usize = 253;

/// Maximum number of target addresses/domains permitted in an array-valued `hosts` entry.
pub const MAX_HOSTS_VALUES_PER_ENTRY: usize = 64;

/// Subscription `dns` subkeys safe to preserve under `DnsConfigStrategy::Subscription`.
///
/// `listen` is validated separately (`validate_dns_listen`), IPv6 is enforced via top-level `ipv6`
/// (not `dns.ipv6`), `enable` is forced to `true` when TUN is active, and `respect-rules`,
/// `nftset`, or any unlisted key is stripped.
pub const SAFE_SUBSCRIPTION_DNS_KEYS: &[&str] = &[
    "enable",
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

/// Hardcoded allowlist of LAN CIDR ranges the helper permits when `allow-lan: true`.
pub const ALLOWED_LAN_SOURCES: &[&str] = &[
    "127.0.0.0/8",
    "::1/128",
    "10.0.0.0/8",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "fc00::/7",
    "fe80::/10",
];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelperRequestEnvelope {
    pub protocol_version: u32,
    pub request: HelperRequest,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum HelperRequest {
    Ping,
    Status,
    /// Core release archive submission (validated and fail-closed unless independently verified).
    InstallCoreArchive {
        version: String,
        archive_path: String,
        expected_sha256: String,
        /// Optional loopback mixed port of the currently running core for future TLS verification.
        proxy_port: Option<u16>,
    },
    /// Start or hot-apply a configuration with TUN enabled or disabled inside helper-owned paths.
    ApplyCore {
        config_yaml: String,
        tun_enabled: bool,
    },
    /// Roll back the helper's committed core version pointer to the previous known-good release.
    RollbackCore,
    StopCore,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelperStatus {
    pub protocol_version: u32,
    pub core_running: bool,
    pub core_version: Option<String>,
    pub core_pid: Option<u32>,
    pub tun_enabled: bool,
    pub restart_count: u64,
    pub gave_up: bool,
    /// Helper-owned, peer-UID-authenticated allowlisting API proxy Unix socket (`<root>/run/api.sock`).
    /// Never points directly to the root-only internal `meow` control socket.
    #[serde(default)]
    pub control_socket_path: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HelperResponse {
    Ok { status: HelperStatus },
    VersionMismatch { installed: u32, expected: u32 },
    Error { code: String, message: String },
}

#[derive(Debug, Error)]
pub enum ProtoError {
    #[error("helper protocol mismatch: installed v{installed}, expected v{expected}")]
    VersionMismatch { installed: u32, expected: u32 },
    #[error("serialization error: {0}")]
    Codec(#[from] serde_json::Error),
}

pub fn encode_request(request: HelperRequest) -> Result<Vec<u8>, ProtoError> {
    encode_request_with_version(PROTOCOL_VERSION, request)
}

pub fn encode_request_with_version(
    protocol_version: u32,
    request: HelperRequest,
) -> Result<Vec<u8>, ProtoError> {
    encode_line(&HelperRequestEnvelope {
        protocol_version,
        request,
    })
}

fn encode_line(value: &impl Serialize) -> Result<Vec<u8>, ProtoError> {
    let mut bytes = serde_json::to_vec(value)?;
    bytes.push(b'\n');
    Ok(bytes)
}

#[derive(Deserialize)]
struct VersionProbe {
    protocol_version: u32,
}

pub fn decode_request(line: &[u8]) -> Result<HelperRequest, ProtoError> {
    let result = serde_json::from_slice::<HelperRequestEnvelope>(line);
    let version = match &result {
        Ok(env) => env.protocol_version,
        Err(_) => serde_json::from_slice::<VersionProbe>(line)?.protocol_version,
    };
    if version != PROTOCOL_VERSION {
        return Err(ProtoError::VersionMismatch {
            installed: PROTOCOL_VERSION,
            expected: version,
        });
    }
    Ok(result?.request)
}

pub fn encode_response(response: &HelperResponse) -> Result<Vec<u8>, ProtoError> {
    encode_line(response)
}

pub fn decode_response(line: &[u8]) -> Result<HelperResponse, ProtoError> {
    Ok(serde_json::from_slice(line)?)
}

/// Returns `true` when `addr` is an explicit loopback bind host.
#[must_use]
pub fn is_loopback_bind(addr: &str) -> bool {
    matches!(addr, "127.0.0.1" | "::1" | "localhost")
}

/// Only these addresses are configured on macOS lo0 by default.
#[must_use]
pub fn is_dns_loopback(ip: IpAddr) -> bool {
    matches!(
        ip,
        IpAddr::V4(Ipv4Addr::LOCALHOST) | IpAddr::V6(Ipv6Addr::LOCALHOST)
    )
}

/// Validates that `dns.listen` is a strict local loopback [`SocketAddr`] (`127.0.0.1` or `::1`)
/// on an unprivileged port (`>= 1024`).
///
/// Other `127.0.0.0/8` addresses (such as `127.0.0.53` or `127.0.0.2`) are rejected because macOS
/// `lo0` only binds `127.0.0.1` and `::1` by default, causing cold-start bind failures (`EADDRNOTAVAIL`).
///
/// # Errors
/// Returns a human-readable diagnostic when `raw` does not parse as a [`SocketAddr`], binds to an
/// address other than `127.0.0.1` / `::1`, or uses a privileged port `< 1024`.
pub fn validate_dns_listen(raw: &str) -> Result<(), String> {
    dns_listen_addr(raw).map(|_| ())
}

fn dns_listen_addr(raw: &str) -> Result<SocketAddr, String> {
    let trimmed = raw.trim();
    let addr: SocketAddr = trimmed
        .parse()
        .map_err(|_| format!("invalid dns.listen socket address '{trimmed}'"))?;
    if !is_dns_loopback(addr.ip()) {
        return Err(format!(
            "dns.listen '{trimmed}' must bind to 127.0.0.1 or ::1 under privileged helper"
        ));
    }
    if addr.port() < 1024 {
        return Err(format!(
            "privileged port {} in dns.listen '{trimmed}' is forbidden under helper",
            addr.port()
        ));
    }
    Ok(addr)
}

fn has_control_or_space(s: &str) -> bool {
    if s.is_ascii() {
        s.bytes().any(|b| b <= b' ' || b == 127)
    } else {
        s.chars().any(|c| c.is_control() || c.is_whitespace())
    }
}

#[must_use]
fn is_valid_host_key(key: &str) -> bool {
    !key.is_empty() && key != "." && key.len() <= MAX_HOSTS_VALUE_LEN && !has_control_or_space(key)
}

#[must_use]
fn is_valid_dns_label(label: &str) -> bool {
    let bytes = label.as_bytes();
    (1..=63).contains(&bytes.len())
        && bytes[0] != b'-'
        && bytes[bytes.len() - 1] != b'-'
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
}

fn is_hosts_ip(item: &Value) -> bool {
    item.as_str().is_some_and(|s| s.parse::<IpAddr>().is_ok())
}

fn is_valid_hosts_single_value(token: &str) -> bool {
    let domain = token.strip_suffix('.').unwrap_or(token);
    token.parse::<IpAddr>().is_ok()
        || (token.len() <= MAX_HOSTS_VALUE_LEN
            && domain.contains('.')
            && domain.split('.').all(is_valid_dns_label))
}

/// Validates a top-level `hosts` YAML/JSON value fail-closed against `meow`'s syntax rules.
///
/// Single string values must be an [`IpAddr`] or a dotted ASCII domain alias; array values must
/// contain `1..=MAX_HOSTS_VALUES_PER_ENTRY` valid [`IpAddr`] strings.
///
/// # Errors
/// Returns a diagnostic string if `hosts` is not a mapping, exceeds [`MAX_HOSTS_ENTRIES`], or
/// contains any invalid key or value.
pub fn validate_hosts_section(hosts: &Value) -> Result<(), String> {
    let Some(map) = hosts.as_object() else {
        return Err("hosts section must be a mapping".into());
    };
    if map.len() > MAX_HOSTS_ENTRIES {
        return Err(format!(
            "hosts section has {} entries, exceeding limit of {MAX_HOSTS_ENTRIES}",
            map.len()
        ));
    }
    for (key, val) in map {
        if !is_valid_host_key(key) {
            return Err("hosts contains an invalid host key".into());
        }
        match val {
            Value::String(s) if is_valid_hosts_single_value(s) => {}
            Value::Array(arr) if !(1..=MAX_HOSTS_VALUES_PER_ENTRY).contains(&arr.len()) => {
                return Err(format!(
                    "hosts['{key}'] array must have 1..={MAX_HOSTS_VALUES_PER_ENTRY} entries"
                ));
            }
            Value::Array(arr) if arr.iter().all(is_hosts_ip) => {}
            Value::Array(_) => {
                return Err(format!(
                    "hosts['{key}'] array entries must be valid IP address strings"
                ));
            }
            _ => {
                return Err(format!(
                    "hosts['{key}'] must be a valid alias, IP address or IP array"
                ));
            }
        }
    }
    Ok(())
}

/// Copies only `meow`-compatible entries from a subscription `hosts` mapping, bounded to
/// [`MAX_HOSTS_ENTRIES`].
///
/// Array values keep only valid [`IpAddr`] elements (capped at [`MAX_HOSTS_VALUES_PER_ENTRY`]) and
/// drop the entry if none remain. Any map returned by this function is guaranteed to pass
/// [`validate_hosts_section`].
#[must_use]
pub fn sanitize_hosts_map(hosts: &Value) -> Option<Map<String, Value>> {
    let clean: Map<_, _> = hosts
        .as_object()?
        .iter()
        .filter(|(key, _)| is_valid_host_key(key))
        .filter_map(|(key, val)| {
            if val.as_str().is_some_and(is_valid_hosts_single_value) {
                return Some((key.clone(), val.clone()));
            }
            let ips: Vec<_> = val
                .as_array()?
                .iter()
                .filter(|v| is_hosts_ip(v))
                .take(MAX_HOSTS_VALUES_PER_ENTRY)
                .cloned()
                .collect();
            (!ips.is_empty()).then(|| (key.clone(), Value::Array(ips)))
        })
        .take(MAX_HOSTS_ENTRIES)
        .collect();
    (!clean.is_empty()).then_some(clean)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn unknown_future_request_still_reports_version_before_payload_error() {
        let line = br#"{"protocol_version":777,"request":{"future_command":true}}"#;
        assert!(matches!(
            decode_request(line),
            Err(ProtoError::VersionMismatch {
                installed: PROTOCOL_VERSION,
                expected: 777
            })
        ));
        let bad = br#"{"protocol_version":2,"request":{"future_command":true}}"#;
        assert!(matches!(decode_request(bad), Err(ProtoError::Codec(_))));
        let duplicate = br#"{"protocol_version":2,"protocol_version":777,"request":"Ping"}"#;
        assert!(matches!(
            decode_request(duplicate),
            Err(ProtoError::Codec(_))
        ));
    }

    #[test]
    fn roundtrips_and_rejects_version_mismatch() {
        assert_eq!(PROTOCOL_VERSION, 2);
        let encoded = encode_request(HelperRequest::Ping).unwrap();
        assert_eq!(decode_request(&encoded).unwrap(), HelperRequest::Ping);

        let bad = encode_request_with_version(PROTOCOL_VERSION + 1, HelperRequest::Ping).unwrap();
        let err = decode_request(&bad).unwrap_err();
        assert!(matches!(
            err,
            ProtoError::VersionMismatch {
                installed: PROTOCOL_VERSION,
                expected,
            } if expected == PROTOCOL_VERSION + 1
        ));

        let resp = HelperResponse::Ok {
            status: HelperStatus {
                protocol_version: PROTOCOL_VERSION,
                core_running: true,
                core_version: Some("0.30.0".into()),
                core_pid: Some(42),
                tun_enabled: true,
                restart_count: 1,
                gave_up: false,
                control_socket_path: Some(
                    "/Library/Application Support/MeowooHelper/run/api.sock".into(),
                ),
            },
        };
        let encoded_resp = encode_response(&resp).unwrap();
        assert!(encoded_resp.ends_with(b"\n"));
        assert_eq!(decode_response(&encoded_resp).unwrap(), resp);
    }

    #[test]
    fn dns_listen_validation_enforces_strict_loopback_socket_addr_and_unprivileged_port() {
        assert!(validate_dns_listen("127.0.0.1:7874").is_ok());
        assert!(validate_dns_listen("[::1]:1053").is_ok());
        assert!(validate_dns_listen(" 127.0.0.1:1024 ").is_ok());

        for rejected in [
            "127.0.0.53:1053",
            "127.0.0.2:7874",
            "localhost:5353",
            "::1:5353",
            "[127.0.0.1]:5353",
            "127.0.0.1:+5353",
            "0.0.0.0:7874",
            "[::]:7874",
            "127.0.0.1:53",
            "127.0.0.1:1023",
            "127.0.0.1:0",
            "127.0.0.1",
            "[::1]",
            ":7874",
        ] {
            assert!(
                validate_dns_listen(rejected).is_err(),
                "expected dns.listen '{rejected}' to be rejected"
            );
        }
    }

    #[test]
    fn safe_subscription_dns_keys_excludes_unknown_meow_keys() {
        assert!(!SAFE_SUBSCRIPTION_DNS_KEYS.contains(&"respect-rules"));
        assert!(!SAFE_SUBSCRIPTION_DNS_KEYS.contains(&"ipv6"));
        assert!(!SAFE_SUBSCRIPTION_DNS_KEYS.contains(&"nftset"));
        assert!(!SAFE_SUBSCRIPTION_DNS_KEYS.contains(&"listen"));
    }

    #[test]
    fn hosts_validation_and_sanitization_enforce_meow_compatibility_and_bounds() {
        let valid = json!({
            "*.lan": "127.0.0.1",
            "+.example.test": "::1",
            "alias.example.test": "target.example.test",
            "fqdn.example.test": "target.example.test.",
            "single-arr.example.test": ["198.51.100.1"],
            "multi.example.test": ["198.51.100.1", "2001:db8::1"]
        });
        assert!(validate_hosts_section(&valid).is_ok());

        for bad_single in [
            "localhost",
            "localhost.",
            "system",
            "dhcp://en0",
            "1.1.1.1,8.8.8.8",
            "192.168.1.0/24",
            "[::1]",
            "127.0.0.1:53",
            ".example.test",
            "foo..bar",
            "target.example.test..",
            "-foo.example.test",
            "foo-.example.test",
            "198.51.100.3\ninjected",
            "198.51.100.4\0x",
        ] {
            let entry = json!({ "a.example.test": bad_single });
            assert!(
                validate_hosts_section(&entry).is_err(),
                "expected hosts value '{bad_single}' to be rejected"
            );
        }

        // Array entries must all be valid IpAddr (domains in arrays are rejected).
        assert!(validate_hosts_section(&json!({ "a.test": ["target.example.test"] })).is_err());
        assert!(
            validate_hosts_section(&json!({ "a.test": ["198.51.100.1", "target.example.test"] }))
                .is_err()
        );
        assert!(validate_hosts_section(&json!({ ".": "127.0.0.1" })).is_err());
        assert!(
            validate_hosts_section(&json!({ "a.test": format!("{}.test", "a".repeat(64)) }))
                .is_err()
        );

        let dirty = json!({
            "ok.example.test": "198.51.100.2",
            "alias.example.test": "target.example.test",
            "fqdn.example.test": "target.example.test.",
            "localhost.alias": "localhost",
            "system.alias": "system",
            "dhcp.alias": "dhcp://en0",
            "comma.alias": "1.1.1.1,8.8.8.8",
            "cidr.alias": "192.168.1.0/24",
            "bracket.alias": "[::1]",
            "bad space.test": "198.51.100.3",
            ".": "127.0.0.1",
            "empty.arr.test": [],
            "non.str.test": 123,
            "oversized.test": "a".repeat(MAX_HOSTS_VALUE_LEN + 1),
            "domain-only.arr.test": ["target.example.test", "localhost"],
            "mixed.arr.test": ["198.51.100.5", "target.example.test", "2001:db8::5", "[::1]"],
            "good.arr.test": ["198.51.100.6", "198.51.100.7"]
        });
        assert!(validate_hosts_section(&dirty).is_err());

        let sanitized = sanitize_hosts_map(&dirty).expect("valid entries preserved");
        assert_eq!(sanitized.len(), 5);
        assert_eq!(sanitized["ok.example.test"], "198.51.100.2");
        assert_eq!(sanitized["alias.example.test"], "target.example.test");
        assert_eq!(sanitized["fqdn.example.test"], "target.example.test.");
        assert_eq!(
            sanitized["mixed.arr.test"],
            json!(["198.51.100.5", "2001:db8::5"])
        );
        assert_eq!(
            sanitized["good.arr.test"],
            json!(["198.51.100.6", "198.51.100.7"])
        );
        assert!(validate_hosts_section(&Value::Object(sanitized)).is_ok());

        let mut too_many = Map::new();
        for idx in 0..=MAX_HOSTS_ENTRIES {
            too_many.insert(format!("h{idx}.example.test"), json!("198.51.100.1"));
        }
        let too_many_val = Value::Object(too_many);
        assert!(validate_hosts_section(&too_many_val).is_err());
        let capped = sanitize_hosts_map(&too_many_val).expect("capped map");
        assert_eq!(capped.len(), MAX_HOSTS_ENTRIES);
        assert!(validate_hosts_section(&Value::Object(capped)).is_ok());
    }

    #[test]
    fn decode_request_checks_protocol_version_before_request_schema() {
        let future_op =
            br#"{"protocol_version":99,"request":{"op":"future_unknown_op","extra":1}}"#;
        let err = decode_request(future_op).unwrap_err();
        assert!(matches!(
            err,
            ProtoError::VersionMismatch {
                installed: PROTOCOL_VERSION,
                expected: 99,
            }
        ));

        let future_envelope = br#"{"protocol_version":3,"payload":{"moved":true}}"#;
        let err2 = decode_request(future_envelope).unwrap_err();
        assert!(matches!(
            err2,
            ProtoError::VersionMismatch {
                installed: PROTOCOL_VERSION,
                expected: 3,
            }
        ));

        let same_ver_bad_op = format!(
            r#"{{"protocol_version":{PROTOCOL_VERSION},"request":{{"op":"nonexistent"}}}}"#
        );
        assert!(matches!(
            decode_request(same_ver_bad_op.as_bytes()),
            Err(ProtoError::Codec(_))
        ));
    }

    #[test]
    fn ssrf_url_validators_enforce_schemes_and_block_internal_targets() {
        assert!(validate_provider_url("https://example.com/rules.yaml").is_ok());
        assert!(validate_provider_url("https://1.1.1.1/list.yaml").is_ok());
        assert!(validate_provider_url("https://[2606:4700:4700::1111]/list.yaml").is_ok());
        assert!(validate_provider_url("http://example.com/rules.yaml").is_err());

        assert!(validate_delay_probe_url("https://www.gstatic.com/generate_204").is_ok());
        assert!(validate_delay_probe_url("http://www.gstatic.com/generate_204").is_ok());
        assert!(validate_delay_probe_url("http://delay.example.test:8080/generate_204").is_ok());

        for blocked in [
            "",
            "file:///etc/passwd",
            "ftp://example.com/a",
            "gopher://127.0.0.1:70/",
            "https://localhost/a",
            "https://sub.localhost/a",
            "https://LOCALHOST./a",
            "https://metadata/latest",
            "https://metadata.google.internal/computeMetadata/v1/",
            "https://metadata.goog/x",
            "https://router.local/x",
            "https://127.0.0.1/a",
            "https://127.0.0.2:8080/a",
            "https://0x7f000001/a",
            "https://2130706433/a",
            "https://0177.0.0.1/a",
            "https://10.0.0.1/a",
            "https://172.16.0.1/a",
            "https://192.168.1.1/a",
            "https://169.254.169.254/latest/meta-data/",
            "https://100.100.100.200/latest/meta-data/",
            "https://198.18.0.1/a",
            "https://0.0.0.0/a",
            "https://224.0.0.1/a",
            "https://255.255.255.255/a",
            "https://[::1]/a",
            "https://[::]/a",
            "https://[fc00::1]/a",
            "https://[fd12:3456::1]/a",
            "https://[fe80::1]/a",
            "https://[::ffff:127.0.0.1]/a",
            "https://[::ffff:169.254.169.254]/a",
            "https://[::ffff:10.0.0.1]/a",
            "https://[64:ff9b::127.0.0.1]/a",
            "https://[2002:7f00:0001::1]/a",
            "https://example.com@127.0.0.1/a",
            "https://example.com:0/a",
            "https://example.com/a\nb",
        ] {
            assert!(
                validate_provider_url(blocked).is_err(),
                "provider URL '{blocked}' must be rejected"
            );
            assert!(
                validate_delay_probe_url(blocked).is_err(),
                "delay URL '{blocked}' must be rejected"
            );
        }
    }

    #[test]
    fn provider_path_is_strictly_restricted_under_providers_subdir() {
        assert_eq!(
            validate_provider_path("./providers/rules/direct.yaml", "rule-providers", "ok")
                .unwrap(),
            "providers/rules/direct.yaml"
        );
        assert_eq!(
            validate_provider_path("providers/sub.yaml", "proxy-providers", "ok").unwrap(),
            "providers/sub.yaml"
        );

        for rejected in [
            "",
            "Country.mmdb",
            "geoip.dat",
            "geosite.dat",
            "config.yaml",
            "meow.pid",
            "./Country.mmdb",
            "./rules/direct.yaml",
            "rules/direct.yaml",
            "providers",
            "providers/",
            "Providers/sub.yaml",
            "providers/../Country.mmdb",
            "providers/sub/../../etc/passwd",
            "providers/.hidden",
            "/etc/passwd",
            "~/providers/sub.yaml",
            "providers\\sub.yaml",
        ] {
            assert!(
                validate_provider_path(rejected, "rule-providers", "p").is_err(),
                "provider path '{rejected}' must be rejected"
            );
        }
    }

    #[test]
    fn proxy_validation_blocks_top_level_and_nested_file_reads_and_external_plugins() {
        let valid_proxies = [
            json!({
                "name": "ws-vless",
                "type": "vless",
                "server": "example.com",
                "port": 443,
                "client-fingerprint": "chrome",
                "ws-opts": { "path": "/ws", "headers": { "Host": "example.com" } }
            }),
            json!({
                "name": "wg",
                "type": "wireguard",
                "server": "example.com",
                "port": 51820,
                "private-key": "/AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="
            }),
            json!({
                "name": "ss-inline-pem",
                "type": "ss",
                "plugin": "gost-plugin",
                "plugin-opts": {
                    "certificate": "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----"
                }
            }),
        ];
        for (i, p) in valid_proxies.iter().enumerate() {
            assert!(
                validate_proxy_entry(p, i).is_ok(),
                "valid proxy {i} rejected: {p}"
            );
        }

        let bad_proxies = [
            json!({"name": "p1", "type": "trojan", "ca": "/etc/ssl/cert.pem"}),
            json!({"name": "p2", "type": "hysteria2", "ca-file": "/etc/passwd"}),
            json!({"name": "p3", "type": "ssh", "private-key": "/var/root/.ssh/id_rsa"}),
            json!({"name": "p4", "type": "ssh", "private_key": "/var/root/.ssh/id_rsa"}),
            json!({"name": "p5", "type": "tls", "certificate": "./cert.pem"}),
            json!({"name": "p6", "type": "ss", "plugin": "/tmp/evil.sh"}),
            json!({"name": "p7", "type": "ss", "allow-external-plugin": true}),
            json!({"name": "p8", "type": "vless", "fingerprint": "/etc/passwd"}),
            json!({"name": "p9", "type": "vless", "tls": { "cert": "/etc/ssl/cert.pem" }}),
            json!({"name": "p10", "type": "vless", "nested": { "key_file": "/etc/secret" }}),
            json!({"name": "p11", "type": "ss", "plugin": "v2ray-plugin", "plugin-opts": "tls;ca=/etc/passwd"}),
            json!({"name": "p12", "type": "ss", "plugin": "v2ray-plugin", "plugin-opts": "allow-external-plugin=true"}),
            json!({"name": "p13", "type": "wireguard", "private-key": "/etc/passwd"}),
            json!({"name": "p14", "type": "wireguard", "peers": [{"ca-file": "/etc/passwd"}]}),
        ];
        for (i, p) in bad_proxies.iter().enumerate() {
            assert!(
                validate_proxy_entry(p, i).is_err(),
                "malicious proxy {i} must be rejected: {p}"
            );
        }
    }

    #[test]
    fn canonical_privileged_config_rejects_duplicate_yaml_keys_and_enforces_tun_dns_allowlists() {
        assert!(
            verify_and_canonicalize_privileged_config("mixed-port: 7890\nmixed-port: 80\n")
                .is_err(),
            "duplicate top-level YAML key must be rejected"
        );
        assert!(
            verify_and_canonicalize_privileged_config("tun:\n  enable: false\n  enable: true\n")
                .is_err(),
            "duplicate nested YAML key must be rejected"
        );
        assert!(
            verify_and_canonicalize_privileged_config(
                "tun:\n  enable: true\n  post-up: /tmp/pwn.sh\n"
            )
            .is_err(),
            "unlisted tun subkey must be rejected"
        );
        assert!(
            verify_and_canonicalize_privileged_config(
                "dns:\n  enable: true\n  hosts-file: /etc/passwd\n"
            )
            .is_err(),
            "unlisted dns subkey must be rejected"
        );
        assert!(
            verify_and_canonicalize_privileged_config(
                "proxy-groups:\n  - name: Auto\n    type: url-test\n    url: http://169.254.169.254/latest/meta-data/\n"
            )
            .is_err(),
            "proxy-group SSRF URL must be rejected"
        );
        assert!(
            verify_and_canonicalize_privileged_config(
                "proxy-providers:\n  p:\n    type: http\n    url: https://example.com/p.yaml\n    health-check:\n      url: http://127.0.0.1:8080/\n"
            )
            .is_err(),
            "provider health-check SSRF URL must be rejected"
        );

        let verified = verify_and_canonicalize_privileged_config(
            r#"
mixed-port: 7890
mode: Rule
log-level: Warning
tun:
  enable: true
  stack: system
  auto-route: true
  dns-hijack:
    - any:53
rule-providers:
  direct:
    type: http
    url: https://example.com/direct.yaml
    path: ./providers/rules/direct.yaml
"#,
        )
        .expect("valid privileged config should pass and canonicalize");

        assert_eq!(verified.mixed_port, Some(7890));
        assert!(verified.tun_enabled);
        assert_eq!(verified.provider_paths, vec!["providers/rules/direct.yaml"]);
        let reparsed = parse_yaml_no_duplicate_keys(&verified.canonical_yaml).unwrap();
        assert_eq!(reparsed["mode"], "rule");
        assert_eq!(reparsed["log-level"], "warning");
        assert_eq!(
            reparsed["rule-providers"]["direct"]["path"],
            "providers/rules/direct.yaml"
        );
        assert!(
            !verified.canonical_yaml.contains('&') && !verified.canonical_yaml.contains('*'),
            "canonical YAML should be flat without anchors/aliases"
        );

        let anchored = verify_and_canonicalize_privileged_config(
            r#"
mixed-port: &p 7890
dns:
  enable: true
  nameserver: &ns
    - https://223.5.5.5/dns-query
  fallback: *ns
"#,
        )
        .expect("anchored valid YAML should canonicalize cleanly");
        assert!(!anchored.canonical_yaml.contains("&ns"));
        assert!(!anchored.canonical_yaml.contains("*ns"));
        let anchored_reparsed = parse_yaml_no_duplicate_keys(&anchored.canonical_yaml).unwrap();
        assert_eq!(
            anchored_reparsed["dns"]["fallback"],
            json!(["https://223.5.5.5/dns-query"])
        );

        for bad_provider in [
            "rule-providers:\n  Country.mmdb:\n    type: http\n    url: https://example.com/a\n",
            "proxy-providers:\n  ok:\n    type: http\n    url: https://example.com/p\n    override:\n      ca-file: /etc/passwd\n",
            "proxy-providers:\n  ok:\n    type: file\n    path: providers/local.yaml\n    ca: /etc/passwd\n",
        ] {
            assert!(
                verify_and_canonicalize_privileged_config(bad_provider).is_err(),
                "bad provider config must be rejected: {bad_provider}"
            );
        }

        let mixed_providers = json!({
            "good": { "type": "http", "url": "https://example.com/a.yaml", "path": "./providers/a.yaml" },
            "ssrf": { "type": "http", "url": "http://127.0.0.1:8080/a.yaml", "path": "providers/b.yaml" },
            "escape": { "type": "http", "url": "https://example.com/c.yaml", "path": "Country.mmdb" }
        });
        let sanitized_providers =
            sanitize_providers_section(&mixed_providers, "rule-providers").unwrap();
        assert_eq!(sanitized_providers.len(), 1);
        assert_eq!(sanitized_providers["good"]["path"], "providers/a.yaml");

        let mixed_proxies = json!([
            { "name": "ok", "type": "ss", "plugin": "obfs" },
            { "name": "bad", "type": "ss", "plugin": "/tmp/evil.sh" }
        ]);
        let sanitized_proxies = sanitize_proxies_array(&mixed_proxies);
        assert_eq!(sanitized_proxies.len(), 1);
        assert_eq!(sanitized_proxies[0]["name"], "ok");
    }
}
