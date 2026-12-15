//! Pure `/etc/hosts` parser, wildcard-shadowing matcher, and effective bypass merger.
//!
//! Zero filesystem or OS dependencies: production callers read `/etc/hosts` and pass its text
//! here, while unit tests inject synthetic hosts content directly.

use std::collections::{BTreeMap, HashSet};
use std::net::IpAddr;

/// Maximum custom hostnames extracted from `/etc/hosts` for top-of-rules `DOMAIN,<host>,DIRECT`
/// injection and automatic macOS system-proxy bypass merging.
pub const MAX_SYSTEM_HOSTS_ROUTING_DOMAINS: usize = 256;

/// Maximum distinct hostnames retained from `/etc/hosts` for subscription YAML `hosts:` override
/// resolution (bounds memory on pathological hosts files).
pub const MAX_SYSTEM_HOSTS_PARSED_ENTRIES: usize = 4096;

/// Maximum distinct IP addresses retained per hostname in [`SystemHostsSnapshot::entries`].
pub const MAX_SYSTEM_HOSTS_IPS_PER_HOST: usize = 64;

/// Maximum UTF-8 byte length for a valid hostname token (RFC 1035 / `meow` hosts limit).
const MAX_HOSTNAME_LEN: usize = 253;

/// Standard macOS/POSIX loopback and broadcast host aliases excluded from auto-injected routing
/// rules and system-proxy bypass merging.
const SYSTEM_DEFAULT_HOSTS: &[&str] = &[
    "localhost",
    "localhost.localdomain",
    "localhost4",
    "localhost4.localdomain4",
    "localhost6",
    "localhost6.localdomain6",
    "broadcasthost",
    "ip6-localhost",
    "ip6-loopback",
    "ip6-localnet",
    "ip6-mcastprefix",
    "ip6-allnodes",
    "ip6-allrouters",
    "ip6-allhosts",
];

/// Parsed view of `/etc/hosts` split into:
/// - `entries`: non-unspecified IP mappings used to override colliding/wildcard-shadowed keys in
///   a subscription's YAML `hosts:` mapping.
/// - `routing_domains`: bounded custom domains (excluding system defaults and `0.0.0.0`/`::`
///   adblock blackholes) used for top-of-`rules` `DIRECT` injection and system-proxy bypass merge.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SystemHostsSnapshot {
    pub entries: BTreeMap<String, Vec<String>>,
    pub routing_domains: Vec<String>,
}

impl SystemHostsSnapshot {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty() && self.routing_domains.is_empty()
    }

    /// Generates highest-priority `DOMAIN,<host>,DIRECT` rules for custom `/etc/hosts` domains.
    #[must_use]
    pub fn direct_rules(&self) -> Vec<String> {
        self.routing_domains
            .iter()
            .map(|host| format!("DOMAIN,{host},DIRECT"))
            .collect()
    }
}

#[must_use]
pub fn is_system_default_host(host: &str) -> bool {
    let lower = host.trim().trim_end_matches('.').to_ascii_lowercase();
    SYSTEM_DEFAULT_HOSTS.contains(&lower.as_str())
}

#[must_use]
fn is_valid_hosts_label(label: &str) -> bool {
    let bytes = label.as_bytes();
    (1..=63).contains(&bytes.len())
        && bytes[0] != b'-'
        && bytes[bytes.len() - 1] != b'-'
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'-' || *b == b'_')
}

#[must_use]
fn normalize_system_hosts_domain(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('.');
    if trimmed.is_empty() || trimmed.len() > MAX_HOSTNAME_LEN || trimmed.starts_with('-') {
        return None;
    }
    if trimmed.parse::<IpAddr>().is_ok() {
        return None;
    }
    if !trimmed.split('.').all(is_valid_hosts_label) {
        return None;
    }
    Some(trimmed.to_ascii_lowercase())
}

/// Parses `/etc/hosts` text into a bounded [`SystemHostsSnapshot`].
///
/// Entries pointing to unspecified blackhole addresses (`0.0.0.0` / `::`, commonly used by large
/// SwitchHosts adblock lists) are skipped immediately without allocating so they never bloat
/// runtime rules, `networksetup` CLI arguments, or starve real entries later in the file.
#[must_use]
pub fn parse_system_hosts(content: &str) -> SystemHostsSnapshot {
    let mut entries: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut routing_domains: Vec<String> = Vec::new();
    let mut routing_seen: HashSet<String> = HashSet::new();

    for raw_line in content.lines() {
        let without_comment = raw_line.split('#').next().unwrap_or("");
        let mut tokens = without_comment.split_whitespace();
        let Some(ip_token) = tokens.next() else {
            continue;
        };
        let Ok(ip) = ip_token.parse::<IpAddr>() else {
            continue;
        };
        if ip.is_unspecified() {
            continue;
        }
        let ip_canonical = ip.to_string();

        for host_token in tokens {
            let Some(host) = normalize_system_hosts_domain(host_token) else {
                continue;
            };

            if let Some(ips) = entries.get_mut(&host) {
                if ips.len() < MAX_SYSTEM_HOSTS_IPS_PER_HOST && !ips.contains(&ip_canonical) {
                    ips.push(ip_canonical.clone());
                }
            } else if entries.len() < MAX_SYSTEM_HOSTS_PARSED_ENTRIES {
                entries.insert(host.clone(), vec![ip_canonical.clone()]);
            }

            if routing_domains.len() < MAX_SYSTEM_HOSTS_ROUTING_DOMAINS
                && !is_system_default_host(&host)
                && routing_seen.insert(host.clone())
            {
                routing_domains.push(host);
            }
        }
    }

    SystemHostsSnapshot {
        entries,
        routing_domains,
    }
}

