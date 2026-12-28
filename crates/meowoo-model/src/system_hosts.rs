//! Pure `/etc/hosts` parser, wildcard-shadowing matcher, and effective bypass merger.
//!
//! Zero filesystem or OS dependencies: production callers read `/etc/hosts` and pass its text
//! here, while unit tests inject synthetic hosts content directly.

use std::collections::BTreeMap;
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

// Every non-default routing domain fits in entries, so the map also deduplicates the prefix.
const _: () = assert!(
    MAX_SYSTEM_HOSTS_PARSED_ENTRIES
        >= MAX_SYSTEM_HOSTS_ROUTING_DOMAINS + SYSTEM_DEFAULT_HOSTS.len()
);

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
    let host = host.trim().trim_end_matches('.');
    SYSTEM_DEFAULT_HOSTS
        .iter()
        .any(|name| host.eq_ignore_ascii_case(name))
}

pub(crate) fn valid_host(host: &str, allow_underscore: bool) -> bool {
    host.len() <= MAX_HOSTNAME_LEN
        && host.parse::<IpAddr>().is_err()
        && host.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label.bytes().all(|b| {
                    b.is_ascii_alphanumeric() || b == b'-' || (allow_underscore && b == b'_')
                })
        })
}

/// Parses `/etc/hosts` text into a bounded [`SystemHostsSnapshot`].
///
/// Entries pointing to unspecified blackhole addresses (`0.0.0.0` / `::`, commonly used by large
/// SwitchHosts adblock lists) are skipped immediately without allocating so they never bloat
/// runtime rules, `networksetup` CLI arguments, or starve real entries later in the file.
#[must_use]
pub fn parse_system_hosts(content: &str) -> SystemHostsSnapshot {
    use std::collections::btree_map::Entry;

    let mut hosts = SystemHostsSnapshot::default();
    for line in content.lines() {
        let Some((address, aliases)) = line.trim_start().split_once(char::is_whitespace) else {
            continue;
        };
        if matches!(address, "0.0.0.0" | "::") {
            continue;
        }
        let Ok(ip) = address.parse::<IpAddr>() else {
            continue;
        };
        if ip.is_unspecified() {
            continue;
        }
        let aliases = aliases.split('#').next().unwrap_or_default();
        let ip = ip.to_string();
        for host in aliases
            .split_whitespace()
            .map(|v| v.trim_end_matches('.'))
            .filter(|v| valid_host(v, true))
        {
            let full = hosts.entries.len() >= MAX_SYSTEM_HOSTS_PARSED_ENTRIES;
            let ips = match hosts.entries.entry(host.to_ascii_lowercase()) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(_) if full => continue,
                Entry::Vacant(entry) => {
                    let domain = entry.key();
                    if hosts.routing_domains.len() < MAX_SYSTEM_HOSTS_ROUTING_DOMAINS
                        && !SYSTEM_DEFAULT_HOSTS.contains(&domain.as_str())
                    {
                        hosts.routing_domains.push(domain.clone());
                    }
                    entry.insert(Vec::with_capacity(1))
                }
            };
            if ips.len() < MAX_SYSTEM_HOSTS_IPS_PER_HOST && !ips.contains(&ip) {
                ips.push(ip.clone());
            }
        }
    }
    hosts
}

/// Merges user-configured `system_proxy_bypass` entries with valid custom `/etc/hosts` domains
/// for macOS `networksetup -setproxybypassdomains`, preserving user entry order and deduplicating
/// ASCII case-insensitively without mutating the user's editable list.
#[must_use]
pub fn merge_effective_system_proxy_bypass(
    user_bypass: &[String],
    hosts_domains: &[String],
) -> Vec<String> {
    let entries = user_bypass
        .iter()
        .chain(hosts_domains)
        .map(|entry| entry.trim());
    crate::settings::bypass_entries(entries, None)
        .filter_map(Result::ok)
        .map(str::to_owned)
        .collect()
}

pub(crate) fn is_subdomain(host: &str, suffix: &str) -> bool {
    host.len() > suffix.len()
        && host.as_bytes()[host.len() - suffix.len() - 1] == b'.'
        && host.as_bytes()[host.len() - suffix.len()..].eq_ignore_ascii_case(suffix.as_bytes())
}

/// Returns `true` when a subscription YAML `hosts:` key pattern matches (or would shadow) `domain`.
///
/// Handles exact matches (case-insensitive), `+.suffix` (root + subdomains), `.suffix` and
/// `*.suffix` (subdomains), and general `*` glob patterns in linear time.
#[must_use]
pub fn hosts_pattern_matches_domain(pattern: &str, domain: &str) -> bool {
    let pat = pattern.trim().trim_end_matches('.');
    let dom = domain.trim().trim_end_matches('.');
    if pat.is_empty() || dom.is_empty() {
        return false;
    }
    if pat.eq_ignore_ascii_case(dom) {
        return true;
    }
    if let Some(suffix) = pat.strip_prefix("+.") {
        return dom.eq_ignore_ascii_case(suffix) || is_subdomain(dom, suffix);
    }
    if let Some(suffix) = pat.strip_prefix("*.").or_else(|| pat.strip_prefix('.')) {
        return is_subdomain(dom, suffix);
    }
    pat.contains('*') && wildcard_match_ascii(pat.as_bytes(), dom.as_bytes())
}

