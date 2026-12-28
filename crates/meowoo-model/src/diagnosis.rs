use crate::settings::lowercase_ascii;
use crate::system_hosts::{is_subdomain, valid_host};
use crate::{DnsQueryAnswer, RuleEntry};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SiteResult {
    Http(u16),
    Timeout,
    #[default]
    Unreachable,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SiteDiagnosis {
    pub request: u64,
    pub domain: String,
    pub dns: Option<DnsQueryAnswer>,
    pub result: SiteResult,
    pub elapsed_ms: u64,
    pub rule: Option<String>,
    pub chains: Vec<String>,
}

#[must_use]
pub fn hostname(input: &str) -> Option<String> {
    let input = input.trim();
    let raw = input.strip_suffix('.').unwrap_or(input);
    let (_, last) = raw.rsplit_once('.')?;
    (valid_host(raw, false)
        && last.bytes().any(|c| c.is_ascii_alphabetic())
        && !last.starts_with("0x")
        && !last.starts_with("0X"))
    .then(|| raw.to_ascii_lowercase())
}

#[must_use]
pub fn preview_rule<'a>(domain: &str, rules: &'a [RuleEntry]) -> Option<(&'a RuleEntry, bool)> {
    let host = domain.trim_end_matches('.');
    let mut lowercase = None;
    let mut uncertain = false;
    for r in rules.iter().filter(|r| !r.extra.disabled) {
        let pattern = r.payload.trim().trim_end_matches('.');
        let kind = |name| crate::rule_overlay::kind_matches(&r.rule_type, name);
        let hit = if kind("domainsuffix") {
            is_subdomain(host, pattern) || host.eq_ignore_ascii_case(pattern)
        } else if kind("domain") {
            host.eq_ignore_ascii_case(pattern)
        } else if kind("domainkeyword") {
            lowercase
                .get_or_insert_with(|| lowercase_ascii(host))
                .contains(lowercase_ascii(pattern).as_ref())
        } else if kind("match") || kind("final") {
            true
        } else {
            uncertain = true;
            false
        };
        if hit {
            return Some((r, uncertain));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AppState, BackendEvent};

    #[test]
    fn host_only_and_honest_route_preview() {
        assert_eq!(hostname(" Test.Example. ").as_deref(), Some("test.example"));
        for bad in [
            "sub.example/p?a=1",
            "a@b.net",
            "evil.example:123",
            "a..test",
            "127.0.0.1",
            "127.1",
            "127.0x01",
            "example.test..",
            "-a.example",
            "a.b\nc.d",
        ] {
            assert_eq!(hostname(bad), None);
        }
        let rules = [
            RuleEntry {
                rule_type: "DOMAIN-SUFFIX".into(),
                payload: "example.test".into(),
                ..Default::default()
            },
            RuleEntry {
                rule_type: "RuleSet".into(),
                ..Default::default()
            },
            RuleEntry {
                rule_type: "Match".into(),
                ..Default::default()
            },
        ];
        assert_eq!(
            preview_rule("A.example.test", &rules),
            Some((&rules[0], false))
        );
        assert_eq!(
            preview_rule("noexample.test", &rules),
            Some((&rules[2], true))
        );
    }

    #[test]
    fn preview_keeps_disabled_unknown_and_keyword_rules_distinct() {
        let rule = |kind: &str, pattern: &str| RuleEntry {
            rule_type: kind.into(),
            payload: pattern.into(),
            ..Default::default()
        };
        let mut rules = [
            rule("Unknown", ""),
            rule("Do-Main-SUFFIX", " EXAMPLE. "),
            rule("domain_keyword", "foo"),
            rule("DOMAIN-KEYWORD", " Foo. "),
            rule("FINAL", ""),
        ];
        rules[0].extra.disabled = true;
        assert_eq!(preview_rule("x.Example.", &rules), Some((&rules[1], false)));
        assert_eq!(preview_rule("noEXAMPLE", &rules), Some((&rules[4], true)));
        assert_eq!(preview_rule("中文FOObar", &rules), Some((&rules[3], true)));
        assert_eq!(preview_rule("中文FOObar", &rules[..3]), None);
    }

    #[test]
    fn previous_exit_never_crosses_route_or_retry() {
        let mut s = AppState::default();
        let result = |request| BackendEvent::ExitIp {
            request,
            ip: Some("192.0.2.5".into()),
            country: Some("JP".into()),
            location: None,
            checked_at: 40,
        };
        s.apply_event(BackendEvent::ExitChecking(1));
        s.apply_event(result(1));
        assert!(s.exit_ip.is_some());
        s.apply_event(BackendEvent::ExitChecking(2));
        assert!(s.exit_ip.is_none());
        s.apply_event(BackendEvent::ExitChecking(3));
        s.apply_event(result(2));
        assert!(s.exit_pending && s.exit_ip.is_none());
        s.apply_event(BackendEvent::Subscriptions(Vec::new(), Some("next".into())));
        s.apply_event(result(3));
        assert!(!s.exit_pending && s.exit_ip.is_none());
        s.apply_event(BackendEvent::ExitChecking(4));
        s.apply_event(BackendEvent::ExitIp {
            request: 4,
            ip: None,
            country: None,
            location: None,
            checked_at: 50,
        });
        assert!(s.exit_failed && !s.exit_pending && s.exit_ip.is_none());
    }

    #[test]
    fn keyword_search_reuses_normalized_host_without_changing_uncertainty() {
        assert_eq!(hostname("example.0XAb"), None);
        assert_eq!(hostname("EXAMPLE.X0."), Some("example.x0".into()));
        let rules = ["absent", "mixed", "OTHER"].map(|pattern| RuleEntry {
            rule_type: "DOMAIN-KEYWORD".into(),
            payload: pattern.into(),
            ..Default::default()
        });
        assert_eq!(preview_rule("MiXeD.Host", &rules), Some((&rules[1], false)));
        assert_eq!(
            preview_rule("another.host", &rules),
            Some((&rules[2], false))
        );
    }
}