/// Merges user-configured `system_proxy_bypass` entries with valid custom `/etc/hosts` domains
/// for macOS `networksetup -setproxybypassdomains`, preserving user entry order and deduplicating
/// ASCII case-insensitively without mutating the user's editable list.
#[must_use]
pub fn merge_effective_system_proxy_bypass(
    user_bypass: &[String],
    hosts_domains: &[String],
) -> Vec<String> {
    let mut out = Vec::with_capacity(user_bypass.len() + hosts_domains.len());
    let mut seen = HashSet::with_capacity(user_bypass.len() + hosts_domains.len());
    for entry in user_bypass.iter().chain(hosts_domains.iter()) {
        let trimmed = entry.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('-')
            || trimmed.eq_ignore_ascii_case("empty")
            || trimmed
                .chars()
                .any(|c| c == '\0' || c.is_control() || c.is_whitespace())
        {
            continue;
        }
        if seen.insert(trimmed.to_ascii_lowercase()) {
            out.push(trimmed.to_string());
        }
    }
    out
}

/// Returns `true` when a subscription YAML `hosts:` key pattern matches (or would shadow) `domain`.
///
/// Handles exact matches (case-insensitive), `+.suffix` (root + subdomains), `.suffix` and
/// `*.suffix` (subdomains), and general `*` glob patterns in linear time.
#[must_use]
pub fn hosts_pattern_matches_domain(pattern: &str, domain: &str) -> bool {
    let pat = pattern.trim().trim_end_matches('.').to_ascii_lowercase();
    let dom = domain.trim().trim_end_matches('.').to_ascii_lowercase();
    if pat.is_empty() || dom.is_empty() {
        return false;
    }
    if pat == dom {
        return true;
    }
    if let Some(suffix) = pat.strip_prefix("+.") {
        return dom == suffix
            || (dom.len() > suffix.len()
                && dom.ends_with(suffix)
                && dom.as_bytes()[dom.len() - suffix.len() - 1] == b'.');
    }
    if let Some(suffix) = pat.strip_prefix("*.") {
        return dom.len() > suffix.len()
            && dom.ends_with(suffix)
            && dom.as_bytes()[dom.len() - suffix.len() - 1] == b'.';
    }
    if let Some(suffix) = pat.strip_prefix('.') {
        return dom.len() > suffix.len()
            && dom.ends_with(suffix)
            && dom.as_bytes()[dom.len() - suffix.len() - 1] == b'.';
    }
    if pat.contains('*') {
        return wildcard_match_ascii(pat.as_bytes(), dom.as_bytes());
    }
    false
}

