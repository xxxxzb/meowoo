use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::api::ConnectionEntry;
use crate::format::country_badge;
use crate::stats::{SplitRankItem, StatsRange, StatsRankDimension};
use crate::traffic_stats::TrafficCategory;

pub const DAILY_RANK_LIMIT: usize = 64;
type Totals = BTreeMap<String, u64>;

fn valid(name: &str) -> bool {
    !name.is_empty() && name.len() <= 128
}

fn eviction_candidate(totals: &Totals, incoming: u64) -> Option<String> {
    let (name, &smallest) = totals.iter().min_by_key(|(_, value)| *value)?;
    (incoming > smallest).then(|| name.clone())
}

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
    fn add(&mut self, dim: StatsRankDimension, name: &str, bytes: u64) {
        if !valid(name) {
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
        if map.len() >= DAILY_RANK_LIMIT {
            if !self.truncated.contains(&dim) {
                self.truncated.push(dim);
            }
            let Some(smallest) = eviction_candidate(map, bytes) else {
                return;
            };
            map.remove(&smallest);
        }
        map.insert(name.to_owned(), bytes);
    }

    pub(super) fn observe(
        &mut self,
        conn: &ConnectionEntry,
        category: TrafficCategory,
        leaf: &str,
        bytes: u64,
        include_domains: bool,
    ) {
        let node = match category {
            TrafficCategory::Proxy => leaf,
            TrafficCategory::Direct => "DIRECT",
            TrafficCategory::Reject | TrafficCategory::Unattributed => return,
        };
        let app = conn
            .metadata
            .process
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or_default();
        self.add(StatsRankDimension::App, app, bytes);
        if include_domains
            && let Some(host) = crate::diagnosis::hostname(conn.metadata.display_host())
        {
            self.add(StatsRankDimension::Domain, &host, bytes);
        }
        let rule = conn.rule.trim();
        if rule.bytes().all(|c| c.is_ascii_alphabetic() || c == b'-') {
            self.add(StatsRankDimension::Rule, rule, bytes);
        }
        if !node.contains("://") && !node.contains('@') {
            self.add(StatsRankDimension::Node, node, bytes);
        }
    }

    pub(super) fn clear_domains(&mut self) {
        self.domains.clear();
        self.truncated
            .retain(|&dim| dim != StatsRankDimension::Domain);
    }

    fn series(&self) -> [(StatsRankDimension, &Totals); 4] {
        [
            (StatsRankDimension::App, &self.apps),
            (StatsRankDimension::Rule, &self.rules),
            (StatsRankDimension::Node, &self.nodes),
            (StatsRankDimension::Domain, &self.domains),
        ]
    }

    pub(super) fn is_empty(&self) -> bool {
        self.series().iter().all(|(_, totals)| totals.is_empty())
    }

    pub(super) fn merge_sample(&mut self, sample: &Self) {
        for (dim, source) in sample.series() {
            if sample.truncated.contains(&dim) && !self.truncated.contains(&dim) {
                self.truncated.push(dim);
            }
            for (name, &bytes) in source {
                self.add(dim, name, bytes);
            }
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SampledRanking {
    pub days: usize,
    pub sampled_bytes: u64,
    pub items: Vec<SplitRankItem>,
}

#[derive(Default)]
struct Window<'a> {
    days: usize,
    sampled_bytes: u64,
    totals: BTreeMap<&'a str, u64>,
}

impl<'a> Window<'a> {
    fn include(&mut self, day: &'a Totals) {
        self.days += usize::from(!day.is_empty());
        for (name, &bytes) in day {
            if valid(name) {
                self.sampled_bytes = self.sampled_bytes.saturating_add(bytes);
                let total = self.totals.entry(name).or_default();
                *total = total.saturating_add(bytes);
            }
        }
    }

    fn ranked(&self, dim: StatsRankDimension) -> SampledRanking {
        let items = crate::stats::top_six(&self.totals, |&&bytes| (bytes, 0))
            .map(|(&name, &bytes)| {
                let badge = match dim {
                    StatsRankDimension::App => name.chars().take(1).collect(),
                    StatsRankDimension::Node if name != "DIRECT" => country_badge(name).into(),
                    StatsRankDimension::Node => "直".into(),
                    _ => "RL".into(),
                };
                SplitRankItem {
                    name: name.to_owned(),
                    badge,
                    bytes,
                    ..Default::default()
                }
            })
            .collect();
        SampledRanking {
            days: self.days,
            sampled_bytes: self.sampled_bytes,
            items,
        }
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
        use StatsRankDimension::{App, Domain, Node, Rule};
        let mut windows: [Window; StatsRankDimension::ALL.len()] = Default::default();
        let mut truncated = Vec::new();
        for range in StatsRange::ALL {
            let start = today.saturating_sub(range.day_span() - 1);
            while let Some((_, day)) = open_days.next_if(|&(&day, _)| day >= start) {
                for (dim, totals) in day.series() {
                    windows[dim as usize].include(totals);
                    if day.truncated.contains(&dim) && !truncated.contains(&dim) {
                        truncated.push(dim);
                    }
                }
            }
            if windows.iter().any(|w| !w.totals.is_empty()) {
                let rank = |dim: StatsRankDimension| windows[dim as usize].ranked(dim);
                summaries.insert(
                    range,
                    Self {
                        truncated: truncated.clone(),
                        apps: rank(App),
                        rules: rank(Rule),
                        nodes: rank(Node),
                        domains: rank(Domain),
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
    fn full_rank_keeps_ties_and_evicts_only_the_first_minimum_on_strict_growth() {
        use StatsRankDimension::App;
        let mut day = SampleRanks::default();
        assert_eq!(eviction_candidate(&day.apps, u64::MAX), None);
        for i in 0..DAILY_RANK_LIMIT {
            day.add(App, &format!("app-{i:02}"), 10);
        }
        day.add(App, "app-00", 1);
        assert!(day.truncated.is_empty());
        let before = day.apps.clone();
        day.add(App, "new", 10);
        assert_eq!(day.apps, before);
        assert_eq!(day.truncated, [App]);

        day.add(App, "new", 11);
        assert_eq!(day.apps.len(), DAILY_RANK_LIMIT);
        assert_eq!(day.apps["app-00"], 11);
        assert!(!day.apps.contains_key("app-01"));
        assert_eq!(day.apps["new"], 11);
        assert_eq!(day.truncated, [App]);
    }

    #[test]
    fn rolling_windows_borrow_names_without_losing_sparse_days_ties_or_cutoffs() {
        use StatsRankDimension::{App, Domain, Node, Rule};
        let mut daily = BTreeMap::new();
        for age in [0, 1, 6, 7, 29, 30, 89, 90] {
            let day = daily.entry(100 - age).or_insert_with(SampleRanks::default);
            day.apps.insert(format!("app-{age:02}"), 12);
            day.apps.insert("always".into(), u64::MAX - 1);
            day.nodes.insert("DIRECT".into(), 1);
            if age == 1 {
                day.domains.insert("site.example".into(), 9);
                day.truncated = vec![Domain, App];
            }
            if age == 7 {
                day.rules.insert("MATCH".into(), 42);
                day.truncated = vec![Rule, Node, Domain];
            }
        }
        let mut future = SampleRanks::default();
        future.nodes.insert("future".into(), u64::MAX);
        daily.insert(101, future);
        let summary = PeriodRankings::summarize(&daily, 100);
        for (range, n) in StatsRange::ALL.into_iter().zip([1, 3, 5, 7]) {
            let period = &summary[&range];
            assert_eq!(period.apps.days, n);
            assert_eq!(period.apps.sampled_bytes, u64::MAX);
            assert_eq!(period.nodes.sampled_bytes, n as u64);
            assert_eq!(period.nodes.items[0].badge, "直");
            assert_eq!(period.domains.days, usize::from(n >= 3));
            assert_eq!(period.rules.days, usize::from(n >= 5));
            assert_eq!(period.apps.items.len(), (n + 1).min(6));
            assert_eq!(period.apps.items[0].name, "always");
            assert_eq!(period.apps.items[1].name, "app-00");
        }
        let all = &summary[&StatsRange::Days90];
        assert_eq!(all.apps.items[5].name, "app-29");
        assert_eq!(all.truncated, [App, Domain, Rule, Node]);
    }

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
