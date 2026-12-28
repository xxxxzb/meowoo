//! Lenient mihomo/meow-api wire types (`#[serde(default)]`, null-tolerant fields, unknown fields ignored).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;

use serde::de::{self, Deserializer, Unexpected, Visitor};
use serde::{Deserialize, Serialize};

use crate::types::LogLevel;

/// Deserializes JSON `null` as `T::default()` while keeping normal deserialization for non-null values.
fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: Deserializer<'de>,
{
    Ok(Option::deserialize(deserializer)?.unwrap_or_default())
}

/// Deserializes a TCP/UDP port from JSON number (`443`), string (`"443"` / `""`), or `null` (`0`).
///
/// `meow-rs` emits numeric ports (`u16`) while mihomo emits string ports (`"443"` or `""`), and
/// either may emit `null` when a port is absent.
fn deserialize_port_lenient<'de, D>(deserializer: D) -> Result<u16, D::Error>
where
    D: Deserializer<'de>,
{
    struct PortVisitor;

    impl Visitor<'_> for PortVisitor {
        type Value = u16;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a TCP/UDP port number, numeric string, empty string, or null")
        }

        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(0)
        }

        fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(0)
        }

        fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
            u16::try_from(v).map_err(|_| E::invalid_value(Unexpected::Unsigned(v), &self))
        }

        fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
            u16::try_from(v).map_err(|_| E::invalid_value(Unexpected::Signed(v), &self))
        }

        fn visit_str<E: de::Error>(self, s: &str) -> Result<Self::Value, E> {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Ok(0);
            }
            trimmed
                .parse::<u16>()
                .map_err(|_| E::invalid_value(Unexpected::Str(s), &self))
        }
    }

    deserializer.deserialize_any(PortVisitor)
}