/// Linear-time two-pointer wildcard matcher (`*` matches 0+ bytes).
fn wildcard_match_ascii(pat: &[u8], text: &[u8]) -> bool {
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut match_ti = 0usize;

    while ti < text.len() {
        if pi < pat.len() && pat[pi] == text[ti] {
            pi += 1;
            ti += 1;
        } else if pi < pat.len() && pat[pi] == b'*' {
            star_pi = Some(pi);
            match_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            match_ti += 1;
            ti = match_ti;
        } else {
            return false;
        }
    }
    while pi < pat.len() && pat[pi] == b'*' {
        pi += 1;
    }
    pi == pat.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_system_hosts_filters_defaults_blackholes_and_preserves_custom_entries() {
        let raw = r#"
# macOS default hosts
127.0.0.1   localhost localhost.localdomain
255.255.255.255 broadcasthost
::1         localhost ip6-localhost ip6-loopback
fe80::1%lo0 localhost

# adblock blackholes must be skipped
0.0.0.0     ads.tracker.test
::          ads6.tracker.test

# valid custom entries (including mixed case, multiple hosts per line, multi-IP, single-label)
127.0.0.1   Api.Dev.Test api.dev.test. devbox # inline comment
::1         api.dev.test
10.0.0.8    staging.corp.test

# malformed or flag-like tokens must be ignored
127.0.0.1   -badflag bad,comma.test 127.0.0.2
not-an-ip   ignored.test
"#;
        let snap = parse_system_hosts(raw);

        assert_eq!(
            snap.entries.get("api.dev.test"),
            Some(&vec!["127.0.0.1".to_string(), "::1".to_string()])
        );
        assert_eq!(
            snap.entries.get("devbox"),
            Some(&vec!["127.0.0.1".to_string()])
        );
        assert_eq!(
            snap.entries.get("staging.corp.test"),
            Some(&vec!["10.0.0.8".to_string()])
        );
        assert!(snap.entries.contains_key("localhost"));
        assert!(!snap.entries.contains_key("ads.tracker.test"));
        assert!(!snap.entries.contains_key("ads6.tracker.test"));
        assert!(!snap.entries.contains_key("-badflag"));
        assert!(!snap.entries.contains_key("bad,comma.test"));
        assert!(!snap.entries.contains_key("ignored.test"));

        assert_eq!(
            snap.routing_domains,
            vec!["api.dev.test", "devbox", "staging.corp.test"]
        );
        assert_eq!(
            snap.direct_rules(),
            vec![
                "DOMAIN,api.dev.test,DIRECT",
                "DOMAIN,devbox,DIRECT",
                "DOMAIN,staging.corp.test,DIRECT",
            ]
        );
    }

    #[test]
    fn parse_system_hosts_survives_50k_switchhosts_blackholes_and_enforces_routing_cap() {
        let mut raw = String::with_capacity(2 * 1024 * 1024);
        for i in 0..50_000 {
            if i % 2 == 0 {
                raw.push_str(&format!("0.0.0.0 ad-{i}.tracker.invalid\n"));
            } else {
                raw.push_str(&format!(":: ad-{i}.tracker.invalid\n"));
            }
        }
        for i in 0..(MAX_SYSTEM_HOSTS_ROUTING_DOMAINS + 40) {
            raw.push_str(&format!("127.0.0.1 svc-{i}.dev.test\n"));
        }

        let snap = parse_system_hosts(&raw);
        assert_eq!(snap.routing_domains.len(), MAX_SYSTEM_HOSTS_ROUTING_DOMAINS);
        assert_eq!(snap.routing_domains[0], "svc-0.dev.test");
        assert_eq!(
            snap.routing_domains[MAX_SYSTEM_HOSTS_ROUTING_DOMAINS - 1],
            format!("svc-{}.dev.test", MAX_SYSTEM_HOSTS_ROUTING_DOMAINS - 1)
        );
        assert!(!snap.entries.contains_key("ad-0.tracker.invalid"));
        assert!(snap.entries.contains_key("svc-0.dev.test"));
    }

    #[test]
    fn merge_effective_bypass_dedups_and_preserves_user_order_without_mutating_input() {
        let user = vec![
            "127.0.0.1".to_string(),
            "LocalHost".to_string(),
            "corp.test".to_string(),
        ];
        let hosts = vec![
            "CORP.TEST".to_string(),
            "api.dev.test".to_string(),
            "db.dev.test".to_string(),
        ];
        let merged = merge_effective_system_proxy_bypass(&user, &hosts);
        assert_eq!(
            merged,
            vec![
                "127.0.0.1",
                "LocalHost",
                "corp.test",
                "api.dev.test",
                "db.dev.test"
            ]
        );
        // macOS `networksetup -setproxybypassdomains <svc> Empty` clears all bypass domains;
        // never emit literal "Empty" / "empty" from either user settings or `/etc/hosts`.
        let merged_empty = merge_effective_system_proxy_bypass(
            &["Empty".into(), "127.0.0.1".into()],
            &["empty".into(), "api.dev.test".into()],
        );
        assert_eq!(merged_empty, vec!["127.0.0.1", "api.dev.test"]);
    }

    #[test]
    fn hosts_pattern_matching_covers_exact_wildcards_and_globs() {
        assert!(hosts_pattern_matches_domain(
            "Api.Example.Test",
            "api.example.test"
        ));
        assert!(hosts_pattern_matches_domain(
            "*.example.test",
            "api.example.test"
        ));
        assert!(hosts_pattern_matches_domain(
            "*.example.test",
            "a.b.example.test"
        ));
        assert!(!hosts_pattern_matches_domain(
            "*.example.test",
            "example.test"
        ));
        assert!(!hosts_pattern_matches_domain(
            "*.example.test",
            "notexample.test"
        ));
        assert!(hosts_pattern_matches_domain(
            "+.example.test",
            "example.test"
        ));
        assert!(hosts_pattern_matches_domain(
            "+.example.test",
            "api.example.test"
        ));
        assert!(!hosts_pattern_matches_domain(
            "+.example.test",
            "notexample.test"
        ));
        assert!(hosts_pattern_matches_domain(
            ".example.test",
            "api.example.test"
        ));
        assert!(!hosts_pattern_matches_domain(
            ".example.test",
            "example.test"
        ));
        assert!(hosts_pattern_matches_domain("api.*.test", "api.dev.test"));
        assert!(!hosts_pattern_matches_domain("api.*.test", "web.dev.test"));
    }
}