/// Linear-time two-pointer wildcard matcher (`*` matches 0+ bytes).
fn wildcard_match_ascii(mut pat: &[u8], mut text: &[u8]) -> bool {
    let mut retry = None;
    while let Some((&byte, tail)) = text.split_first() {
        match pat.split_first() {
            Some((p, rest)) if p.eq_ignore_ascii_case(&byte) => {
                pat = rest;
                text = tail;
            }
            Some((b'*', rest)) => {
                pat = rest;
                retry = Some((rest, tail));
            }
            _ => {
                let Some(next) = retry else { return false };
                (pat, text) = next;
                retry = text.get(1..).map(|tail| (pat, tail));
            }
        }
    }
    pat.iter().all(|&byte| byte == b'*')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_aliases_are_exact_after_normalization_and_never_get_direct_rules() {
        for alias in [" LoCaLhOsT. ", "IP6-LoopBack..", "LocalHost6.LocalDomain6."] {
            assert!(is_system_default_host(alias), "{alias}");
        }
        for custom in ["localhost.dev", "dev.localhost", "ip6-loopback-test"] {
            assert!(!is_system_default_host(custom), "{custom}");
        }
        let hosts = parse_system_hosts(
            "::1 LoCaLhOsT. IP6-LoopBack.. LocalHost6.LocalDomain6. dev.localhost",
        );
        assert_eq!(hosts.entries.len(), 4);
        assert_eq!(hosts.direct_rules(), ["DOMAIN,dev.localhost,DIRECT"]);
    }

    #[test]
    fn empty_normalized_names_never_shadow_hosts_even_with_a_catch_all() {
        for (pattern, domain) in [(" . ", "..."), ("  ", "dev.test"), ("*", " .. ")] {
            assert!(!hosts_pattern_matches_domain(pattern, domain));
        }
        assert!(hosts_pattern_matches_domain("*", " dev.test. "));
    }

    #[test]
    fn full_host_table_still_updates_existing_aliases_without_admitting_new_ones() {
        use std::fmt::Write;
        let mut input = String::from(
            "  ::\tignored\n0.0.0.0 a\n0:0:0:0:0:0:0:0 a\n192.0.2.1#comment ignored\n",
        );
        for i in 0..MAX_SYSTEM_HOSTS_PARSED_ENTRIES {
            writeln!(input, "192.0.2.1\u{3000}h{i}.test").expect("string");
        }
        input.push_str("2001:db8::1 H0.TEST. new.test#comment\n2001:db8::1 h0.test\n");
        let hosts = parse_system_hosts(&input);
        assert_eq!(hosts.entries.len(), MAX_SYSTEM_HOSTS_PARSED_ENTRIES);
        assert!(!hosts.entries.contains_key("new.test"));
        assert_eq!(hosts.entries["h0.test"], ["192.0.2.1", "2001:db8::1"]);
        assert_eq!(hosts.routing_domains[0], "h0.test");
    }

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
    fn hosts_and_diagnostic_names_have_different_label_and_dot_policies() {
        let hosts =
            parse_system_hosts("::1 _svc.test... _SVC.TEST 0x.example single\n::2 _svc.test.");
        assert_eq!(hosts.routing_domains, ["_svc.test", "0x.example", "single"]);
        assert_eq!(hosts.entries["_svc.test"], ["::1", "::2"]);
        for bad in ["_svc.test", "single", "host.test..", "host.0Xbeef"] {
            assert_eq!(crate::diagnosis::hostname(bad), None);
        }
        assert!(hosts_pattern_matches_domain("+.Foo", "x.Ｆ.FOO"));
        assert!(!hosts_pattern_matches_domain(".Foo", "Ｆfoo"));
        assert!(hosts_pattern_matches_domain("Api.*.TeSt.", "API.中文.test"));
        let long = "x".repeat(254);
        assert_eq!(
            merge_effective_system_proxy_bypass(std::slice::from_ref(&long), &[]),
            [long]
        );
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

    #[test]
    fn wildcard_retry_agrees_with_exhaustive_short_globs() {
        fn matches(pattern: &[u8], text: &[u8]) -> bool {
            match pattern {
                [] => text.is_empty(),
                [b'*', rest @ ..] => (0..=text.len()).any(|n| matches(rest, &text[n..])),
                [first, rest @ ..] => text.split_first().is_some_and(|(byte, tail)| {
                    first.eq_ignore_ascii_case(byte) && matches(rest, tail)
                }),
            }
        }
        for n in 0..3usize.pow(5) {
            let pattern = [1, 3, 9, 27, 81].map(|div| b"ab*"[n / div % 3]);
            for mask in 0..32 {
                let text = [1, 2, 4, 8, 16].map(|bit| if mask & bit == 0 { b'A' } else { b'b' });
                for end in 0..=text.len() {
                    assert_eq!(
                        wildcard_match_ascii(&pattern, &text[..end]),
                        matches(&pattern, &text[..end])
                    );
                }
            }
        }
        assert!(!wildcard_match_ascii(b"*a", b"*ba"));
    }
}
