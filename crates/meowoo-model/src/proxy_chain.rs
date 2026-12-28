//! Configured transport hops. The core's connection chains describe policy selection instead.

use std::collections::{BTreeMap, BTreeSet};

use crate::{AppState, ProxiesSnapshot, ProxyNode};

pub struct ChainHop<'a> {
    pub node: &'a ProxyNode,
    pub group: Option<&'a str>,
}

impl AppState {
    pub fn chain_targets(&self) -> impl Iterator<Item = &ProxyNode> {
        self.proxies.proxies.values().filter(|node| {
            node.proxy_type.eq_ignore_ascii_case("relay")
                || self.proxy_dialers.contains_key(&node.name)
        })
    }

    #[must_use]
    pub fn configured_path(&self, target: &str) -> Option<Vec<ChainHop<'_>>> {
        let mut hops = Vec::new();
        let mut remaining = 64;
        self.append_hops(target, None, true, &mut hops, &mut remaining)?;
        Some(hops)
    }

    fn append_hops<'a>(
        &'a self,
        name: &str,
        group: Option<&'a str>,
        self_dial: bool,
        hops: &mut Vec<ChainHop<'a>>,
        remaining: &mut usize,
    ) -> Option<()> {
        // Bound total work, including malformed cycles and exponentially nested relay groups.
        *remaining = remaining.checked_sub(1)?;
        if matches!(name, "DIRECT" | "COMPATIBLE") {
            return Some(());
        }
        let node = self.proxies.proxies.get(name)?;
        if node.proxy_type.eq_ignore_ascii_case("relay") {
            // Only the first relay hop opens a socket. Later hops reuse its stream.
            for (index, member) in node.all.as_ref()?.iter().enumerate() {
                self.append_hops(member, None, self_dial && index == 0, hops, remaining)?;
            }
            return Some(());
        }
        if node.is_group() {
            if let Some(now) = node.now.as_deref().filter(|s| !s.is_empty())
                && !node.proxy_type.eq_ignore_ascii_case("LoadBalance")
            {
                let group = group.or(Some(&node.name));
                return self.append_hops(now, group, self_dial, hops, remaining);
            }
        } else if self_dial && let Some(front) = self.proxy_dialers.get(name) {
            self.append_hops(front, None, true, hops, remaining)?;
        }
        hops.push(ChainHop { node, group });
        Some(())
    }
}

impl ProxyNode {
    #[must_use]
    pub fn is_chain_candidate(&self, as_front: bool) -> bool {
        !self.is_builtin() && self.provider_name.is_empty() && (as_front || !self.is_group())
    }
}

impl ProxiesSnapshot {
    /// Every group or node that could lead back to this exit, including unselected members.
    #[must_use]
    pub fn blocked_fronts<'a>(
        &'a self,
        exit: &'a str,
        dialers: &'a BTreeMap<String, String>,
    ) -> BTreeSet<&'a str> {
        let mut parents: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for node in self.proxies.values() {
            for child in node.all.iter().flatten().chain(dialers.get(&node.name)) {
                parents.entry(child).or_default().push(&node.name);
            }
        }
        let mut blocked = BTreeSet::new();
        let mut pending = vec![exit];
        while let Some(name) = pending.pop() {
            if blocked.insert(name)
                && let Some(more) = parents.remove(name)
            {
                pending.extend(more);
            }
        }
        blocked
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relay_budget_counts_reused_direct_hops_and_load_balance_stays_unresolved() {
        let mut app = AppState::default();
        let relay = |count| ProxyNode {
            name: "R".into(),
            proxy_type: "Relay".into(),
            all: Some(vec!["DIRECT".into(); count]),
            ..Default::default()
        };
        app.proxies.proxies.insert("R".into(), relay(63));
        assert!(app.configured_path("R").unwrap().is_empty());
        app.proxies.proxies.insert("R".into(), relay(64));
        assert!(app.configured_path("R").is_none());
        app.proxies.proxies.insert(
            "LB".into(),
            ProxyNode {
                name: "LB".into(),
                proxy_type: "LoadBalance".into(),
                all: Some(vec!["R".into()]),
                now: Some("R".into()),
                ..Default::default()
            },
        );
        app.proxy_dialers.insert("LB".into(), "missing".into());
        let hops = app.configured_path("LB").unwrap();
        assert_eq!(hops.len(), 1);
        assert_eq!(hops[0].node.name, "LB");
    }

    #[test]
    fn chain_flattens_transports_in_order_without_counting_strategy_groups() {
        let mut app = AppState::default();
        for name in ["A", "B", "C", "D"] {
            app.proxies.proxies.insert(
                name.into(),
                ProxyNode {
                    name: name.into(),
                    proxy_type: "Http".into(),
                    ..Default::default()
                },
            );
        }
        for (name, kind, members, now) in [
            ("Entry", "Selector", vec!["A", "D"], Some("A")),
            ("Middle", "Relay", vec!["Entry", "DIRECT", "B"], None),
            ("Policy", "Selector", vec!["D", "C"], Some("D")),
        ] {
            app.proxies.proxies.insert(
                name.into(),
                ProxyNode {
                    name: name.into(),
                    proxy_type: kind.into(),
                    all: Some(members.into_iter().map(str::to_owned).collect()),
                    now: now.map(str::to_owned),
                    ..Default::default()
                },
            );
        }
        app.proxy_dialers.insert("C".into(), "Middle".into());
        let names = |app: &AppState| {
            app.configured_path("C").map(|hops| {
                hops.into_iter()
                    .map(|h| h.node.name.clone())
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(names(&app), Some(vec!["A".into(), "B".into(), "C".into()]));
        assert_eq!(app.chain_targets().count(), 2);
        app.proxy_dialers.insert("B".into(), "D".into());
        assert_eq!(names(&app), Some(vec!["A".into(), "B".into(), "C".into()]));
        app.proxy_dialers.remove("B");
        let blocked = app.proxies.blocked_fronts("A", &app.proxy_dialers);
        assert!(blocked.contains("C") && blocked.contains("Policy") && !blocked.contains("D"));
        if let Some(node) = app.proxies.proxies.get_mut("Entry") {
            node.now = Some("D".into());
        }
        assert_eq!(names(&app), Some(vec!["D".into(), "B".into(), "C".into()]));
        app.proxy_dialers.insert("D".into(), "C".into());
        assert!(names(&app).is_none());
        app.proxy_dialers.insert("D".into(), "Missing".into());
        assert!(names(&app).is_none());
    }
}
