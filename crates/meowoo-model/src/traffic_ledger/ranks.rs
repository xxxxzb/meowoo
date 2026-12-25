use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::api::ConnectionEntry;
use crate::format::country_badge;
use crate::stats::{SplitRankItem, StatsRange, StatsRankDimension};
use crate::traffic_stats::TrafficCategory;

pub const DAILY_RANK_LIMIT: usize = 64;
type Totals = BTreeMap<String, u64>;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct SampleRanks {
    apps: Totals,
    rules: Totals,
    nodes: Totals,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    domains: Totals,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    truncated: Vec<StatsRankDimension>,
}

impl SampleRanks {
    fn add(&mut self, dim: StatsRankDimension, name: &str, bytes: u64, limit: usize) {
        if name.is_empty() || name.len() > 128 {
            return;
        }
        let map = match dim {
            StatsRankDimension::App => &mut self.apps,
            StatsRankDimension::Rule => &mut self.rules,
            StatsRankDimension::Node => &mut self.nodes,
            StatsRankDimension::Domain => &mut self.domains,
        };
        if let Some(total) = map.get_mut(name) {
            *total = total.saturating_add(bytes);
            return;
        }
        if map.len() >= limit {
            if !self.truncated.contains(&dim) {
                self.truncated.push(dim);
            }
            let Some((smallest, &total)) = map.iter().min_by_key(|(_, value)| *value) else {
                return;
            };
            if bytes <= total {
                return;
            }
            let smallest = smallest.clone();
            map.remove(&smallest);
        }
        map.insert(name.to_owned(), bytes);
    }

    pub(super) fn observe(
        &mut self,
        conn: &ConnectionEntry,
        category: TrafficCategory,
        leaf: Option<&str>,
        bytes: u64,
        include_domains: bool,
    ) {
        let node = match category {
            TrafficCategory::Proxy => leaf.unwrap_or("代理出口"),
            TrafficCategory::Direct => "DIRECT",
            TrafficCategory::Reject | TrafficCategory::Unattributed => return,
        };
        let app = conn
            .metadata
            .process
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or_default();
        self.add(StatsRankDimension::App, app, bytes, DAILY_RANK_LIMIT);
        if include_domains
            && let Some(host) = crate::diagnosis::hostname(conn.metadata.display_host())
        {
            self.add(StatsRankDimension::Domain, &host, bytes, DAILY_RANK_LIMIT);
        }
        let rule = conn.rule.trim();
        if rule.bytes().all(|c| c.is_ascii_alphabetic() || c == b'-') {
            self.add(StatsRankDimension::Rule, rule, bytes, DAILY_RANK_LIMIT);
        }
        if !node.contains("://") && !node.contains('@') {
            self.add(StatsRankDimension::Node, node, bytes, DAILY_RANK_LIMIT);
        }
    }

    pub(super) fn clear_domains(&mut self) {
        self.domains.clear();
        self.truncated
            .retain(|&dim| dim != StatsRankDimension::Domain);
    }

    pub(super) fn is_empty(&self) -> bool {
        self.apps.is_empty()
            && self.rules.is_empty()
            && self.nodes.is_empty()
            && self.domains.is_empty()
    }

    fn merge(&mut self, other: &Self, limit: usize) {
        for (dim, source) in [
            (StatsRankDimension::App, &other.apps),
            (StatsRankDimension::Rule, &other.rules),
            (StatsRankDimension::Node, &other.nodes),
            (StatsRankDimension::Domain, &other.domains),
        ] {
            if other.truncated.contains(&dim) && !self.truncated.contains(&dim) {
                self.truncated.push(dim);
            }
            for (name, &bytes) in source {
                self.add(dim, name, bytes, limit);
            }
        }
    }

    pub(super) fn merge_sample(&mut self, sample: &Self) {
        self.merge(sample, DAILY_RANK_LIMIT);
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SampledRanking {
    pub days: usize,
    pub sampled_bytes: u64,
    pub items: Vec<SplitRankItem>,
}

fn ranked(totals: Totals, dim: StatsRankDimension, days: usize) -> SampledRanking {
    let sampled_bytes = totals.values().copied().fold(0, u64::saturating_add);
    let mut entries = totals.into_iter().collect::<Vec<_>>();
    entries.sort_unstable_by(|(a, x), (b, y)| y.cmp(x).then_with(|| a.cmp(b)));
    let items = entries
        .into_iter()
        .take(6)
        .map(|(name, bytes)| {
            let badge = match dim {
                StatsRankDimension::App => name.chars().take(1).collect(),
                StatsRankDimension::Node if name != "DIRECT" => country_badge(&name).into(),
                StatsRankDimension::Node => "直".into(),
                _ => "RL".into(),
            };
            SplitRankItem {
                name,
                badge,
                bytes,
                ..Default::default()
            }
        })
        .collect();
    SampledRanking {
        days,
        sampled_bytes,
        items,
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeriodRankings {
    pub apps: SampledRanking,
    pub rules: SampledRanking,
    pub nodes: SampledRanking,
    #[serde(default)]
    pub domains: SampledRanking,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub truncated: Vec<StatsRankDimension>,
}

impl PeriodRankings {
    pub(super) fn summarize(
        daily: &BTreeMap<u64, SampleRanks>,
        today: u64,
    ) -> BTreeMap<StatsRange, Self> {
        if daily.is_empty() {
            return BTreeMap::new();
        }
        let mut summaries = BTreeMap::new();
        let mut open_days = daily.range(..=today).rev().peekable();
        let mut totals = SampleRanks::default();
        let (mut apps, mut rules, mut nodes, mut domains) = (0, 0, 0, 0);
        for range in StatsRange::ALL {
            let start = today.saturating_sub(range.day_span() - 1);
            while let Some((_, day)) = open_days.next_if(|&(&day, _)| day >= start) {
                apps += usize::from(!day.apps.is_empty());
                rules += usize::from(!day.rules.is_empty());
                nodes += usize::from(!day.nodes.is_empty());
                domains += usize::from(!day.domains.is_empty());
                totals.merge(day, usize::MAX);
            }
            if !totals.is_empty() {
                summaries.insert(
                    range,
                    Self {
                        truncated: totals.truncated.clone(),
                        apps: ranked(totals.apps.clone(), StatsRankDimension::App, apps),
                        rules: ranked(totals.rules.clone(), StatsRankDimension::Rule, rules),
                        nodes: ranked(totals.nodes.clone(), StatsRankDimension::Node, nodes),
                        domains: ranked(
                            totals.domains.clone(),
                            StatsRankDimension::Domain,
                            domains,
                        ),
                    },
                );
            }
        }
        summaries
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn later_samples_can_replace_a_small_domain_without_inheriting_its_bytes() {
        let mut day = SampleRanks::default();
        for i in 0..DAILY_RANK_LIMIT {
            day.domains.insert(format!("host{i}.example"), 10);
        }
        day.apps.insert("Browser".into(), 640);
        for (name, bytes) in [("tiny.example", 1), ("large.example", 500)] {
            let mut sample = SampleRanks::default();
            sample.domains.insert(name.into(), bytes);
            sample.apps.insert("Browser".into(), bytes);
            day.merge_sample(&sample);
            assert_eq!(day.domains.len(), DAILY_RANK_LIMIT);
            assert_eq!(day.truncated, [StatsRankDimension::Domain]);
        }
        assert!(!day.domains.contains_key("tiny.example"));
        assert_eq!(day.domains["large.example"], 500);
        day.clear_domains();
        assert!(day.domains.is_empty());
        assert!(day.truncated.is_empty());
        assert_eq!(day.apps["Browser"], 1141);
    }
}