// Adjacent fields share a type. Parentheses give the wire name, in declaration order.
macro_rules! wire_records {
    ($(
        $(#[$attr:meta])* $name:ident $(: $first:ident $(+ $more:ident)*)? {
            $(
                $($(#[$field_attr:meta])* $field:ident $(($wire:literal))?),+: $ty:ty;
                $(@port $port:ident($key:literal);)*
            )*
        }
    )+) => {
        $(
            $(#[$attr])*
            #[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize $(, $first $(, $more)*)?)]
            #[serde(default)]
            pub struct $name {
                $(
                    $(
                        $(#[$field_attr])*
                        $(#[serde(rename = $wire)])?
                        #[serde(deserialize_with = "deserialize_null_default")]
                        pub $field: $ty,
                    )+
                    $(
                        #[serde(rename = $key, deserialize_with = "deserialize_port_lenient")]
                        pub $port: u16,
                    )*
                )*
            }
        )+

        #[cfg(test)]
        #[test]
        fn every_wire_record_accepts_null_for_all_fields() {
            $(tests::assert_null_record::<$name>(&[
                $($(stringify!($field),)+ $(stringify!($port),)*)*
            ]);)+
        }
    };
}

wire_records! {
    VersionInfo: Eq {
        version: String;
        meta: bool;
        api: Option<String>;
        features: Vec<String>;
    }

    TrafficSample: Copy + Eq {
        up, down, up_total("upTotal"), down_total("downTotal"): u64;
    }

    MemorySample: Copy + Eq {
        inuse, oslimit: u64;
    }

    /// Dual-process physical memory reading in bytes (Meowoo GUI client + supervised `meow` proxy core).
    ProcessMemorySnapshot: Copy + Eq {
        /// Physical memory footprint of the Meowoo GUI process (`None` before first sample).
        client_bytes: Option<u64>;
        /// Physical memory footprint of the supervised `meow` core process (`None` when stopped/unavailable).
        core_bytes: Option<u64>;
    }

    ProxyTrafficTotals: Copy + Eq {
        upload, download: u64;
    }

    StatisticsSnapshot: Eq {
        upload_total("uploadTotal"), download_total("downloadTotal"): u64;
        proxies: BTreeMap<String, ProxyTrafficTotals>;
    }

    DelayHistoryEntry: Eq {
        time: String;
        delay: u16;
    }

    ProxyNode: Eq {
        name, proxy_type("type"): String;
        alive: bool;
        history: Vec<DelayHistoryEntry>;
        udp: bool;
        all: Option<Vec<String>>;
        now: Option<String>;
        fixed, test_url("testUrl"), expected_status("expectedStatus"): Option<Box<str>>;
        delay: Option<u16>;
        provider_name("provider-name"): Box<str>;
        hidden: Option<bool>;
        icon: Option<Box<str>>;
    }

    ProxiesSnapshot: Eq {
        proxies: BTreeMap<String, ProxyNode>;
    }

    ConnectionMetadata: Eq {
        network, conn_type("type"), source_ip("sourceIP"): String;
        destination_ip("destinationIP"): String;
        @port source_port("sourcePort");
        @port destination_port("destinationPort");
        host, dns_mode("dnsMode"), process, process_path("processPath"): String;
        sniff_host("sniffHost"), inbound_name("inboundName"): String;
        @port inbound_port("inboundPort");
    }

    CoreConfigSnapshot: Eq {
        mode, log_level("log-level"): String;
        @port mixed_port("mixed-port");
        @port socks_port("socks-port");
        @port http_port("port");
        allow_lan("allow-lan"): bool;
        bind_address("bind-address"): String;
        ipv6, tun_enable("tun-enable"): bool;
    }

    ConnectionEntry: Eq {
        id: String;
        metadata: ConnectionMetadata;
        upload, download: u64;
        start: String;
        chains: Vec<String>;
        rule, rule_payload("rulePayload"): String;
        /// Client-computed instantaneous download rate (bytes/sec) between polls.
        down_speed: u64;
        /// Client-computed instantaneous upload rate (bytes/sec) between polls.
        up_speed: u64;
    }

    ConnectionsSnapshot: Eq {
        /// The last interval was measured before the queue discarded an intermediate sample.
        rates_sampled("ratesSampled"): bool;
        upload_total("uploadTotal"), download_total("downloadTotal"), memory: u64;
        connections: Vec<ConnectionEntry>;
    }

    RuleExtra: Eq {
        disabled: bool;
        hit_count("hitCount"): u64;
        hit_at("hitAt"): String;
        miss_count("missCount"): u64;
        miss_at("missAt"): String;
    }

    RuleEntry: Eq {
        index: usize;
        rule_type("type"), payload, proxy: String;
        size: i64;
        extra: RuleExtra;
    }

    RulesSnapshot: Eq {
        rules: Vec<RuleEntry>;
    }

    RuleProviderEntry: Eq {
        name, provider_type("type"), behavior, format: String;
        rule_count("ruleCount"): usize;
        updated_at("updatedAt"), vehicle_type("vehicleType"): String;
    }

    RuleProvidersSnapshot: Eq {
        providers: BTreeMap<String, RuleProviderEntry>;
    }

    DnsQueryAnswer {
        name: String;
        answer: Option<String>;
        is_fake_ip: bool;
        source: String;
        elapsed_ms: f64;
        ttl: Option<u64>;
    }

    DnsResultEntry: Eq {
        name: String;
        ips: Vec<String>;
        from_server: Option<String>;
        ttl: u64;
    }

    LogEntry: Eq {
        id: u64;
        timestamp: String;
        level: LogLevel;
        module, message: String;
    }

    /// Runtime capability flags discovered by probing the running core rather than guessing by version.
    CoreCapabilities: Eq {
        statistics, rules_disable, rules_reorder, rules_append, dns_results: bool;
        dns_cache_stats, dns_fakeip_pool_stats: bool;
    }

    DnsCacheStats {
        entries: u64;
        hit_rate_pct: f64;
        fakeip_used, fakeip_capacity: u64;
        fakeip_cidr: String;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DelayStatus {
    Untested,
    Testing,
    Failed,
    Timeout,
    Success(u16),
}

impl ProxyNode {
    #[must_use]
    pub fn is_group(&self) -> bool {
        self.all.is_some()
    }

    #[must_use]
    pub fn is_leaf_node(&self) -> bool {
        !self.is_group()
            && !self.is_builtin()
            && !matches!(self.proxy_type.as_str(), "Direct" | "Reject")
    }

    #[must_use]
    pub fn is_builtin(&self) -> bool {
        matches!(
            self.name.as_str(),
            "DIRECT"
                | "REJECT"
                | "REJECT-DROP"
                | "PASS"
                | "PASS-RULE"
                | "COMPATIBLE"
                | "GLOBAL"
                | "BLOCK"
                | "DNS"
        ) || matches!(
            self.proxy_type.as_str(),
            "RejectDrop" | "Pass" | "PassRule" | "Compatible" | "Rematch" | "Dns"
        )
    }

    fn group_rank(&self) -> u8 {
        match self.proxy_type.as_str() {
            "Selector" => 0,
            "URLTest" => 1,
            "Fallback" => 2,
            _ => 3,
        }
    }

    #[must_use]
    pub fn is_selectable(&self) -> bool {
        self.is_group() && self.group_rank() < 3
    }

    #[must_use]
    pub fn delay_status(&self, testing: bool) -> DelayStatus {
        if testing {
            return DelayStatus::Testing;
        }
        let sample = self.history.last().map(|entry| entry.delay);
        if sample == Some(0) {
            return DelayStatus::Timeout;
        }
        match self.delay.or(sample) {
            None => DelayStatus::Untested,
            Some(0) => DelayStatus::Failed,
            Some(ms) => DelayStatus::Success(ms),
        }
    }

    #[must_use]
    pub fn last_success_time(&self) -> Option<&str> {
        self.history
            .iter()
            .rev()
            .find(|entry| entry.delay > 0)
            .map(|entry| entry.time.as_str())
            .filter(|time| !time.is_empty())
    }

    #[must_use]
    pub fn latest_delay_ms(&self) -> Option<u16> {
        match self.delay_status(false) {
            DelayStatus::Success(ms) => Some(ms),
            _ => None,
        }
    }

    /// Computes observed delay-test pass rate from `history` (`delay > 0` counts as pass).
    ///
    /// Returns `None` for built-in proxies (`DIRECT`, `REJECT`, etc.) or when no delay-test
    /// samples exist yet so callers never fabricate a synthetic stability percentage.
    #[must_use]
    pub fn stability_display(&self) -> Option<String> {
        if self.is_builtin() || self.history.is_empty() {
            return None;
        }
        let total = self.history.len() as u128;
        let ok = self.history.iter().filter(|h| h.delay > 0).count() as u128;
        let min = u128::from(ok > 0);
        let max = 1000 - u128::from(ok < total);
        let tenths = ((ok * 1000 + total / 2) / total).clamp(min, max);
        if tenths.is_multiple_of(10) {
            Some(format!("{}%", tenths / 10))
        } else {
            Some(crate::format::format_tenths(tenths as u64, '%'))
        }
    }
}

impl ProxiesSnapshot {
    pub(crate) fn changes_route(&self, old: &Self) -> bool {
        let mut previous = old.proxies.iter().peekable();
        self.proxies.iter().any(|(key, node)| {
            let prior = previous.next_if(|(k, _)| *k == key);
            node.now.as_ref() != prior.and_then(|(_, p)| p.now.as_ref())
        }) || previous.next().is_some()
    }

    /// Returns visible strategy groups ordered with `Selector`/`URLTest`/`Fallback` first.
    #[must_use]
    pub fn visible_groups(&self) -> Vec<&ProxyNode> {
        let mut groups: Vec<&ProxyNode> = self
            .proxies
            .values()
            .filter(|p| p.is_group() && p.name != "GLOBAL" && !p.hidden.unwrap_or(false))
            .collect();
        groups.sort_by_key(|group| (group.group_rank(), group.name.as_str()));
        groups
    }

    /// [`Self::visible_groups`] with the names in `order` first, in that order; the rest keep
    /// their default order after them, so groups a subscription update adds still show.
    #[must_use]
    pub fn visible_groups_in(&self, order: &[String]) -> Vec<&ProxyNode> {
        let mut groups = self.visible_groups();
        if !order.is_empty() && groups.len() > 1 {
            if groups.len().min(order.len()) <= 8 {
                groups.sort_by_cached_key(|g| {
                    order
                        .iter()
                        .position(|name| *name == g.name)
                        .unwrap_or(usize::MAX)
                });
            } else {
                let mut positions: HashMap<_, _> = groups
                    .iter()
                    .map(|g| (g.name.as_str(), usize::MAX))
                    .collect();
                for (i, name) in order.iter().enumerate().rev() {
                    if let Some(pos) = positions.get_mut(name.as_str()) {
                        *pos = i;
                    }
                }
                groups.sort_by_cached_key(|g| positions[g.name.as_str()]);
            }
        }
        groups
    }

    pub(crate) fn members<'a>(
        &'a self,
        group: &'a ProxyNode,
    ) -> impl Iterator<Item = (&'a str, Option<&'a ProxyNode>)> {
        let names = group.all.as_deref().unwrap_or_default();
        // Limit failed seeks on shuffled groups, retrying each block for ordered runs.
        names.chunks(64).flat_map(move |block| {
            let mut entries = self.proxies.range::<String, _>(..);
            let mut misses = 0;
            block.iter().map(move |name| {
                let node = if block.len() < 16 || misses >= 4 {
                    self.proxies.get(name)
                } else if let Some((key, node)) = entries.next()
                    && key == name
                {
                    misses = 0;
                    Some(node)
                } else {
                    misses += 1;
                    entries = self.proxies.range::<String, _>(name..);
                    entries
                        .next()
                        .and_then(|(key, node)| (key == name).then_some(node))
                };
                (name.as_str(), node)
            })
        })
    }

    /// Counts non-group, non-builtin leaf proxy nodes.
    #[must_use]
    pub fn leaf_node_count(&self) -> usize {
        self.proxies.values().filter(|p| p.is_leaf_node()).count()
    }

    /// Follows `now` links from `start_group` until reaching a leaf node, breaking any cycle.
    #[must_use]
    pub fn resolve_chain(&self, start_group: &str) -> Vec<String> {
        let mut visited = HashSet::new();
        std::iter::successors(Some(start_group), |&name| {
            self.proxies
                .get(name)?
                .now
                .as_deref()
                .filter(|s| !s.is_empty())
        })
        .take_while(|&name| visited.insert(name))
        .map(str::to_owned)
        .collect()
    }
}

impl ConnectionMetadata {
    #[must_use]
    pub fn display_host(&self) -> &str {
        [&self.host, &self.sniff_host, &self.destination_ip]
            .into_iter()
            .find(|value| !value.is_empty())
            .map_or("—", String::as_str)
    }

    #[must_use]
    pub fn display_process(&self) -> &str {
        if !self.process.is_empty() {
            &self.process
        } else {
            "未知进程"
        }
    }
}

impl ConnectionEntry {
    pub(crate) fn update_rates(&mut self, previous: Option<(u64, u64)>) {
        let (up, down) = previous.unwrap_or((self.upload, self.download));
        self.up_speed = self.upload.saturating_sub(up);
        self.down_speed = self.download.saturating_sub(down);
    }

    #[must_use]
    pub fn is_direct(&self) -> bool {
        crate::traffic_stats::classify_chains(&self.chains).0
            == crate::traffic_stats::TrafficCategory::Direct
    }

    #[must_use]
    pub fn display_rule(&self) -> String {
        rule_label(&self.rule, &self.rule_payload)
    }
}

pub(crate) fn rule_label(kind: &str, payload: &str) -> String {
    if payload.is_empty() {
        kind.into()
    } else {
        format!("{kind},{payload}")
    }
}

impl ConnectionsSnapshot {
    #[must_use]
    pub fn byte_totals(&self) -> BTreeMap<String, (u64, u64)> {
        self.connections
            .iter()
            .map(|conn| (conn.id.clone(), (conn.upload, conn.download)))
            .collect()
    }

    pub fn measure_rates(&mut self, previous: &BTreeMap<String, (u64, u64)>) {
        if !self.rates_sampled {
            self.sample_from(|id| previous.get(id).copied());
        }
    }

    pub fn measure_rates_from(&mut self, previous: &Self) {
        if self.rates_sampled {
            return;
        }
        let totals: HashMap<_, _> = previous
            .connections
            .iter()
            .map(|row| (row.id.as_str(), (row.upload, row.download)))
            .collect();
        self.sample_from(|id| totals.get(id).copied());
    }

    fn sample_from(&mut self, get: impl Fn(&str) -> Option<(u64, u64)>) {
        for conn in &mut self.connections {
            conn.update_rates(get(&conn.id));
        }
        self.rates_sampled = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grouped_fields_preserve_wire_names_positions_and_missing_defaults() {
        let traffic: TrafficSample = mini_json::from_str("[1,2,3,4]").unwrap();
        assert_eq!(
            traffic,
            TrafficSample {
                up: 1,
                down: 2,
                up_total: 3,
                down_total: 4
            }
        );
        assert_eq!(
            mini_json::from_str::<TrafficSample>(
                r#"{"downTotal":4,"upTotal":3,"up":1,"down":2,"down_total":99}"#
            )
            .unwrap(),
            traffic
        );
        let node: ProxyNode = mini_json::from_str(
            r#"{"name":"g","type":"Selector","now":"a","fixed":null,"testUrl":"u","expectedStatus":"204","provider-name":"p","icon":"i"}"#
        ).unwrap();
        assert_eq!(
            node,
            ProxyNode {
                name: "g".into(),
                proxy_type: "Selector".into(),
                now: Some("a".into()),
                test_url: Some("u".into()),
                expected_status: Some("204".into()),
                provider_name: "p".into(),
                icon: Some("i".into()),
                ..Default::default()
            }
        );
        let cfg: CoreConfigSnapshot =
            mini_json::from_str(r#"["rule","info",1234,"2345",null,true,"*",false,true]"#).unwrap();
        assert_eq!(
            (cfg.mixed_port, cfg.socks_port, cfg.http_port),
            (1234, 2345, 0)
        );
        assert!(cfg.allow_lan && !cfg.ipv6 && cfg.tun_enable);
        assert_eq!(cfg.bind_address, "*");
    }

    #[test]
    fn compact_proxy_metadata_keeps_empty_missing_and_unicode_distinct() {
        let node: ProxyNode = mini_json::from_str(
            r#"{"fixed":"東京","testUrl":"","expectedStatus":null,"provider-name":"订阅","icon":"猫"}"#
        ).unwrap();
        assert_eq!(node.fixed.as_deref(), Some("東京"));
        assert_eq!(node.test_url.as_deref(), Some(""));
        assert!(node.expected_status.is_none());
        assert_eq!(&*node.provider_name, "订阅");
        assert_eq!(node.icon.as_deref(), Some("猫"));
        assert!(std::mem::size_of::<ProxyNode>() <= 208);
    }

    #[test]
    fn group_member_lookup_matches_map_order_independent_of_gaps_and_duplicates() {
        let snapshot = ProxiesSnapshot {
            proxies: (0..160)
                .map(|i| {
                    (
                        format!("k{i:03}"),
                        ProxyNode {
                            name: format!("alias-{i}"),
                            ..Default::default()
                        },
                    )
                })
                .collect(),
        };
        let mut names = snapshot.proxies.keys().cloned().collect::<Vec<_>>();
        names[4] = "k003".into();
        names[7] = "k007a".into();
        names[9] = "z".into();
        names[12..64].reverse();
        names[128] = "".into();
        for len in [0, 1, 15, 16, 64, 65, 160] {
            let group = ProxyNode {
                all: Some(names[..len].to_vec()),
                ..Default::default()
            };
            let expected = names[..len]
                .iter()
                .map(|name| (name.as_str(), snapshot.proxies.get(name)));
            assert!(snapshot.members(&group).eq(expected));
        }
    }

    #[test]
    fn config_and_metadata_keep_port_aliases_and_distinguish_invalid_values() {
        let config: CoreConfigSnapshot = mini_json::from_str(
            r#"{"mixed-port":" 65535 ","socks-port":0,"port":"443","http-port":1,"log-level":"info","allow-lan":true,"bind-address":"::","tun-enable":true}"#
        ).expect("legacy keys");
        assert_eq!(
            (config.mixed_port, config.socks_port, config.http_port),
            (65535, 0, 443)
        );
        assert_eq!(config.log_level, "info");
        assert_eq!(config.bind_address, "::");
        assert!(config.allow_lan && config.tun_enable);
        for bad in ["-1", "65536", "true", r#""bad""#, "1.5"] {
            let raw = format!(r#"{{"mixed-port":{bad}}}"#);
            assert!(
                mini_json::from_str::<CoreConfigSnapshot>(&raw).is_err(),
                "{raw}"
            );
        }
        let row: ConnectionMetadata = mini_json::from_str(
            r#"{"sourceIP":"v4","destinationIP":"v6","destinationPort":" ","type":"HTTP","processPath":"p","sniffHost":"s","inboundPort":"8080","inboundName":"i","dnsMode":"normal"}"#
        ).expect("metadata");
        assert_eq!(row.display_host(), "s");
        assert_eq!(row.source_ip, "v4");
        assert_eq!(row.destination_ip, "v6");
        assert_eq!(row.destination_port, 0);
        assert_eq!(row.inbound_port, 8080);
        assert_eq!(
            [
                row.conn_type,
                row.process_path,
                row.inbound_name,
                row.dns_mode
            ],
            ["HTTP", "p", "i", "normal"]
        );
    }

    #[test]
    fn visible_groups_in_puts_manual_order_first_and_keeps_new_groups() {
        let mut snap = ProxiesSnapshot::default();
        for (name, ty) in [
            ("节点选择", "Selector"),
            ("流媒体", "Selector"),
            ("自动选择", "URLTest"),
            ("新组", "Selector"),
        ] {
            snap.proxies.insert(
                name.into(),
                ProxyNode {
                    name: name.into(),
                    proxy_type: ty.into(),
                    all: Some(vec!["DIRECT".into()]),
                    ..ProxyNode::default()
                },
            );
        }
        let names = |order: &[String]| -> Vec<String> {
            snap.visible_groups_in(order)
                .iter()
                .map(|g| g.name.clone())
                .collect()
        };
        let default = names(&[]);
        assert_eq!(
            default,
            snap.visible_groups()
                .iter()
                .map(|g| g.name.clone())
                .collect::<Vec<_>>()
        );
        // A stale name is ignored; groups missing from the saved order follow in default order.
        let order = vec!["自动选择".into(), "已删除".into(), "流媒体".into()];
        let ordered = names(&order);
        assert_eq!(&ordered[..2], ["自动选择", "流媒体"]);
        let rest: Vec<&String> = default
            .iter()
            .filter(|n| *n != "自动选择" && *n != "流媒体")
            .collect();
        assert_eq!(ordered[2..].iter().collect::<Vec<_>>(), rest);
    }

    #[test]
    fn group_order_keeps_first_occurrence_and_unlisted_groups_stable() {
        let mut snap = ProxiesSnapshot::default();
        for i in 0..12 {
            let name = format!("g{i:02}");
            snap.proxies.insert(
                name.clone(),
                ProxyNode {
                    name,
                    proxy_type: "Selector".into(),
                    all: Some(vec!["DIRECT".into()]),
                    hidden: Some(i == 3),
                    ..Default::default()
                },
            );
        }
        let mut order = vec!["g08".to_string(), "g03".into(), "g02".into(), "g08".into()];
        for extra in [0, 200] {
            order.extend((0..extra).map(|i| format!("removed{i}")));
            let groups = snap.visible_groups_in(&order);
            assert_eq!(
                groups.iter().map(|g| g.name.as_str()).collect::<Vec<_>>(),
                [
                    "g08", "g02", "g00", "g01", "g04", "g05", "g06", "g07", "g09", "g10", "g11"
                ]
            );
        }
    }

    /// Minimal zero-dependency JSON parser + `serde::Deserializer` for testing wire types
    /// inside `meowoo-model` while preserving its strict `serde`-only dependency boundary.
    mod mini_json {
        use std::fmt;

        use serde::de::{self, Deserializer, IntoDeserializer, MapAccess, SeqAccess, Visitor};

        #[derive(Debug)]
        pub(super) struct Error(String);

        impl fmt::Display for Error {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl std::error::Error for Error {}

        impl de::Error for Error {
            fn custom<T: fmt::Display>(msg: T) -> Self {
                Self(msg.to_string())
            }
        }

        #[derive(Debug, Clone)]
        enum Value {
            Null,
            Bool(bool),
            U64(u64),
            I64(i64),
            F64(f64),
            Str(String),
            Array(Vec<Value>),
            Object(Vec<(String, Value)>),
        }

        struct Parser<'a> {
            bytes: &'a [u8],
            pos: usize,
        }

        impl<'a> Parser<'a> {
            fn new(input: &'a str) -> Self {
                Self {
                    bytes: input.as_bytes(),
                    pos: 0,
                }
            }

            fn skip_ws(&mut self) {
                while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_whitespace() {
                    self.pos += 1;
                }
            }

            fn peek(&mut self) -> Option<u8> {
                self.skip_ws();
                self.bytes.get(self.pos).copied()
            }

            fn parse_value(&mut self) -> Result<Value, Error> {
                match self.peek() {
                    Some(b'n') => self.expect_lit(b"null").map(|()| Value::Null),
                    Some(b't') => self.expect_lit(b"true").map(|()| Value::Bool(true)),
                    Some(b'f') => self.expect_lit(b"false").map(|()| Value::Bool(false)),
                    Some(b'"') => self.parse_string().map(Value::Str),
                    Some(b'[') => self.parse_array(),
                    Some(b'{') => self.parse_object(),
                    Some(b'-' | b'0'..=b'9') => self.parse_number(),
                    other => Err(Error(format!("unexpected byte {other:?} at {}", self.pos))),
                }
            }

            fn expect_lit(&mut self, lit: &[u8]) -> Result<(), Error> {
                if self.bytes[self.pos..].starts_with(lit) {
                    self.pos += lit.len();
                    Ok(())
                } else {
                    Err(Error(format!("expected literal at {}", self.pos)))
                }
            }

            fn parse_string(&mut self) -> Result<String, Error> {
                assert_eq!(self.bytes[self.pos], b'"');
                self.pos += 1;
                let start = self.pos;
                let mut out = String::new();
                while self.pos < self.bytes.len() {
                    match self.bytes[self.pos] {
                        b'"' => {
                            self.pos += 1;
                            return Ok(out);
                        }
                        b'\\' => {
                            self.pos += 1;
                            let esc = *self
                                .bytes
                                .get(self.pos)
                                .ok_or_else(|| Error("unterminated escape".into()))?;
                            self.pos += 1;
                            match esc {
                                b'"' => out.push('"'),
                                b'\\' => out.push('\\'),
                                b'/' => out.push('/'),
                                b'n' => out.push('\n'),
                                b'r' => out.push('\r'),
                                b't' => out.push('\t'),
                                _ => return Err(Error(format!("unsupported escape \\{esc}"))),
                            }
                        }
                        _ => {
                            let s = std::str::from_utf8(&self.bytes[self.pos..])
                                .map_err(|e| Error(e.to_string()))?;
                            let ch = s.chars().next().ok_or_else(|| Error("eof".into()))?;
                            out.push(ch);
                            self.pos += ch.len_utf8();
                        }
                    }
                }
                Err(Error(format!("unterminated string at {start}")))
            }

            fn parse_number(&mut self) -> Result<Value, Error> {
                let start = self.pos;
                if self.bytes[self.pos] == b'-' {
                    self.pos += 1;
                }
                while self.pos < self.bytes.len()
                    && matches!(
                        self.bytes[self.pos],
                        b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-'
                    )
                {
                    self.pos += 1;
                }
                let raw = std::str::from_utf8(&self.bytes[start..self.pos])
                    .map_err(|e| Error(e.to_string()))?;
                if raw.contains(['.', 'e', 'E']) {
                    raw.parse::<f64>()
                        .map(Value::F64)
                        .map_err(|e| Error(e.to_string()))
                } else if raw.starts_with('-') {
                    raw.parse::<i64>()
                        .map(Value::I64)
                        .map_err(|e| Error(e.to_string()))
                } else {
                    raw.parse::<u64>()
                        .map(Value::U64)
                        .map_err(|e| Error(e.to_string()))
                }
            }

            fn parse_array(&mut self) -> Result<Value, Error> {
                self.pos += 1;
                let mut items = Vec::new();
                if self.peek() == Some(b']') {
                    self.pos += 1;
                    return Ok(Value::Array(items));
                }
                loop {
                    items.push(self.parse_value()?);
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b']') => {
                            self.pos += 1;
                            return Ok(Value::Array(items));
                        }
                        other => return Err(Error(format!("expected ',' or ']', got {other:?}"))),
                    }
                }
            }

            fn parse_object(&mut self) -> Result<Value, Error> {
                self.pos += 1;
                let mut pairs = Vec::new();
                if self.peek() == Some(b'}') {
                    self.pos += 1;
                    return Ok(Value::Object(pairs));
                }
                loop {
                    if self.peek() != Some(b'"') {
                        return Err(Error(format!("expected object key at {}", self.pos)));
                    }
                    let key = self.parse_string()?;
                    if self.peek() != Some(b':') {
                        return Err(Error(format!("expected ':' at {}", self.pos)));
                    }
                    self.pos += 1;
                    let val = self.parse_value()?;
                    pairs.push((key, val));
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b'}') => {
                            self.pos += 1;
                            return Ok(Value::Object(pairs));
                        }
                        other => return Err(Error(format!("expected ',' or '}}', got {other:?}"))),
                    }
                }
            }
        }

        struct SeqDe(std::vec::IntoIter<Value>);
        impl<'de> SeqAccess<'de> for SeqDe {
            type Error = Error;
            fn next_element_seed<T: de::DeserializeSeed<'de>>(
                &mut self,
                seed: T,
            ) -> Result<Option<T::Value>, Error> {
                self.0.next().map(|v| seed.deserialize(v)).transpose()
            }
        }

        struct MapDe {
            iter: std::vec::IntoIter<(String, Value)>,
            value: Option<Value>,
        }
        impl<'de> MapAccess<'de> for MapDe {
            type Error = Error;
            fn next_key_seed<K: de::DeserializeSeed<'de>>(
                &mut self,
                seed: K,
            ) -> Result<Option<K::Value>, Error> {
                match self.iter.next() {
                    Some((k, v)) => {
                        self.value = Some(v);
                        seed.deserialize(k.into_deserializer()).map(Some)
                    }
                    None => Ok(None),
                }
            }
            fn next_value_seed<V: de::DeserializeSeed<'de>>(
                &mut self,
                seed: V,
            ) -> Result<V::Value, Error> {
                let v = self.value.take().expect("map value missing");
                seed.deserialize(v)
            }
        }

        impl<'de> Deserializer<'de> for Value {
            type Error = Error;

            fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
                match self {
                    Self::Null => visitor.visit_unit(),
                    Self::Bool(b) => visitor.visit_bool(b),
                    Self::U64(n) => visitor.visit_u64(n),
                    Self::I64(n) => visitor.visit_i64(n),
                    Self::F64(n) => visitor.visit_f64(n),
                    Self::Str(s) => visitor.visit_string(s),
                    Self::Array(items) => visitor.visit_seq(SeqDe(items.into_iter())),
                    Self::Object(pairs) => visitor.visit_map(MapDe {
                        iter: pairs.into_iter(),
                        value: None,
                    }),
                }
            }

            fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
                match self {
                    Self::Null => visitor.visit_none(),
                    other => visitor.visit_some(other),
                }
            }

            serde::forward_to_deserialize_any! {
                bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
                bytes byte_buf unit unit_struct newtype_struct seq tuple tuple_struct
                map struct enum identifier ignored_any
            }
        }

        pub(super) fn from_str<T: serde::de::DeserializeOwned>(input: &str) -> Result<T, Error> {
            let mut parser = Parser::new(input);
            let value = parser.parse_value()?;
            if parser.peek().is_some() {
                return Err(Error(format!("trailing bytes at {}", parser.pos)));
            }
            T::deserialize(value)
        }
    }

    pub(super) fn assert_null_record<T>(fields: &[&str])
    where
        T: serde::de::DeserializeOwned + Default + PartialEq + std::fmt::Debug,
    {
        let input = format!("[{}]", vec!["null"; fields.len()].join(","));
        let parsed = mini_json::from_str::<T>(&input)
            .unwrap_or_else(|err| panic!("{} {fields:?}: {err}", std::any::type_name::<T>()));
        assert_eq!(parsed, T::default(), "{fields:?}");
    }

    #[test]
    fn resolves_chain_and_breaks_cycles() {
        let mut snap = ProxiesSnapshot::default();
        snap.proxies.insert(
            "A".into(),
            ProxyNode {
                name: "A".into(),
                proxy_type: "Selector".into(),
                all: Some(vec!["B".into()]),
                now: Some("B".into()),
                ..Default::default()
            },
        );
        snap.proxies.insert(
            "B".into(),
            ProxyNode {
                name: "B".into(),
                proxy_type: "URLTest".into(),
                all: Some(vec!["A".into()]),
                now: Some("A".into()),
                ..Default::default()
            },
        );
        assert_eq!(snap.resolve_chain("A"), vec!["A", "B"]);
    }

    #[test]
    fn leaf_node_count_ignores_all_meow_builtins_and_bootstrap_group() {
        let mut snap = ProxiesSnapshot::default();
        for (name, kind) in [
            ("DIRECT", "Direct"),
            ("REJECT", "Reject"),
            ("REJECT-DROP", "RejectDrop"),
            ("COMPATIBLE", "Compatible"),
            ("PASS", "Pass"),
            ("PASS-RULE", "PassRule"),
        ] {
            snap.proxies.insert(
                name.into(),
                ProxyNode {
                    name: name.into(),
                    proxy_type: kind.into(),
                    ..Default::default()
                },
            );
        }
        snap.proxies.insert(
            "GLOBAL".into(),
            ProxyNode {
                name: "GLOBAL".into(),
                proxy_type: "Selector".into(),
                all: Some(vec!["DIRECT".into()]),
                now: Some("DIRECT".into()),
                ..Default::default()
            },
        );
        snap.proxies.insert(
            "节点选择".into(),
            ProxyNode {
                name: "节点选择".into(),
                proxy_type: "Selector".into(),
                all: Some(vec!["DIRECT".into()]),
                now: Some("DIRECT".into()),
                ..Default::default()
            },
        );
        assert_eq!(snap.leaf_node_count(), 0);
    }

    #[test]
    fn connections_snapshot_deserializes_meow_rs_null_ips_and_mixed_port_formats() {
        // Real meow-rs `/connections` payload shape when a domain connection has not resolved an IP yet.
        let meow_json = r#"{
            "uploadTotal": 1024,
            "downloadTotal": 4096,
            "memory": 13975552,
            "connections": [
                {
                    "id": "9379b7ec-4cae-4786-a390-524437ec6400",
                    "metadata": {
                        "network": "tcp",
                        "type": "Https",
                        "sourceIP": "127.0.0.1",
                        "destinationIP": null,
                        "sourcePort": 53252,
                        "destinationPort": 443,
                        "host": "chatgpt.com",
                        "dnsMode": "normal",
                        "process": "",
                        "processPath": null,
                        "uid": null,
                        "dscp": 0,
                        "sourceGeoIP": [],
                        "destinationGeoIP": [],
                        "sniffHost": null,
                        "inboundName": null,
                        "inboundPort": 0,
                        "specialProxy": "",
                        "rematchName": ""
                    },
                    "upload": 256,
                    "download": 2048,
                    "start": "2026-12-03T06:30:03Z",
                    "chains": ["香港 01", "节点选择"],
                    "rule": "DomainSuffix",
                    "rulePayload": "chatgpt.com"
                },
                {
                    "id": "mihomo-style-entry",
                    "metadata": {
                        "network": "tcp",
                        "type": "SOCKS5",
                        "sourceIP": null,
                        "destinationIP": null,
                        "sourcePort": "54321",
                        "destinationPort": "8443",
                        "host": "example.com",
                        "inboundPort": ""
                    },
                    "upload": null,
                    "download": null,
                    "chains": null,
                    "rule": "Match",
                    "rulePayload": null
                }
            ]
        }"#;

        let snap: ConnectionsSnapshot =
            mini_json::from_str(meow_json).expect("deserialize meow-rs /connections snapshot");
        assert_eq!(snap.upload_total, 1024);
        assert_eq!(snap.download_total, 4096);
        assert_eq!(snap.memory, 13_975_552);
        assert_eq!(snap.connections.len(), 2);

        let first = &snap.connections[0];
        assert_eq!(first.id, "9379b7ec-4cae-4786-a390-524437ec6400");
        assert_eq!(first.metadata.source_ip, "127.0.0.1");
        assert_eq!(first.metadata.destination_ip, "");
        assert_eq!(first.metadata.source_port, 53252);
        assert_eq!(first.metadata.destination_port, 443);
        assert_eq!(first.metadata.host, "chatgpt.com");
        assert_eq!(first.metadata.display_host(), "chatgpt.com");
        assert_eq!(first.chains, vec!["香港 01", "节点选择"]);
        assert_eq!(first.display_rule(), "DomainSuffix,chatgpt.com");

        let second = &snap.connections[1];
        assert_eq!(second.metadata.source_ip, "");
        assert_eq!(second.metadata.destination_ip, "");
        assert_eq!(second.metadata.source_port, 54321);
        assert_eq!(second.metadata.destination_port, 8443);
        assert_eq!(second.metadata.inbound_port, 0);
        assert!(second.chains.is_empty());
        assert_eq!(second.rule_payload, "");
    }

    #[test]
    fn connections_snapshot_deserializes_null_connections_array_and_null_ports() {
        let raw = r#"{
            "uploadTotal": null,
            "downloadTotal": null,
            "memory": null,
            "connections": null
        }"#;
        let snap: ConnectionsSnapshot =
            mini_json::from_str(raw).expect("deserialize null connections snapshot");
        assert_eq!(snap, ConnectionsSnapshot::default());

        let meta_raw = r#"{
            "sourceIP": null,
            "destinationIP": null,
            "sourcePort": null,
            "destinationPort": null,
            "inboundPort": null
        }"#;
        let meta: ConnectionMetadata =
            mini_json::from_str(meta_raw).expect("deserialize null connection metadata");
        assert_eq!(meta.source_port, 0);
        assert_eq!(meta.destination_port, 0);
        assert_eq!(meta.inbound_port, 0);
        assert_eq!(meta.display_host(), "—");
    }

    #[test]
    fn stream_and_snapshot_wire_models_tolerate_null_fields() {
        let traffic: TrafficSample =
            mini_json::from_str(r#"{"up":null,"down":128,"upTotal":null,"downTotal":256}"#)
                .expect("traffic with nulls");
        assert_eq!(traffic.up, 0);
        assert_eq!(traffic.down, 128);
        assert_eq!(traffic.down_total, 256);

        let memory: MemorySample =
            mini_json::from_str(r#"{"inuse":null,"oslimit":null}"#).expect("memory with nulls");
        assert_eq!(memory, MemorySample::default());

        let rules: RulesSnapshot = mini_json::from_str(
            r#"{"rules":[{"index":0,"type":"MATCH","payload":null,"proxy":"DIRECT","size":0,"extra":{"disabled":null,"hitCount":null,"hitAt":null,"missCount":null,"missAt":null}}]}"#,
        )
        .expect("rules with nulls");
        assert_eq!(rules.rules.len(), 1);
        assert_eq!(rules.rules[0].payload, "");
        assert_eq!(rules.rules[0].extra.hit_at, "");

        let empty_rules: RulesSnapshot =
            mini_json::from_str(r#"{"rules":null}"#).expect("null rules array");
        assert!(empty_rules.rules.is_empty());

        let caps: CoreCapabilities = mini_json::from_str(
            r#"{"statistics":null,"rules_disable":null,"rules_reorder":null,"rules_append":null,"dns_results":null,"dns_cache_stats":null,"dns_fakeip_pool_stats":null}"#,
        )
        .expect("core capabilities with nulls");
        assert_eq!(caps, CoreCapabilities::default());
    }

    /// Scans `pub struct` definitions that derive `Deserialize` and flags non-`Option` fields
    /// lacking a null-tolerant `deserialize_with` attribute.
    fn find_null_hostile_wire_fields(source: &str) -> Vec<String> {
        let prod = source.split("\n#[cfg(test)]").next().unwrap_or(source);
        let mut violations = Vec::new();
        let mut pending_attrs = String::new();
        let mut in_attr = false;
        let mut attr_brackets = 0usize;
        let mut current_struct: Option<(String, bool)> = None;
        let mut field_attrs = String::new();

        for raw_line in prod.lines() {
            let line = raw_line.split("//").next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }

            if let Some((struct_name, is_deserialize)) = current_struct.clone() {
                if line == "}" {
                    current_struct = None;
                    field_attrs.clear();
                    in_attr = false;
                    attr_brackets = 0;
                    continue;
                }
                if !is_deserialize {
                    continue;
                }
                if in_attr || line.starts_with('#') {
                    field_attrs.push_str(line);
                    field_attrs.push(' ');
                    attr_brackets += line.matches('[').count();
                    attr_brackets = attr_brackets.saturating_sub(line.matches(']').count());
                    in_attr = attr_brackets > 0;
                    continue;
                }
                if let Some(rest) = line.strip_prefix("pub ")
                    && let Some((field_name, ty_raw)) = rest.split_once(':')
                {
                    let field_name = field_name.trim();
                    let ty = ty_raw.trim().trim_end_matches(',').trim();
                    let is_option = ty.starts_with("Option<");
                    let has_null_tolerant = field_attrs.contains("deserialize_null_default")
                        || field_attrs.contains("deserialize_port_lenient");
                    if !is_option && !has_null_tolerant {
                        violations.push(format!(
                            "{struct_name}::{field_name} (type `{ty}`): add #[serde(deserialize_with = \"deserialize_null_default\")] (or Option<...>) in crates/meowoo-model/src/api.rs"
                        ));
                    }
                    field_attrs.clear();
                } else if line.contains(':') {
                    // Non-pub field inside the struct: drop its attributes so they never bleed into the next pub field.
                    field_attrs.clear();
                }
                continue;
            }

            if in_attr || line.starts_with('#') {
                pending_attrs.push_str(line);
                pending_attrs.push(' ');
                attr_brackets += line.matches('[').count();
                attr_brackets = attr_brackets.saturating_sub(line.matches(']').count());
                in_attr = attr_brackets > 0;
                continue;
            }

            if let Some(rest) = line.strip_prefix("pub struct ")
                && let Some(name) = rest.split_whitespace().next()
                && line.ends_with('{')
            {
                let is_deserialize =
                    pending_attrs.contains("derive(") && pending_attrs.contains("Deserialize");
                current_struct = Some((name.to_string(), is_deserialize));
                field_attrs.clear();
            }
            pending_attrs.clear();
        }

        violations
    }

    #[test]
    fn all_wire_structs_require_null_tolerant_deserializers() {
        let violations = find_null_hostile_wire_fields(include_str!("api.rs"));
        assert!(
            violations.is_empty(),
            "wire structs in api.rs must tolerate JSON null on every non-Option field:\n{}",
            violations.join("\n")
        );
    }

    #[test]
    fn null_tolerance_guard_catches_real_past_mistake() {
        // Reproduces PR #13 (`destinationIP: null` breaking `#[serde(default)]`) and bare bool flags.
        let bad = r#"
#[derive(Deserialize)]
#[serde(default)]
pub struct ConnectionMetadata {
    #[serde(deserialize_with = "deserialize_null_default")]
    private_flag: bool,
    #[serde(rename = "destinationIP")]
    pub destination_ip: String,
    pub optional_note: Option<String>,
}
"#;
        let violations = find_null_hostile_wire_fields(bad);
        assert_eq!(violations.len(), 1, "{violations:?}");
        assert!(violations[0].contains("ConnectionMetadata::destination_ip"));
        assert!(violations[0].contains("deserialize_null_default"));
    }

    #[test]
    fn proxy_delay_distinguishes_missing_samples_failures_and_timeouts() {
        let mut node = ProxyNode::default();
        assert_eq!(node.delay_status(false), DelayStatus::Untested);
        assert_eq!(node.delay_status(true), DelayStatus::Testing);
        assert_eq!(node.last_success_time(), None);
        node.delay = Some(0);
        assert_eq!(node.delay_status(false), DelayStatus::Failed);
        node.delay = Some(41);
        assert_eq!(node.delay_status(false), DelayStatus::Success(41));
        assert_eq!(node.last_success_time(), None);
        node.history = vec![
            DelayHistoryEntry {
                time: "2026-12-02T12:26:00Z".into(),
                delay: 41,
            },
            DelayHistoryEntry {
                time: "2026-12-02T12:27:00Z".into(),
                delay: 0,
            },
        ];
        assert_eq!(node.delay_status(false), DelayStatus::Timeout);
        assert_eq!(node.latest_delay_ms(), None);
        assert_eq!(node.delay_status(true), DelayStatus::Testing);
        assert_eq!(node.last_success_time(), Some("2026-12-02T12:26:00Z"));
    }

    #[test]
    fn proxy_node_stability_display_uses_observed_history_and_never_fabricates() {
        let mut node = ProxyNode {
            name: "东京 01".into(),
            proxy_type: "VLESS".into(),
            alive: true,
            delay: Some(42),
            ..Default::default()
        };
        assert_eq!(
            node.stability_display(),
            None,
            "delay without history samples must not fabricate a stability percentage"
        );

        let sample = |delay: u16| DelayHistoryEntry {
            time: "2026-12-03T00:00:00Z".into(),
            delay,
        };

        node.history = vec![sample(42)];
        assert_eq!(node.stability_display().as_deref(), Some("100%"));

        node.history = vec![sample(0), sample(0), sample(0)];
        assert_eq!(node.stability_display().as_deref(), Some("0%"));

        node.history = vec![sample(40), sample(45), sample(0), sample(41)];
        assert_eq!(node.stability_display().as_deref(), Some("75%"));

        node.history = vec![sample(38), sample(0), sample(44)];
        assert_eq!(node.stability_display().as_deref(), Some("66.7%"));

        // Rounding boundary guards: never claim 100% when failures exist, or 0% when passes exist.
        let mut almost_all_ok = vec![sample(30); 9_999];
        almost_all_ok.push(sample(0));
        node.history = almost_all_ok;
        assert_eq!(node.stability_display().as_deref(), Some("99.9%"));

        let mut almost_all_fail = vec![sample(0); 9_999];
        almost_all_fail.push(sample(30));
        node.history = almost_all_fail;
        assert_eq!(node.stability_display().as_deref(), Some("0.1%"));

        let direct = ProxyNode {
            name: "DIRECT".into(),
            proxy_type: "Direct".into(),
            alive: true,
            history: vec![sample(1)],
            ..Default::default()
        };
        assert_eq!(
            direct.stability_display(),
            None,
            "built-in proxies must not report proxy stability"
        );
    }
}
