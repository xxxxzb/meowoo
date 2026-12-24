use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::api::ConnectionEntry;
use crate::format::country_badge;
use crate::stats::{SplitRankItem, StatsRange, StatsRankDimension};
use crate::traffic_stats::TrafficCategory;

const MAX_PER_DIMENSION: usize = 64;
type Totals = BTreeMap<String, u64>;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct SampleRanks {
    apps: Totals,
    rules: Totals,
    nodes: Totals,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    domains: Totals,
}

fn add(map: &mut Totals, name: &str, bytes: u64, limit: usize) {
    if let Some(total) = map.get_mut(name) {
        *total = total.saturating_add(bytes);
    } else if map.len() < limit && !name.is_empty() && name.len() <= 128 {
        map.insert(name.to_owned(), bytes);
    }
}

impl SampleRanks {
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
        add(&mut self.apps, app, bytes, MAX_PER_DIMENSION);
        if include_domains
            && let Some(host) = crate::diagnosis::hostname(conn.metadata.display_host())
        {
            add(&mut self.domains, &host, bytes, MAX_PER_DIMENSION);
        }
        let rule = conn.rule.trim();
        if rule.bytes().all(|c| c.is_ascii_alphabetic() || c == b'-') {
            add(&mut self.rules, rule, bytes, MAX_PER_DIMENSION);
        }
        if !node.contains("://") && !node.contains('@') {
            add(&mut self.nodes, node, bytes, MAX_PER_DIMENSION);
        }
    }

    pub(super) fn clear_domains(&mut self) {
        self.domains.clear();
    }

    pub(super) fn is_empty(&self) -> bool {
        self.apps.is_empty()
            && self.rules.is_empty()
            && self.nodes.is_empty()
            && self.domains.is_empty()
    }

    fn merge(&mut self, other: &Self, limit: usize) {
        for (dest, source) in [
            (&mut self.apps, &other.apps),
            (&mut self.rules, &other.rules),
            (&mut self.nodes, &other.nodes),
            (&mut self.domains, &other.domains),
        ] {
            for (name, &bytes) in source {
                add(dest, name, bytes, limit);
            }
        }
    }

    pub(super) fn merge_sample(&mut self, sample: &Self) {
        self.merge(sample, MAX_PER_DIMENSION);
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
