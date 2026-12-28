//! Structured per-subscription user rule overlay (add, reorder, disable) and deterministic merge.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::api::RuleEntry;

/// Scope key used in `AppSettings::subscription_states` when no subscription is active (bootstrap mode).
pub const BOOTSTRAP_RULE_SCOPE: &str = "__default__";

#[must_use]
pub fn is_fallback(kind: &str) -> bool {
    kind.trim().eq_ignore_ascii_case("match") || kind.trim().eq_ignore_ascii_case("final")
}

#[must_use]
pub fn first_fallback(rules: &[RuleEntry]) -> Option<usize> {
    rules
        .iter()
        .position(|r| !r.extra.disabled && is_fallback(&r.rule_type))
}

fn is_zero(v: &usize) -> bool {
    *v == 0
}

/// Insertions reserve their occurrence permanently. Upstream copies use the remaining slots.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct RuleRef {
    pub rule: String,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub occurrence: usize,
}

type RuleKey<'a> = (usize, &'a str);

fn rule_kind(raw: &str) -> &str {
    raw.split_once(',').map_or("", |(kind, _)| kind.trim())
}

impl RuleRef {
    fn key(&self) -> RuleKey<'_> {
        (self.occurrence, &self.rule)
    }

    fn is_fallback(&self) -> bool {
        is_fallback(rule_kind(&self.rule))
    }

    #[must_use]
    pub fn new(rule: impl Into<String>, occurrence: usize) -> Self {
        Self {
            rule: rule.into(),
            occurrence,
        }
    }
}

/// Relative placement for a reordered rule.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RulePlacement {
    Top,
    /// Original insertion record. Later moves can override its position but must retain its ID.
    BeforeFirstFallback {
        #[serde(default)]
        anchor: Option<RuleRef>,
    },
    Before {
        anchor: RuleRef,
    },
    After {
        anchor: RuleRef,
    },
}

impl RulePlacement {
    fn is_insertion(&self) -> bool {
        matches!(self, Self::BeforeFirstFallback { .. })
    }

    #[must_use]
    pub fn anchor(&self) -> Option<&RuleRef> {
        match self {
            Self::Top | Self::BeforeFirstFallback { .. } => None,
            Self::Before { anchor } | Self::After { anchor } => Some(anchor),
        }
    }
}

/// A single user-initiated rule priority move.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(from = "StoredMove")]
pub struct RuleMove {
    pub rule: RuleRef,
    pub placement: RulePlacement,
}

// Older readers understand concrete anchors and ignore the additional placement policy.
#[derive(Serialize, Deserialize)]
struct StoredMove<R = RuleRef, P = RulePlacement> {
    rule: R,
    placement: P,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    follow_fallback: bool,
}

impl Serialize for RuleMove {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let placement = match &self.placement {
            RulePlacement::BeforeFirstFallback { anchor } => &RulePlacement::Before {
                // Without a catch-all older readers see a move relative to itself.
                anchor: anchor.as_ref().unwrap_or(&self.rule).clone(),
            },
            placement => placement,
        };
        StoredMove {
            rule: &self.rule,
            placement,
            follow_fallback: self.placement.is_insertion(),
        }
        .serialize(serializer)
    }
}

impl From<StoredMove> for RuleMove {
    fn from(mv: StoredMove) -> Self {
        let placement = match mv.placement {
            RulePlacement::Before { anchor } if mv.follow_fallback => {
                RulePlacement::BeforeFirstFallback {
                    anchor: Some(anchor),
                }
            }
            other => other,
        };
        Self {
            rule: mv.rule,
            placement,
        }
    }
}

/// Structured user rule modifications layered over a subscription's (or bootstrap) base rules.
///
/// Stored per subscription scope in `AppSettings::subscription_states` so:
/// - Original profile YAML files under `profiles/` are never mutated or corrupted.
/// - Refreshing a subscription cleanly re-merges user additions, surviving reorders, and disables.
/// - Switching subscriptions isolates each profile's rules and target proxy groups.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self", default)]
pub struct RuleOverlay {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub added_rules: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub moves: Vec<RuleMove>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub disabled_rules: Vec<RuleRef>,
    #[serde(rename = "stable_occurrences")]
    #[serde(skip_serializing_if = "<[usize]>::is_empty")]
    legacy_occurrences: Box<[usize]>,
    /// Only the trailing edits made while providers are missing may cancel each other.
    #[serde(skip_serializing_if = "is_zero")]
    filtered_moves: usize,
}

impl Serialize for RuleOverlay {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.needs_translation() {
            let mut stored = self.clone();
            stored.swap_occurrences();
            RuleOverlay::serialize(&stored, serializer)
        } else {
            RuleOverlay::serialize(self, serializer)
        }
    }
}

impl<'de> Deserialize<'de> for RuleOverlay {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut overlay = RuleOverlay::deserialize(deserializer)?;
        if overlay.needs_translation() {
            overlay.swap_occurrences();
        }
        Ok(overlay)
    }
}

#[derive(Default)]
struct OccurrenceMap {
    insertions: BTreeMap<usize, usize>,
    reserved: BTreeSet<usize>,
}

impl OccurrenceMap {
    fn translate(&self, occurrence: usize) -> usize {
        if let Some(&mapped) = self.insertions.get(&occurrence) {
            return mapped;
        }
        // Keep each upstream reference's rank among unreserved slots, even after it disappears.
        let mut rank = occurrence - self.insertions.range(..occurrence).count();
        for &slot in &self.reserved {
            if slot > rank {
                break;
            }
            rank += 1;
        }
        rank
    }
}

impl RuleOverlay {
    fn move_refs(&self) -> impl Iterator<Item = &RuleRef> {
        self.moves
            .iter()
            .flat_map(|mv| std::iter::once(&mv.rule).chain(mv.placement.anchor()))
    }

    fn insertion_ids(&self) -> impl DoubleEndedIterator<Item = &RuleRef> {
        self.moves
            .iter()
            .filter(|m| m.placement.is_insertion())
            .map(|m| &m.rule)
    }

    fn needs_translation(&self) -> bool {
        let stable = self.insertion_ids().map(|id| id.occurrence);
        !self.legacy_occurrences.is_empty() && stable.ne(self.legacy_occurrences.iter().copied())
    }

    // On disk the moves use consecutive IDs and the side list holds stable IDs, in insertion order.
    // In memory their roles are reversed. Validate the entire mapping before changing any reference.
    fn swap_occurrences(&mut self) {
        let targets = std::mem::take(&mut self.legacy_occurrences);
        let mut maps = BTreeMap::<String, OccurrenceMap>::new();
        if self.insertion_ids().count() != targets.len() {
            return;
        }
        for (id, &target) in self.insertion_ids().zip(&targets) {
            let map = maps.entry(id.rule.clone()).or_default();
            if map.insertions.insert(id.occurrence, target).is_some()
                || !map.reserved.insert(target)
            {
                return;
            }
        }
        self.legacy_occurrences = self.insertion_ids().map(|id| id.occurrence).collect();
        let translate = |id: &mut RuleRef| {
            if let Some(map) = maps.get(&id.rule) {
                id.occurrence = map.translate(id.occurrence);
            }
        };
        for mv in &mut self.moves {
            translate(&mut mv.rule);
            match &mut mv.placement {
                RulePlacement::BeforeFirstFallback {
                    anchor: Some(anchor),
                }
                | RulePlacement::Before { anchor }
                | RulePlacement::After { anchor } => translate(anchor),
                _ => {}
            }
        }
        self.disabled_rules.iter_mut().for_each(translate);
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.added_rules.is_empty() && self.moves.is_empty() && self.disabled_rules.is_empty()
    }

    pub fn record_append(&mut self, rule: &str) {
        let trimmed = rule.trim();
        if !trimmed.is_empty() {
            self.added_rules.push(trimmed.to_string());
        }
    }

    pub fn insert_user_rule(&mut self, rule: &str, base: &[String]) {
        let raw = rule.trim();
        if raw.is_empty() {
            return;
        }
        let mut occurrence = lines(base, &self.added_rules).filter(|&r| r == raw).count();
        let referenced: HashSet<_> = self
            .move_refs()
            .chain(&self.disabled_rules)
            .filter(|id| id.rule == raw)
            .map(|id| id.occurrence)
            .collect();
        while referenced.contains(&occurrence) {
            occurrence += 1;
        }
        self.added_rules.push(raw.to_owned());
        self.moves.push(RuleMove {
            rule: RuleRef::new(raw, occurrence),
            placement: RulePlacement::BeforeFirstFallback { anchor: None },
        });
        self.refresh_fallback_anchors(base);
    }

    #[must_use]
    pub fn has_insertions(&self) -> bool {
        self.insertion_ids().next().is_some()
    }

    #[must_use]
    pub fn needs_fallback_migration(&self) -> bool {
        self.has_insertions() && self.legacy_occurrences.is_empty()
    }

    pub fn finish_filtered_moves(&mut self) {
        self.filtered_moves = 0;
    }

    /// Keep the placement used by earlier versions in sync with the current profile.
    pub fn refresh_fallback_anchors(&mut self, base: &[String]) {
        self.replay(base, None);
    }

    fn replay(&mut self, base: &[String], removed: Option<&HashSet<String>>) {
        let reorder = removed.is_some();
        let last = self.moves.iter().rposition(|m| m.placement.is_insertion());
        let mut start = last.map_or(0, |i| i + 1);
        if removed.is_some_and(|names| !names.is_empty()) {
            start = start.max(self.moves.len().saturating_sub(self.filtered_moves));
        }
        if !reorder && last.is_none() {
            return;
        }
        let mode = PlacementMode::Meow;
        // Unreferenced runs never change order. One gap preserves their position for no-op detection.
        let refs = self.move_refs().map(|id| (id.rule.as_str(), 0usize));
        let mut tracked: BTreeMap<_, _> = refs.collect();
        let mut items = Vec::with_capacity(base.len() + self.added_rules.len());
        let mut gap = false;
        for raw in lines(base, &[]) {
            let relevant = tracked.contains_key(raw) || fallback_kind(raw, mode);
            if relevant || (reorder && !gap) {
                items.push((0, raw));
            }
            gap = !relevant;
        }
        items.extend(lines(&[], &self.added_rules).map(|s| (0, s)));
        let mut next = numbering(self, items.len());
        for (n, raw) in &mut items {
            *n = next(raw);
            if let Some(count) = tracked.get_mut(*raw) {
                *count += 1;
            }
        }
        drop(next);
        if last.is_some() {
            // Legacy insertions are the last copies, regardless of their stable IDs.
            let legacy = |id: &RuleRef| {
                let count = tracked.get_mut(id.rule.as_str())?;
                *count = count.checked_sub(1)?;
                Some(*count)
            };
            let ids: Option<Vec<_>> = self.insertion_ids().rev().map(legacy).collect();
            self.legacy_occurrences = ids.unwrap_or_default().into();
            self.legacy_occurrences.reverse();
        }
        let disabled = disabled_index(&self.disabled_rules);
        let mut prior = None;
        for (i, mv) in self.moves.iter_mut().enumerate() {
            if reorder && i == start {
                prior = Some(items.clone());
            }
            let target = mv.apply(&mut items, mode, &disabled, |k| *k);
            if let RulePlacement::BeforeFirstFallback { anchor } = &mut mv.placement {
                let (occurrence, raw) = target.map(|i| items[i]).unwrap_or_else(|| mv.rule.key());
                *anchor = Some(RuleRef::new(raw, occurrence));
            }
        }
        // Find the most recent matching visible order. Older edits can still affect hidden rows.
        if let (Some(mut order), Some(hidden)) = (prior, removed) {
            let visible = |id: &&RuleKey| !rule_references_provider(id.1, hidden);
            items.retain(|id| visible(&id));
            let mut undo = None;
            let mut active = Vec::with_capacity(self.moves.len() - start);
            for (i, mv) in self.moves[start..].iter().enumerate() {
                if order.iter().filter(visible).eq(&items) {
                    undo = Some(i);
                }
                active.push(mv.apply(&mut order, mode, &disabled, |k| *k).is_some());
            }
            if let Some(i) = undo {
                let mut active = active.into_iter().skip(i);
                self.moves
                    .extract_if(start + i.., |_| active.next().unwrap_or_default())
                    .for_each(drop);
            }
            if !hidden.is_empty() {
                self.filtered_moves = self.moves.len() - start;
            }
        }
    }

    pub fn record_move(&mut self, rule: RuleRef, placement: RulePlacement, base: &[String]) {
        self.record_visible_move(rule, placement, base, &HashSet::new());
    }

    pub fn record_visible_move(
        &mut self,
        rule: RuleRef,
        placement: RulePlacement,
        base: &[String],
        removed: &HashSet<String>,
    ) {
        if rule.rule.is_empty() || placement.anchor() == Some(&rule) {
            return;
        }
        let filtered = !removed.is_empty();
        let rules = || lines(base, &self.added_rules);
        let present = |id: &RuleRef| id.occurrence < rules().filter(|&r| r == id.rule).count();
        if !filtered
            && let Some(last) = self.moves.last()
            && last.rule == rule
            && !last.placement.is_insertion()
            && last.placement.anchor().is_none_or(present)
        {
            self.moves.pop();
        }
        let prior = self.filtered_moves.min(self.moves.len());
        self.filtered_moves = if filtered { prior + 1 } else { 0 };
        let reorder = filtered || !self.insertion_ids().any(|id| *id == rule);
        self.moves.push(RuleMove { rule, placement });
        self.replay(base, reorder.then_some(removed));
    }

    pub fn set_disabled(&mut self, rule: RuleRef, disabled: bool) {
        if !disabled {
            self.disabled_rules.retain(|r| r != &rule);
        } else if !self.disabled_rules.contains(&rule) {
            self.disabled_rules.push(rule);
        }
    }
}

/// A single resolved runtime rule entry with its stable identity and disabled flag.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedRule {
    pub id: RuleRef,
    pub disabled: bool,
}

impl ResolvedRule {
    #[must_use]
    pub fn raw(&self) -> &str {
        &self.id.rule
    }
}

/// Classification of a live `/rules` slot after alignment with [`ResolvedRules`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LiveRuleSlot {
    /// Auto-injected highest-priority `/etc/hosts` `DIRECT` prefix rule (locked at top).
    SystemHostsPrefix,
    /// Subscription or user-managed rule tracked by [`RuleOverlay`].
    Managed(RuleRef),
}

/// Result of merging a `RuleOverlay` onto a list of base rules, optionally preceded by
/// auto-injected highest-priority prefix rules (such as `/etc/hosts` `DOMAIN,<host>,DIRECT`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResolvedRules {
    pub prefix_rules: Vec<String>,
    pub entries: Vec<ResolvedRule>,
}

impl ResolvedRules {
    #[must_use]
    pub fn with_prefix_rules(mut self, prefix_rules: Vec<String>) -> Self {
        self.prefix_rules = prefix_rules;
        self
    }

    pub fn iter_raw_rules(&self) -> impl Iterator<Item = &String> {
        self.prefix_rules
            .iter()
            .chain(self.entries.iter().map(|e| &e.id.rule))
    }

    #[must_use]
    pub fn raw_rules(&self) -> Vec<String> {
        self.iter_raw_rules().cloned().collect()
    }

    #[must_use]
    pub fn meow_rule_count(&self) -> usize {
        let live = |e: &&ResolvedRule| !rule_kind(e.raw()).eq_ignore_ascii_case("final");
        self.prefix_rules.len() + self.entries.iter().filter(live).count()
    }

    #[must_use]
    pub fn has_disabled(&self) -> bool {
        self.entries.iter().any(|e| e.disabled)
    }

    /// Maps each live `/rules` index to its index in `self.entries`.
    ///
    /// Leading `prefix_rules` map to `None` so auto-injected `/etc/hosts` `DIRECT` rules never
    /// shift or alias user `RuleOverlay` indices. Falls back to subsequence alignment when the
    /// core skipped an unparseable rule line from the subscription.
    #[must_use]
    pub fn align_with_live(&self, live: &[RuleEntry]) -> Vec<Option<usize>> {
        self.managed_indices(live).collect()
    }

    fn managed_indices(&self, live: &[RuleEntry]) -> impl Iterator<Item = Option<usize>> {
        let prefix = self.prefix_rules.len();
        let mut pairs = self.prefix_rules.iter().zip(live);
        let positional = live.len() == prefix + self.entries.len()
            && pairs.all(|(raw, rule)| rule_matches_entry(raw, rule));
        let mut aligned = self.aligned_indices(live);
        (0..live.len()).map(move |i| {
            let index = if positional { i } else { aligned.next()?? };
            index.checked_sub(prefix)
        })
    }

    /// Strict YAML indices including locked prefixes. Unknown entries leave the managed cursor in place.
    pub fn aligned_indices(&self, live: &[RuleEntry]) -> impl Iterator<Item = Option<usize>> {
        let mut prefixes = self.prefix_rules.iter().enumerate();
        let mut cursor = 0;
        live.iter().map(move |rule| {
            if let Some((index, _)) = prefixes.find(|(_, raw)| rule_matches_entry(raw, rule)) {
                return Some(index);
            }
            let mut remaining = self.entries[cursor..].iter();
            let index = cursor + remaining.position(|r| rule_matches_entry(r.raw(), rule))?;
            cursor = index + 1;
            Some(self.prefix_rules.len() + index)
        })
    }

    /// Classifies each live rule as locked, managed, or unrecognized.
    #[must_use]
    pub fn align_slots_with_live(&self, live: &[RuleEntry]) -> Vec<Option<LiveRuleSlot>> {
        self.aligned_indices(live)
            .map(|i| self.slot_at(None, i?))
            .collect()
    }

    /// Resolves the [`LiveRuleSlot`] for a live `/rules` index.
    #[must_use]
    pub fn slot_at(&self, live: Option<&[RuleEntry]>, index: usize) -> Option<LiveRuleSlot> {
        let index = match live {
            Some(rules) => self.aligned_indices(rules).nth(index)??,
            None => index,
        };
        let Some(i) = index.checked_sub(self.prefix_rules.len()) else {
            return Some(LiveRuleSlot::SystemHostsPrefix);
        };
        Some(LiveRuleSlot::Managed(self.entries.get(i)?.id.clone()))
    }

    /// Returns the live `/rules` index of the first managed (non-prefix) rule, if any.
    #[must_use]
    pub fn first_managed_live_index(&self, live: Option<&[RuleEntry]>) -> Option<usize> {
        match live {
            Some(live_rules) => self
                .aligned_indices(live_rules)
                .position(|slot| slot.is_some_and(|i| i >= self.prefix_rules.len())),
            None => (!self.entries.is_empty()).then_some(self.prefix_rules.len()),
        }
    }

    /// Resolves the stable `RuleRef` for a live `/rules` index.
    #[must_use]
    pub fn rule_ref_at(&self, live: Option<&[RuleEntry]>, index: usize) -> Option<RuleRef> {
        match self.slot_at(live, index) {
            Some(LiveRuleSlot::Managed(rule_ref)) => Some(rule_ref),
            _ => None,
        }
    }

    /// Computes live `/rules` indices that must be marked `disabled: true` via `PATCH /rules/disable`.
    #[must_use]
    pub fn live_disabled_indices(&self, live: &[RuleEntry]) -> Vec<usize> {
        self.managed_indices(live)
            .enumerate()
            .filter_map(|(live_idx, index)| self.entries[index?].disabled.then_some(live_idx))
            .collect()
    }
}

/// Applies `overlay` onto `base_rules` deterministically without mutating the source list.
#[must_use]
pub fn apply_rule_overlay(base_rules: &[String], overlay: Option<&RuleOverlay>) -> ResolvedRules {
    resolve_overlay(base_rules, overlay, PlacementMode::Standard)
}

/// Meow 0.30 ignores FINAL lines. Keep them in the profile without using them as live anchors.
#[must_use]
pub fn apply_meow_rule_overlay(
    base_rules: &[String],
    overlay: Option<&RuleOverlay>,
) -> ResolvedRules {
    resolve_overlay(base_rules, overlay, PlacementMode::Meow)
}

/// Reconstruct the exact-anchor order used by an older resident during app handoff.
#[must_use]
pub fn apply_legacy_meow_rule_overlay(
    base_rules: &[String],
    overlay: Option<&RuleOverlay>,
) -> ResolvedRules {
    resolve_overlay(base_rules, overlay, PlacementMode::Legacy)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PlacementMode {
    Standard,
    Meow,
    Legacy,
}

fn resolve_overlay(
    base_rules: &[String],
    overlay: Option<&RuleOverlay>,
    mode: PlacementMode,
) -> ResolvedRules {
    let empty = RuleOverlay::default();
    let ov = overlay.unwrap_or(&empty);
    let disabled = disabled_index(&ov.disabled_rules);
    let mut entries = Vec::with_capacity(base_rules.len() + ov.added_rules.len());
    entries.extend(lines(base_rules, &ov.added_rules).map(|rule| ResolvedRule {
        id: RuleRef::new(rule, 0),
        disabled: false,
    }));
    let mut next = numbering(ov, entries.len());
    for e in &mut entries {
        e.id.occurrence = next(&e.id.rule);
        e.disabled = disabled(e.id.key());
    }
    drop(next);
    for mv in &ov.moves {
        mv.apply(&mut entries, mode, &disabled, |e| e.id.key());
    }
    ResolvedRules {
        prefix_rules: Vec::new(),
        entries,
    }
}

fn disabled_index(ids: &[RuleRef]) -> impl Fn(RuleKey) -> bool {
    let index = (ids.len() > 8).then(|| ids.iter().map(RuleRef::key).collect::<HashSet<_>>());
    move |key| match &index {
        Some(set) => set.contains(&key),
        None => ids.iter().any(|id| id.key() == key),
    }
}

fn fallback_kind(raw: &str, mode: PlacementMode) -> bool {
    match raw.as_bytes().first() {
        Some(b'M' | b'm') => rule_kind(raw).eq_ignore_ascii_case("match"),
        Some(b'F' | b'f') if mode == PlacementMode::Standard => {
            rule_kind(raw).eq_ignore_ascii_case("final")
        }
        _ => false,
    }
}

fn lines<'a>(base: &'a [String], added: &'a [String]) -> impl DoubleEndedIterator<Item = &'a str> {
    base.iter()
        .chain(added)
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
}

fn numbering<'a, S: ?Sized + AsRef<str> + Eq + std::hash::Hash + 'a>(
    ov: &RuleOverlay,
    size: usize,
) -> impl FnMut(&'a S) -> usize {
    let mut slots = BTreeMap::<&str, Vec<usize>>::new();
    for id in ov.insertion_ids() {
        slots.entry(&id.rule).or_default().push(id.occurrence);
    }
    // Match from the end so legacy appends predating insertion records keep their old numbering.
    let mut assigned = Vec::new();
    let mut reserved = BTreeSet::new();
    if !slots.is_empty() {
        for key in lines(&[], &ov.added_rules).rev() {
            let n = slots.get_mut(key).and_then(Vec::pop);
            assigned.push(n.filter(|&n| reserved.insert((n, key))));
        }
    }
    // Borrow owned strings as thin keys in the full build and slices during replay.
    let mut counts = HashMap::new();
    let upstream = std::iter::repeat_n(None, size - assigned.len());
    let mut slots = upstream.chain(assigned.into_iter().rev());
    move |key| {
        if let Some(n) = slots.next().flatten() {
            return n;
        }
        // Avoid allocating a full table for a profile with only one or two distinct lines.
        if !counts.is_empty() && counts.len() == counts.capacity() {
            counts.reserve(size - counts.len());
        }
        let next = counts.entry(key).or_insert(0);
        while reserved.contains(&(*next, key.as_ref())) {
            *next += 1;
        }
        *next += 1;
        *next - 1
    }
}

impl RuleMove {
    // For insertion records, return the concrete fallback's index after the move.
    fn apply<T>(
        &self,
        items: &mut [T],
        mode: PlacementMode,
        disabled: impl Fn(RuleKey) -> bool,
        key: impl Fn(&T) -> RuleKey<'_>,
    ) -> Option<usize> {
        let position = |id: &RuleRef| items.iter().rposition(|item| key(item) == id.key());
        let src = position(&self.rule)?;
        let fallback = || {
            items.iter().position(|item| {
                let id = key(item);
                fallback_kind(id.1, mode) && id != self.rule.key() && !disabled(id)
            })
        };
        let target = match &self.placement {
            RulePlacement::Top => 0,
            RulePlacement::BeforeFirstFallback { anchor } if mode == PlacementMode::Legacy => {
                position(anchor.as_ref()?)?
            }
            RulePlacement::BeforeFirstFallback { .. } => fallback()?,
            RulePlacement::Before { anchor } => match position(anchor) {
                Some(i) => i,
                None if mode != PlacementMode::Legacy && anchor.is_fallback() => fallback()?,
                None => return None,
            },
            RulePlacement::After { anchor } => position(anchor)? + 1,
        };
        if src < target {
            items[src..target].rotate_left(1);
            Some(target)
        } else {
            items[target..=src].rotate_right(1);
            Some(target + 1)
        }
    }
}

fn canonical_rule_type(s: &str) -> String {
    let mut norm: String = s
        .bytes()
        .filter(u8::is_ascii_alphanumeric)
        .map(|c| char::from(c.to_ascii_lowercase()))
        .collect();
    // `meow` reports both IP-CIDR and IP-CIDR6 as `IPCIDR` (and likewise for SRC-IP-CIDR6).
    if matches!(norm.as_str(), "ipcidr6" | "srcipcidr6") {
        norm.pop();
    }
    norm
}

/// Strips a single outer matching pair of parentheses if the opening `(` at byte 0 closes at the end.
fn strip_outer_parens(s: &str) -> &str {
    let s = s.trim();
    let Some(inner) = s.strip_prefix('(').and_then(|s| s.strip_suffix(')')) else {
        return s;
    };
    let mut depth = 0usize;
    for byte in inner.bytes() {
        match byte {
            b'(' => depth += 1,
            b')' if depth == 0 => return s,
            b')' => depth -= 1,
            _ => {}
        }
    }
    if depth == 0 { inner.trim() } else { s }
}

/// Splits top-level commas outside balanced parentheses (handles Clash `AND`/`OR`/`NOT` rules).
fn split_top_level<'a>(raw: &'a str, op: &'a str) -> impl Iterator<Item = &'a str> {
    let mut remaining = Some(raw);
    std::iter::from_fn(move || {
        let input = remaining.take()?;
        let mut depth = 0usize;
        for (idx, ch) in input.bytes().enumerate() {
            match ch {
                b'(' => depth += 1,
                b')' => depth = depth.saturating_sub(1),
                _ if depth == 0
                    && (ch == b','
                        || (op != "," && input.as_bytes()[idx..].starts_with(op.as_bytes()))) =>
                {
                    remaining = Some(&input[idx + if ch == b',' { 1 } else { op.len() }..]);
                    return Some(input[..idx].trim());
                }
                _ => {}
            }
        }
        Some(input.trim())
    })
}

/// Checks rule predicates only, so names in the action or a regular expression never match.
#[must_use]
pub fn rule_references_provider(rule: &str, names: &HashSet<String>) -> bool {
    fn matches(raw: &str, names: &HashSet<String>, depth: usize) -> bool {
        let Some((kind, rest)) = raw.split_once(',') else {
            return false;
        };
        let kind = kind.trim();
        if kind.eq_ignore_ascii_case("RULE-SET") {
            return names.contains(rest.split(',').next().unwrap_or_default().trim());
        }
        let nested = ["AND", "OR", "NOT", "SUB-RULE"];
        if depth == 0 || !nested.iter().any(|k| kind.eq_ignore_ascii_case(k)) {
            return false;
        }
        let condition = strip_outer_parens(split_top_level(rest, ",").next().unwrap_or_default());
        if kind.eq_ignore_ascii_case("SUB-RULE") {
            return matches(strip_outer_parens(condition), names, depth - 1);
        }
        split_top_level(condition, ",")
            .any(|term| matches(strip_outer_parens(term), names, depth - 1))
    }
    // Meow limits logical predicates to 64 levels.
    !names.is_empty() && matches(rule, names, 64)
}

fn canonicalize_subrule(term: &str) -> String {
    let inner = strip_outer_parens(term);
    let mut parts = split_top_level(inner, ",");
    let (Some(ty), Some(payload)) = (parts.next(), parts.next()) else {
        return inner.to_ascii_lowercase();
    };
    let ctype = canonical_rule_type(ty);
    let normalized = canonical_payload(&ctype, payload);
    format!("({ctype},{normalized})")
}

fn canonical_payload(kind: &str, payload: &str) -> String {
    match kind {
        "not" => {
            let inner = strip_outer_parens(payload);
            let sub = inner.strip_prefix('!').unwrap_or(inner);
            format!("(!{})", canonicalize_subrule(sub))
        }
        "and" | "or" => {
            let op = if kind == "and" { "&&" } else { "||" };
            let terms: Vec<_> = split_top_level(strip_outer_parens(payload), op)
                .map(canonicalize_subrule)
                .collect();
            format!("({})", terms.join(&format!(" {op} ")))
        }
        "domain" | "domainsuffix" | "domainkeyword" | "geoip" | "network" | "ipcidr"
        | "srcipcidr" | "dstport" | "srcport" | "inport" | "intype" | "inname" => {
            payload.trim().to_ascii_lowercase()
        }
        _ => payload.trim().to_owned(),
    }
}

pub(crate) fn kind_matches(raw: &str, expected: &str) -> bool {
    raw.eq_ignore_ascii_case(expected)
        || (raw.len() > expected.len()
            && raw
                .bytes()
                .filter(|&b| b != b'-')
                .map(|b| b.to_ascii_lowercase())
                .eq(expected.bytes().map(|b| b.to_ascii_lowercase())))
}

fn rule_matches_entry(raw: &str, entry: &RuleEntry) -> bool {
    let mut simple = raw.split(',');
    let mut nested = raw.contains('(').then(|| split_top_level(raw, ","));
    let mut next = || match &mut nested {
        Some(fields) => fields.next(),
        None => simple.next(),
    };
    let (Some(kind), Some(second)) = (next(), next()) else {
        return false;
    };
    let (payload, proxy) = next().map_or(("", second), |proxy| (second, proxy));
    if proxy != entry.proxy && proxy.trim() != entry.proxy.trim() {
        return false;
    }
    if payload == entry.payload && kind_matches(kind, &entry.rule_type) {
        return true;
    }
    let live = entry.payload.trim();
    // Only AND, OR and NOT can change more than the payload's ASCII casing.
    if !payload.trim().eq_ignore_ascii_case(live)
        && kind
            .bytes()
            .filter(u8::is_ascii_alphanumeric)
            .nth(3)
            .is_some()
    {
        return false;
    }
    let kind = canonical_rule_type(kind);
    kind == canonical_rule_type(&entry.rule_type)
        && canonical_payload(&kind, payload) == canonical_payload(&kind, live)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::RuleExtra;

    fn strs(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    fn entry(index: usize, rule_type: &str, payload: &str, proxy: &str) -> RuleEntry {
        RuleEntry {
            index,
            rule_type: rule_type.into(),
            payload: payload.into(),
            proxy: proxy.into(),
            size: -1,
            extra: RuleExtra::default(),
        }
    }

    #[test]
    fn provider_references_respect_condition_boundaries_and_the_core_depth_limit() {
        let removed = HashSet::from(["news".to_owned()]);
        for rule in [
            "RULE-SET,news,REJECT,no-resolve",
            " rule-set , news , DIRECT",
            "SUB-RULE,(RULE-SET,news),traffic",
            "SUB-RULE,((RULE-SET,news)),traffic",
            "SUB-RULE,(AND,((NETWORK,tcp),(RULE-SET,news,no-resolve))),traffic",
            "OR,((NETWORK,udp),(NOT,((RULE-SET,news)))),DIRECT",
        ] {
            assert!(rule_references_provider(rule, &removed), "{rule}");
            assert!(!rule_references_provider(rule, &HashSet::new()));
        }
        for rule in [
            "",
            "RULE-SET",
            "RULE-SET,News,DIRECT",
            "RULE-SET,news2,REJECT",
            "DOMAIN,RULE-SET,news",
            "SUB-RULE,(NETWORK,tcp),news",
            "DOMAIN-REGEX,(RULE-SET,news),REJECT",
            "AND,((DOMAIN-REGEX,(RULE-SET,news)),(NETWORK,tcp)),REJECT",
            "SUB-RULE,(DOMAIN-REGEX,(RULE-SET,news)),traffic",
            "AND,((DOMAIN,z.test),(RULE-SET,sports)),news",
            "NOT,((RULE-SET,sports)),REJECT",
            "AND,(DOMAIN",
        ] {
            assert!(!rule_references_provider(rule, &removed), "{rule}");
        }
        let deep = |n| {
            format!(
                "{}RULE-SET,news{},REJECT",
                "NOT,((".repeat(n),
                "))".repeat(n)
            )
        };
        assert!(rule_references_provider(&deep(64), &removed));
        assert!(!rule_references_provider(&deep(4096), &removed));
    }

    #[test]
    fn strict_alignment_preserves_yaml_positions_across_skipped_and_unknown_rules() {
        for size in [1, 16, 8193] {
            let mut base = vec!["DOMAIN,a,DIRECT".to_owned(); size];
            base.insert(size / 2, "FINAL,REJECT".into());
            let resolved = apply_meow_rule_overlay(&base, None)
                .with_prefix_rules(strs(&["DOMAIN,local,DIRECT"]));
            let mut live = vec![entry(0, "Domain", "local", "DIRECT")];
            for i in 0..size {
                if i == size / 2 {
                    live.push(entry(live.len(), "Domain", "unknown", "DIRECT"));
                }
                live.push(entry(live.len(), "Domain", "a", "DIRECT"));
            }
            let mut indices = resolved.aligned_indices(&live);
            assert_eq!(indices.next(), Some(Some(0)));
            let slots = resolved.align_slots_with_live(&live);
            assert_eq!(slots[0], Some(LiveRuleSlot::SystemHostsPrefix));
            for (i, slot) in slots.iter().enumerate().skip(1) {
                if i == size / 2 + 1 {
                    assert_eq!(indices.next(), Some(None));
                    assert_eq!(*slot, None);
                } else {
                    assert_eq!(indices.next(), Some(Some(i)));
                    let occurrence = i - 1 - usize::from(i > size / 2 + 1);
                    let id = RuleRef::new("DOMAIN,a,DIRECT", occurrence);
                    assert_eq!(*slot, Some(LiveRuleSlot::Managed(id)));
                }
            }
            assert_eq!(indices.next(), None);
            assert_eq!(resolved.raw_rules()[size / 2 + 1], "FINAL,REJECT");
        }
    }

    #[test]
    fn replay_keeps_unreferenced_runs_and_never_matches_a_blank_move() {
        let base = strs(&["A", "b", "c", " ", "d", "e"]);
        let first = RuleRef::new("A", 0);
        let mut overlay = RuleOverlay::default();
        overlay.record_move(RuleRef::new("", 0), RulePlacement::Top, &base);
        assert!(overlay.is_empty());
        overlay.record_move(
            first.clone(),
            RulePlacement::After {
                anchor: RuleRef::new("d", 0),
            },
            &base,
        );
        assert_eq!(
            apply_rule_overlay(&base, Some(&overlay)).raw_rules(),
            ["b", "c", "d", "A", "e"]
        );
        overlay.record_move(first, RulePlacement::Top, &base);
        assert!(overlay.is_empty());
    }

    #[test]
    fn disabled_index_skips_only_the_exact_fallback_copies() {
        let mut base = vec!["MATCH,X".to_string(); 24];
        let mut overlay = RuleOverlay::default();
        for occurrence in 0..20 {
            overlay.set_disabled(RuleRef::new("MATCH,X", occurrence), true);
        }
        overlay.insert_user_rule("DOMAIN,猫,A", &base);
        base.insert(10, "FINAL,Y".to_string());
        overlay.refresh_fallback_anchors(&base);
        let current = apply_meow_rule_overlay(&base, Some(&overlay));
        assert_eq!(
            current,
            apply_legacy_meow_rule_overlay(&base, Some(&overlay))
        );
        assert_eq!(current.entries[21].raw(), "DOMAIN,猫,A");
        assert_eq!(current.entries[22].id.occurrence, 20);
        assert_eq!(current.entries.iter().filter(|e| e.disabled).count(), 20);
        assert_eq!(
            apply_rule_overlay(&base, Some(&overlay)).entries[10].raw(),
            "DOMAIN,猫,A"
        );
    }

    #[test]
    fn resolved_text_follows_the_identity_for_every_projection() {
        let base = strs(&["  DOMAIN,猫.test,A  ", "", "DOMAIN,猫.test,A"]);
        let mut resolved =
            apply_rule_overlay(&base, None).with_prefix_rules(strs(&["DOMAIN,locked,DIRECT"]));
        let mut copy = resolved.clone();
        copy.entries[0].id.rule = "MATCH,B".into();
        assert_eq!(copy.entries[0].raw(), "MATCH,B");
        assert_eq!(
            copy.raw_rules(),
            ["DOMAIN,locked,DIRECT", "MATCH,B", "DOMAIN,猫.test,A"]
        );
        assert_eq!(copy.entries[1].id.occurrence, 1);
        resolved.entries[0].disabled = true;
        assert_eq!(resolved.entries[0].raw(), "DOMAIN,猫.test,A");
        assert_eq!(
            resolved.iter_raw_rules().nth(1),
            Some(&resolved.entries[0].id.rule)
        );
        assert!(!copy.has_disabled());
    }

    #[test]
    fn large_merge_preserves_ids_across_copy_boundaries_and_scopes() {
        let raw = "DOMAIN,猫.test,直连";
        let count = 16_384;
        let base = vec![format!("　{raw}\t"); count];
        let mut overlay = RuleOverlay::default();
        overlay.insert_user_rule(raw, &base[..3]);
        let user = RuleRef::new(raw, 3);
        let last = RuleRef::new(raw, count);
        overlay.record_move(last.clone(), RulePlacement::Top, &base);
        for id in [user.clone(), last.clone(), RuleRef::new(raw, 0)] {
            overlay.set_disabled(id, true);
        }
        let merged = apply_rule_overlay(&base, Some(&overlay));
        assert_eq!(merged.entries.len(), count + 1);
        assert_eq!(merged.entries[0].id, last);
        assert_eq!(merged.entries[count].id, user);
        for (i, entry) in merged.entries.iter().enumerate() {
            assert_eq!(entry.raw(), raw);
            assert_eq!(entry.id.rule, raw);
            assert_eq!(entry.disabled, matches!(i, 0 | 1) || i == count);
            if i > 0 && i < count {
                assert_eq!(entry.id.occurrence, if i <= 3 { i - 1 } else { i });
            }
        }
        let mut with_blanks = base.clone();
        with_blanks.insert(6000, "　".into());
        assert_eq!(apply_rule_overlay(&with_blanks, Some(&overlay)), merged);
        let other = apply_rule_overlay(&base, None);
        assert!(!other.has_disabled());
        assert!(
            other
                .entries
                .iter()
                .enumerate()
                .all(|(i, e)| e.id.occurrence == i)
        );
        assert_eq!(apply_rule_overlay(&base, Some(&overlay)), merged);
    }

    #[test]
    fn missing_and_self_anchors_preserve_disabled_fallback_order_by_mode() {
        let base = strs(&[
            "mAtCh,A",
            "MATCH,A",
            "fiNal,B",
            "MATCH,C",
            "坏(,值",
            "DOMAIN,a,X",
        ]);
        let mut overlay = RuleOverlay::default();
        for raw in &base[..2] {
            overlay.set_disabled(RuleRef::new(raw, 0), true);
        }
        let before = |rule: &str, anchor: &str| RuleMove {
            rule: RuleRef::new(rule, 0),
            placement: RulePlacement::Before {
                anchor: RuleRef::new(anchor, 0),
            },
        };
        overlay.moves = vec![
            before(&base[3], &base[3]),
            before(&base[4], "MISSING"),
            before(&base[5], "  Final ,old"),
        ];
        for (resolve, index) in [
            (
                apply_rule_overlay as fn(&[String], Option<&RuleOverlay>) -> ResolvedRules,
                2,
            ),
            (apply_meow_rule_overlay, 3),
            (apply_legacy_meow_rule_overlay, 5),
        ] {
            let resolved = resolve(&base, Some(&overlay));
            let mut expected = base.clone();
            let moved = expected.remove(5);
            expected.insert(index, moved);
            assert_eq!(resolved.raw_rules(), expected);
            assert!(
                resolved
                    .entries
                    .iter()
                    .enumerate()
                    .all(|(i, e)| e.disabled == (i < 2))
            );
        }
    }

    #[test]
    fn duplicate_insertions_claim_the_last_nonempty_copy_only_once() {
        let raw = "DOMAIN,例子,A";
        let mut overlay = RuleOverlay {
            added_rules: strs(&[raw, "  ", raw]),
            ..RuleOverlay::default()
        };
        let insertion = RuleMove {
            rule: RuleRef::new(raw, 0),
            placement: RulePlacement::BeforeFirstFallback { anchor: None },
        };
        overlay.moves = vec![insertion.clone(), insertion];
        overlay.disabled_rules = vec![RuleRef::new(raw, 0), RuleRef::new(raw, 0)];
        let base = strs(&["", raw, "domain,例子,A", "MATCH,X"]);
        overlay.refresh_fallback_anchors(&base);
        let merged = apply_rule_overlay(&base, Some(&overlay));
        assert_eq!(
            merged
                .entries
                .iter()
                .map(|e| (e.id.key(), e.disabled))
                .collect::<Vec<_>>(),
            [
                ((1, raw), false),
                ((0, "domain,例子,A"), false),
                ((0, raw), true),
                ((0, "MATCH,X"), false),
                ((2, raw), false)
            ]
        );
        assert_eq!(*overlay.legacy_occurrences, [1, 2]);
    }

    #[test]
    fn positional_disabled_mapping_stays_separate_from_strict_live_identity() {
        let mut overlay = RuleOverlay::default();
        overlay.set_disabled(RuleRef::new("DOMAIN,a,A", 0), true);
        let resolved = apply_rule_overlay(&strs(&["DOMAIN,a,A", "MATCH,B"]), Some(&overlay))
            .with_prefix_rules(strs(&["DOMAIN,p,DIRECT"]));
        let mut live = [
            entry(0, "Domain", "p", "DIRECT"),
            entry(1, "Alien", "", "A"),
            entry(2, "Match", "", "B"),
        ];
        assert_eq!(resolved.align_with_live(&live), [None, Some(0), Some(1)]);
        assert_eq!(resolved.live_disabled_indices(&live), [1]);
        assert_eq!(resolved.slot_at(Some(&live), 1), None);
        assert_eq!(resolved.first_managed_live_index(Some(&live)), Some(2));
        live[0].payload = "unknown".into();
        assert_eq!(resolved.align_with_live(&live), [None, None, Some(1)]);
        assert!(resolved.live_disabled_indices(&live).is_empty());
    }

    #[test]
    fn matching_preserves_case_sensitive_payloads_and_nonstandard_logic_spellings() {
        let process = entry(0, "ProcessName", "Foo", "Group");
        assert!(rule_matches_entry(
            " process-name , Foo , Group ,extra",
            &process
        ));
        assert!(!rule_matches_entry("PROCESS-NAME,foo,Group", &process));
        assert!(!rule_matches_entry("PROCESS-NAME,Foo,group", &process));
        assert!(rule_matches_entry(
            "S-R-C-IP-CIDR6,ABCD::/32,A,no-resolve",
            &entry(0, "SrcIpCidr", "abcd::/32", "A")
        ));
        assert!(rule_matches_entry(
            "A_N-D,((DOMAIN,a),(DST-PORT,80)),A",
            &entry(0, "AND", "((Domain,A) && (DstPort,80))", "A")
        ));
        assert_eq!(strip_outer_parens("(a)(b)"), "(a)(b)");
        assert_eq!(strip_outer_parens("((中文)"), "((中文)");
    }

    #[test]
    fn occurrence_translation_is_atomic_and_reversible_for_moves_and_anchors() {
        let mut overlay = RuleOverlay::default();
        let raw = "DOMAIN,a,A";
        let old = strs(&[raw, raw, "MATCH,B"]);
        overlay.insert_user_rule(raw, &old);
        overlay.insert_user_rule(raw, &old);
        overlay.set_disabled(RuleRef::new(raw, 2), true);
        overlay.record_move(
            RuleRef::new(raw, 0),
            RulePlacement::Before {
                anchor: RuleRef::new(raw, 3),
            },
            &old,
        );
        overlay.refresh_fallback_anchors(&strs(&["MATCH,B"]));
        let original = overlay.clone();
        assert_eq!(*overlay.legacy_occurrences, [0, 1]);
        overlay.swap_occurrences();
        assert_eq!(*overlay.legacy_occurrences, [2, 3]);
        assert_eq!(overlay.disabled_rules[0].occurrence, 0);
        assert_eq!(overlay.moves[2].rule.occurrence, 2);
        assert_eq!(overlay.moves[2].placement.anchor().unwrap().occurrence, 1);
        overlay.swap_occurrences();
        assert_eq!(overlay, original);
        for invalid in [vec![0], vec![1, 1], vec![0, 1, 2]] {
            overlay.legacy_occurrences = invalid.into();
            overlay.swap_occurrences();
            assert!(overlay.legacy_occurrences.is_empty());
            assert_eq!(overlay.moves, original.moves);
            assert_eq!(overlay.disabled_rules, original.disabled_rules);
        }
    }

    #[test]
    fn unknown_entries_leave_the_next_managed_rule_available_for_point_lookups() {
        let resolved = apply_rule_overlay(&strs(&["DOMAIN-SUFFIX,hello.test,A", "MATCH,B"]), None)
            .with_prefix_rules(strs(&["DOMAIN,hosts.test,DIRECT"]));
        let live = [
            entry(0, "Domain", "hosts.test", "DIRECT"),
            entry(1, "Alien", "unknown", "B"),
            entry(2, "DomainSuffix", "hello.test", "A"),
            entry(3, "Match", "", "B"),
        ];
        let slots = resolved.align_slots_with_live(&live);
        assert_eq!(slots[0], Some(LiveRuleSlot::SystemHostsPrefix));
        assert_eq!(slots[1], None);
        assert_eq!(
            resolved.align_with_live(&live),
            [None, None, Some(0), Some(1)]
        );
        assert_eq!(resolved.first_managed_live_index(Some(&live)), Some(2));
        for (i, slot) in slots.into_iter().enumerate() {
            assert_eq!(resolved.slot_at(Some(&live), i), slot);
        }
        assert_eq!(resolved.slot_at(Some(&live), live.len()), None);
        assert_eq!(resolved.first_managed_live_index(Some(&live[..2])), None);
        assert_eq!(
            resolved.slot_at(None, 0),
            Some(LiveRuleSlot::SystemHostsPrefix)
        );
        assert_eq!(resolved.slot_at(None, 3), None);
    }

    #[test]
    fn skipped_final_does_not_hide_a_later_match_or_steal_its_disabled_bit() {
        let base = strs(&["FINAL,A", "DOMAIN,normal.test,A", "FINAL,A", "MATCH,A"]);
        let mut overlay = RuleOverlay::default();
        overlay.insert_user_rule("DOMAIN,user.test,DIRECT", &base);
        let live = [
            entry(0, "Domain", "normal.test", "A"),
            entry(1, "Domain", "user.test", "DIRECT"),
            entry(2, "Match", "", "A"),
        ];
        let resolved = apply_meow_rule_overlay(&base, Some(&overlay));
        assert_eq!(resolved.meow_rule_count(), live.len());
        assert_eq!(
            resolved.raw_rules(),
            strs(&[
                "FINAL,A",
                "DOMAIN,normal.test,A",
                "FINAL,A",
                "DOMAIN,user.test,DIRECT",
                "MATCH,A"
            ])
        );
        let id = resolved.rule_ref_at(Some(&live), 2).unwrap();
        assert_eq!(id.rule, "MATCH,A");
        let mut disabled = RuleOverlay::default();
        disabled.set_disabled(id, true);
        let resolved = apply_meow_rule_overlay(&strs(&["FINAL,A", "MATCH,A"]), Some(&disabled));
        assert_eq!(resolved.live_disabled_indices(&live[2..]), vec![0]);
    }

    #[test]
    fn new_rule_precedes_first_enabled_match_after_refresh_without_moving_legacy_rules() {
        let mut live = vec![
            entry(0, "Match", "", "DIRECT"),
            entry(1, "Domain", "one.test", "DIRECT"),
            entry(2, "MATCH", "", "A"),
        ];
        live[0].extra.disabled = true;
        assert_eq!(first_fallback(&live), Some(2));
        let mut overlay = RuleOverlay::default();
        let mut base = strs(&["DOMAIN,one.test,DIRECT", "MATCH,A"]);
        overlay.record_append("DOMAIN,old.test,DIRECT");
        overlay.insert_user_rule("DOMAIN,new.test,DIRECT", &base);
        for policy in ["A", "B"] {
            base[1] = format!("MATCH,{policy}");
            let resolved = apply_rule_overlay(&base, Some(&overlay))
                .with_prefix_rules(strs(&["DOMAIN,hosts.test,DIRECT"]));
            assert_eq!(
                resolved.raw_rules(),
                strs(&[
                    "DOMAIN,hosts.test,DIRECT",
                    "DOMAIN,one.test,DIRECT",
                    "DOMAIN,new.test,DIRECT",
                    &base[1],
                    "DOMAIN,old.test,DIRECT"
                ])
            );
        }
    }

    #[test]
    fn user_rule_keeps_its_position_and_disabled_state_when_upstream_copies_change() {
        let rule = "DOMAIN,x.test,DIRECT";
        let mut overlay = RuleOverlay::default();
        let base = strs(&["MATCH,A", rule]);
        overlay.insert_user_rule(rule, &base);
        let initial = apply_rule_overlay(&base, Some(&overlay));
        assert_eq!(initial.raw_rules(), [rule, "MATCH,A", rule]);
        let user = initial.entries[0].id.clone();
        let upstream = initial.entries[2].id.clone();
        assert_ne!(user, upstream);
        assert_eq!(
            apply_rule_overlay(&base[..1], Some(&overlay)).raw_rules(),
            [rule, "MATCH,A"]
        );
        overlay.set_disabled(user.clone(), true);

        for copies in [0, 2, 1] {
            let mut refreshed = strs(&["MATCH,A"]);
            refreshed.resize(copies + 1, rule.into());
            let merged = apply_rule_overlay(&refreshed, Some(&overlay));
            assert_eq!(merged.entries[0].id, user);
            assert!(merged.entries[0].disabled);
            assert_eq!(merged.entries[1].raw(), "MATCH,A");
            assert!(merged.entries[1..].iter().all(|e| !e.disabled));
            if copies > 0 {
                assert_eq!(merged.entries[2].id, upstream);
            }
        }
    }

    #[test]
    fn new_upstream_copy_cannot_take_the_manually_moved_user_rule() {
        let rule = "DOMAIN,x.test,DIRECT";
        let mut overlay = RuleOverlay::default();
        let base = strs(&["DOMAIN,a.test,DIRECT", "MATCH,A"]);
        overlay.insert_user_rule(rule, &base);
        let user = apply_rule_overlay(&base, Some(&overlay)).entries[1]
            .id
            .clone();
        overlay.record_move(user.clone(), RulePlacement::Top, &base);
        overlay.set_disabled(user.clone(), true);
        let tail = "DOMAIN,b.test,DIRECT";
        let refreshed = strs(&[&base[0], "MATCH,A", rule, tail]);
        let resolved = apply_rule_overlay(&refreshed, Some(&overlay));
        assert_eq!(
            resolved.raw_rules(),
            [rule, &base[0], "MATCH,A", rule, tail]
        );
        assert_eq!(resolved.entries[0].id, user);
        assert!(resolved.entries[0].disabled);
        assert_ne!(resolved.entries[3].id, user);
        assert!(!resolved.entries[3].disabled);
    }

    #[test]
    fn repeated_insertions_and_manual_anchors_stay_distinct_across_refreshes() {
        let rule = "DOMAIN,x.test,DIRECT";
        let marker = "DOMAIN,marker.test,DIRECT";
        let mut overlay = RuleOverlay::default();
        let base = strs(&[marker, "MATCH,A", rule]);
        overlay.insert_user_rule(rule, &base);
        let initial = apply_rule_overlay(&base, Some(&overlay));
        let first = initial.entries[1].id.clone();
        let upstream = initial.entries[3].id.clone();
        overlay.set_disabled(first.clone(), true);

        let removed = &base[..2];
        overlay.insert_user_rule(rule, removed);
        let repeated = apply_rule_overlay(removed, Some(&overlay));
        assert_eq!(repeated.raw_rules(), [marker, rule, rule, "MATCH,A"]);
        let second = repeated.entries[2].id.clone();
        assert_ne!(first, second);
        assert_ne!(second, upstream);
        overlay.record_move(second.clone(), RulePlacement::Top, removed);
        overlay.record_move(
            RuleRef::new(marker, 0),
            RulePlacement::After {
                anchor: first.clone(),
            },
            removed,
        );
        overlay.record_move(
            first.clone(),
            RulePlacement::After {
                anchor: RuleRef::new("MATCH,A", 0),
            },
            removed,
        );
        let refreshed = strs(&[marker, "MATCH,A", rule, rule]);
        let merged = apply_rule_overlay(&refreshed, Some(&overlay));
        assert_eq!(
            merged.raw_rules(),
            [rule, marker, "MATCH,A", rule, rule, rule]
        );
        assert_eq!(merged.entries[0].id, second);
        assert_eq!(merged.entries[3].id, first);
        assert_eq!(merged.entries[4].id, upstream);
        let live = [
            entry(0, "Domain", "x.test", "DIRECT"),
            entry(1, "Domain", "marker.test", "DIRECT"),
            entry(2, "Match", "", "A"),
            entry(3, "Domain", "x.test", "DIRECT"),
            entry(4, "Domain", "x.test", "DIRECT"),
            entry(5, "Domain", "x.test", "DIRECT"),
        ];
        assert_eq!(merged.live_disabled_indices(&live), [3]);
        assert_eq!(merged.rule_ref_at(Some(&live), 3), Some(first.clone()));
        overlay.set_disabled(first, false);
        assert!(!apply_rule_overlay(&base, Some(&overlay)).has_disabled());
    }

    #[test]
    fn legacy_appends_and_absent_upstream_disables_do_not_capture_new_rules() {
        let rule = "DOMAIN,x.test,DIRECT";
        let legacy = RuleRef::new(rule, 0);
        let absent = RuleRef::new(rule, 1);
        let mut overlay = RuleOverlay {
            added_rules: strs(&[rule]),
            moves: vec![RuleMove {
                rule: legacy.clone(),
                placement: RulePlacement::Top,
            }],
            disabled_rules: vec![legacy.clone(), absent],
            ..RuleOverlay::default()
        };
        let base = strs(&["MATCH,A"]);
        overlay.insert_user_rule(rule, &base);
        let resolved = apply_rule_overlay(&base, Some(&overlay));
        assert_eq!(resolved.raw_rules(), [rule, rule, "MATCH,A"]);
        assert_eq!(resolved.entries[0].id, legacy);
        assert!(resolved.entries[0].disabled);
        assert!(!resolved.entries[1].disabled);
        let user = resolved.entries[1].id.clone();
        let refreshed = apply_rule_overlay(&strs(&["MATCH,A", rule, rule]), Some(&overlay));
        assert_eq!(refreshed.entries[1].id, user);
        assert!(!refreshed.entries[1].disabled);
    }

    #[test]
    fn initial_placement_survives_new_earlier_fallback_and_absent_fallback() {
        let user = "DOMAIN,user.test,DIRECT";
        let old = "DOMAIN,legacy.test,DIRECT";
        for original in [strs(&["MATCH,A"]), vec![]] {
            let mut ov = RuleOverlay::default();
            ov.record_append(old);
            ov.insert_user_rule(user, &original);
            ov.set_disabled(RuleRef::new("MATCH,off", 0), true);
            for first in ["MATCH,B", "FINAL,B"] {
                let refreshed = strs(&["MATCH,off", first, "MATCH,A"]);
                assert_eq!(
                    apply_rule_overlay(&refreshed, Some(&ov)).raw_rules(),
                    strs(&["MATCH,off", user, first, "MATCH,A", old])
                );
            }
            ov.record_move(
                RuleRef::new(user, 0),
                RulePlacement::After {
                    anchor: RuleRef::new(old, 0),
                },
                &original,
            );
            assert_eq!(
                apply_rule_overlay(&strs(&["MATCH,B", "MATCH,A"]), Some(&ov)).raw_rules(),
                strs(&["MATCH,B", "MATCH,A", old, user])
            );
        }
    }

    #[test]
    fn append_reorder_and_disable_merge_deterministically() {
        let base = strs(&[
            "DOMAIN-SUFFIX,alpha.test,DIRECT",
            "DOMAIN,beta.test,节点选择",
            "MATCH,节点选择",
        ]);
        let mut ov = RuleOverlay::default();
        ov.record_append("DOMAIN-SUFFIX,gamma.test,DIRECT");

        // Bubble gamma from index 3 -> 2 -> 1 -> 0 (consecutive moves coalesce into 1 Top move).
        let gamma = RuleRef::new("DOMAIN-SUFFIX,gamma.test,DIRECT", 0);
        let match_rule = RuleRef::new("MATCH,节点选择", 0);
        let beta = RuleRef::new("DOMAIN,beta.test,节点选择", 0);
        ov.record_move(
            gamma.clone(),
            RulePlacement::Before { anchor: match_rule },
            &base,
        );
        ov.record_move(
            gamma.clone(),
            RulePlacement::Before {
                anchor: beta.clone(),
            },
            &base,
        );
        ov.record_move(gamma.clone(), RulePlacement::Top, &base);
        assert_eq!(ov.moves.len(), 1);
        assert_eq!(ov.moves[0].placement, RulePlacement::Top);

        ov.set_disabled(gamma.clone(), true);
        ov.set_disabled(beta, true);

        let resolved = apply_rule_overlay(&base, Some(&ov));
        assert_eq!(
            resolved.raw_rules(),
            strs(&[
                "DOMAIN-SUFFIX,gamma.test,DIRECT",
                "DOMAIN-SUFFIX,alpha.test,DIRECT",
                "DOMAIN,beta.test,节点选择",
                "MATCH,节点选择",
            ])
        );
        assert!(resolved.entries[0].disabled);
        assert!(!resolved.entries[1].disabled);
        assert!(resolved.entries[2].disabled);
        assert!(!resolved.entries[3].disabled);

        ov.set_disabled(gamma, false);
        let resolved2 = apply_rule_overlay(&base, Some(&ov));
        assert!(!resolved2.entries[0].disabled);
        assert!(resolved2.entries[2].disabled);
    }

    #[test]
    fn undoing_visible_moves_preserves_unavailable_rules_and_anchors() {
        let full = strs(&["A", "RULE-SET,feed,DIRECT", "B", "MATCH,DIRECT"]);
        let visible = strs(&["A", "B", "MATCH,DIRECT"]);
        for (rule, anchor) in [("RULE-SET,feed,DIRECT", "A"), ("B", "RULE-SET,feed,DIRECT")] {
            let mut overlay = RuleOverlay::default();
            overlay.record_move(
                RuleRef::new(rule, 0),
                RulePlacement::Before {
                    anchor: RuleRef::new(anchor, 0),
                },
                &full,
            );
            let expected = apply_meow_rule_overlay(&full, Some(&overlay));
            let a = RuleRef::new("A", 0);
            overlay.record_move(
                a.clone(),
                RulePlacement::After {
                    anchor: RuleRef::new("B", 0),
                },
                &visible,
            );
            overlay.record_move(a, RulePlacement::Top, &visible);
            assert_eq!(apply_meow_rule_overlay(&full, Some(&overlay)), expected);
            assert_eq!(overlay.moves.len(), 1);
        }
    }

    #[test]
    fn restoring_a_visible_rule_preserves_its_missing_anchor_and_custom_insertions() {
        let hidden = "RULE-SET,news,REJECT";
        let full = strs(&["A", hidden, "B", "MATCH,DIRECT"]);
        let visible = strs(&["A", "B", "MATCH,DIRECT"]);
        for (anchor, insert) in [(true, false), (false, true), (true, true)] {
            let mut overlay = RuleOverlay::default();
            let b = RuleRef::new("B", 0);
            if anchor {
                overlay.record_move(
                    b.clone(),
                    RulePlacement::Before {
                        anchor: RuleRef::new(hidden, 0),
                    },
                    &full,
                );
            }
            if insert {
                overlay.insert_user_rule("C", &full);
            }
            overlay.set_disabled(RuleRef::new("A", 0), true);
            let expected = apply_meow_rule_overlay(&full, Some(&overlay));
            let prior = apply_meow_rule_overlay(&visible, Some(&overlay));
            overlay.record_move(b.clone(), RulePlacement::Top, &visible);
            assert_eq!(
                apply_meow_rule_overlay(&visible, Some(&overlay)).entries[0].id,
                b
            );
            overlay.record_move(
                b,
                RulePlacement::After {
                    anchor: RuleRef::new("A", 0),
                },
                &visible,
            );
            assert_eq!(apply_meow_rule_overlay(&visible, Some(&overlay)), prior);
            assert_eq!(apply_meow_rule_overlay(&full, Some(&overlay)), expected);
        }
    }

    #[test]
    fn undo_preserves_earlier_edits_and_priority_across_missing_providers() {
        let full = strs(&["A", "RULE-SET,news,REJECT", "B", "C", "D", "MATCH,DIRECT"]);
        let visible = strs(&["A", "B", "C", "D", "MATCH,DIRECT"]);
        let id = |name: &str| RuleRef::new(name, 0);
        for insert in [false, true] {
            for move_back in ["A", "B"] {
                let mut overlay = RuleOverlay::default();
                overlay.record_move(id("D"), RulePlacement::Before { anchor: id("C") }, &full);
                if insert {
                    overlay.insert_user_rule("E", &full);
                }
                let expected = apply_meow_rule_overlay(&full, Some(&overlay));
                let prior = apply_meow_rule_overlay(&visible, Some(&overlay));
                overlay.record_move(id("B"), RulePlacement::Top, &visible);
                assert_eq!(
                    apply_meow_rule_overlay(&visible, Some(&overlay)).entries[0].id,
                    id("B")
                );
                let placement = if move_back == "B" {
                    RulePlacement::After { anchor: id("A") }
                } else {
                    RulePlacement::Top
                };
                overlay.record_move(id(move_back), placement, &visible);
                assert_eq!(apply_meow_rule_overlay(&visible, Some(&overlay)), prior);
                assert_eq!(apply_meow_rule_overlay(&full, Some(&overlay)), expected);
            }
        }
    }

    #[test]
    fn undo_keeps_an_earlier_move_that_only_matters_when_the_provider_returns() {
        let full = strs(&["RULE-SET,news,REJECT", "A", "B", "C", "MATCH,DIRECT"]);
        let visible = &full[1..];
        let id = |s: &str| RuleRef::new(s, 0);
        for move_back in ["C", "B"] {
            let mut overlay = RuleOverlay::default();
            overlay.record_move(id("A"), RulePlacement::Top, &full);
            let expected = apply_meow_rule_overlay(&full, Some(&overlay));
            overlay.record_move(id("C"), RulePlacement::Before { anchor: id("B") }, visible);
            let placement = if move_back == "C" {
                RulePlacement::After { anchor: id("B") }
            } else {
                RulePlacement::Before { anchor: id("C") }
            };
            overlay.record_move(id(move_back), placement, visible);
            assert_eq!(
                apply_meow_rule_overlay(visible, Some(&overlay)).raw_rules(),
                visible
            );
            assert_eq!(apply_meow_rule_overlay(&full, Some(&overlay)), expected);
        }
    }

    #[test]
    fn replacing_a_fallback_keeps_the_replacement_editable() {
        let base = strs(&["A", "MATCH,DIRECT", "B"]);
        let changed = strs(&["A", "MATCH,REJECT", "B"]);
        let mut overlay = RuleOverlay::default();
        let b = RuleRef::new("B", 0);
        overlay.record_move(
            b.clone(),
            RulePlacement::Before {
                anchor: RuleRef::new(&base[1], 0),
            },
            &base,
        );
        assert_eq!(
            apply_meow_rule_overlay(&changed, Some(&overlay)).raw_rules(),
            ["A", "B", "MATCH,REJECT"]
        );
        overlay.record_move(
            RuleRef::new(&changed[1], 0),
            RulePlacement::Before { anchor: b },
            &changed,
        );
        assert_eq!(
            apply_meow_rule_overlay(&changed, Some(&overlay)).raw_rules(),
            changed
        );
        assert!(overlay.moves.is_empty());
    }

    #[test]
    fn moving_back_to_original_order_clears_moves() {
        let base = strs(&[
            "DOMAIN-SUFFIX,alpha.test,DIRECT",
            "DOMAIN,beta.test,节点选择",
            "MATCH,节点选择",
        ]);
        let mut ov = RuleOverlay::default();
        let alpha = RuleRef::new("DOMAIN-SUFFIX,alpha.test,DIRECT", 0);
        let beta = RuleRef::new("DOMAIN,beta.test,节点选择", 0);

        ov.record_move(alpha.clone(), RulePlacement::After { anchor: beta }, &base);
        assert_eq!(
            apply_rule_overlay(&base, Some(&ov)).raw_rules(),
            strs(&[
                "DOMAIN,beta.test,节点选择",
                "DOMAIN-SUFFIX,alpha.test,DIRECT",
                "MATCH,节点选择",
            ])
        );

        ov.record_move(alpha, RulePlacement::Top, &base);
        assert!(ov.moves.is_empty());
        assert!(ov.is_empty());
    }

    #[test]
    fn move_coalescing_preserves_anchor_dependencies() {
        let base = strs(&["A", "B", "C"]);
        let a = RuleRef::new("A", 0);
        let b = RuleRef::new("B", 0);
        let c = RuleRef::new("C", 0);
        let mut ov = RuleOverlay::default();

        // [A, B, C] -> [B, A, C] -> [B, C, A] -> [A, B, C]
        ov.record_move(a.clone(), RulePlacement::After { anchor: b }, &base);
        ov.record_move(c, RulePlacement::Before { anchor: a.clone() }, &base);
        assert_eq!(
            apply_rule_overlay(&base, Some(&ov)).raw_rules(),
            strs(&["B", "C", "A"])
        );

        ov.record_move(a, RulePlacement::Top, &base);
        assert_eq!(
            apply_rule_overlay(&base, Some(&ov)).raw_rules(),
            strs(&["A", "B", "C"])
        );
        assert!(ov.moves.is_empty());
    }

    #[test]
    fn subscription_update_merges_added_reordered_and_disabled_rules_safely() {
        let sub_v1 = strs(&[
            "DOMAIN-SUFFIX,alpha.test,DIRECT",
            "DOMAIN,beta.test,节点选择",
            "DOMAIN,gamma.test,节点选择",
            "MATCH,节点选择",
        ]);
        let mut ov = RuleOverlay::default();
        ov.record_append("DOMAIN-SUFFIX,user.test,DIRECT");
        ov.record_move(
            RuleRef::new("DOMAIN-SUFFIX,user.test,DIRECT", 0),
            RulePlacement::Top,
            &sub_v1,
        );
        ov.record_move(
            RuleRef::new("DOMAIN,gamma.test,节点选择", 0),
            RulePlacement::Before {
                anchor: RuleRef::new("DOMAIN,beta.test,节点选择", 0),
            },
            &sub_v1,
        );
        ov.set_disabled(RuleRef::new("DOMAIN,beta.test,节点选择", 0), true);
        ov.set_disabled(RuleRef::new("DOMAIN-SUFFIX,user.test,DIRECT", 0), true);

        let sub_v2 = strs(&[
            "DOMAIN-SUFFIX,alpha.test,DIRECT",
            "DOMAIN,new-upstream.test,节点选择",
            "DOMAIN,gamma.test,节点选择",
            "MATCH,节点选择",
        ]);
        let merged = apply_rule_overlay(&sub_v2, Some(&ov));
        assert_eq!(
            merged.raw_rules(),
            strs(&[
                "DOMAIN-SUFFIX,user.test,DIRECT",
                "DOMAIN-SUFFIX,alpha.test,DIRECT",
                "DOMAIN,new-upstream.test,节点选择",
                "DOMAIN,gamma.test,节点选择",
                "MATCH,节点选择",
            ])
        );
        // user.test stays disabled; missing beta.test is skipped without disabling any other rule.
        assert!(merged.entries[0].disabled);
        assert!(merged.entries[1..].iter().all(|e| !e.disabled));
    }

    #[test]
    fn duplicate_rule_strings_track_occurrence_across_reorder_and_disable() {
        let base = strs(&["DOMAIN,dup.test,DIRECT", "MATCH,节点选择"]);
        let mut ov = RuleOverlay::default();
        ov.record_append("DOMAIN,dup.test,DIRECT");

        let second_dup = RuleRef::new("DOMAIN,dup.test,DIRECT", 1);
        ov.record_move(second_dup.clone(), RulePlacement::Top, &base);
        ov.set_disabled(second_dup, true);

        let resolved = apply_rule_overlay(&base, Some(&ov));
        assert_eq!(
            resolved.raw_rules(),
            strs(&[
                "DOMAIN,dup.test,DIRECT",
                "DOMAIN,dup.test,DIRECT",
                "MATCH,节点选择",
            ])
        );
        assert!(resolved.entries[0].disabled);
        assert!(!resolved.entries[1].disabled);
        assert!(!resolved.entries[2].disabled);
    }

    #[test]
    fn aligns_when_core_skips_unparseable_rule_line() {
        let base = strs(&[
            "DOMAIN-SUFFIX,alpha.test,DIRECT",
            "NOT_A_VALID_RULE",
            "IP-CIDR,10.0.0.0/8,DIRECT,no-resolve",
            "MATCH,节点选择",
        ]);
        let mut ov = RuleOverlay::default();
        ov.set_disabled(
            RuleRef::new("IP-CIDR,10.0.0.0/8,DIRECT,no-resolve", 0),
            true,
        );

        let resolved = apply_rule_overlay(&base, Some(&ov));
        // Live core dropped `NOT_A_VALID_RULE`, so IP-CIDR is at live index 1 (not 2).
        let live = vec![
            entry(0, "DomainSuffix", "alpha.test", "DIRECT"),
            entry(1, "IPCIDR", "10.0.0.0/8", "DIRECT"),
            entry(2, "Match", "", "节点选择"),
        ];
        assert_eq!(resolved.live_disabled_indices(&live), vec![1]);
        assert_eq!(
            resolved.rule_ref_at(Some(&live), 1),
            Some(RuleRef::new("IP-CIDR,10.0.0.0/8,DIRECT,no-resolve", 0))
        );
    }

    #[test]
    fn aligns_ipcidr6_mixed_case_geoip_and_logic_rules_when_core_skips_unknown_line() {
        let base = strs(&[
            "FINAL,节点选择",
            "IP-CIDR6,2001:0db8:0000::1/32,DIRECT,no-resolve",
            "GEOIP,cn,DIRECT",
            "DOMAIN-SUFFIX,Sub.Example.COM,DIRECT",
            "DOMAIN-KEYWORD,GitHub,DIRECT",
            "AND,((DOMAIN-SUFFIX,Google.COM),(DST-PORT,443)),DIRECT",
            "OR,((DOMAIN,A.Test),(NOT,((DOMAIN,B.Test)))),DIRECT",
            "NOT,((GEOIP,cn)),DIRECT",
            "MATCH,节点选择",
        ]);
        let mut ov = RuleOverlay::default();
        for rule in &base[1..8] {
            ov.set_disabled(RuleRef::new(rule.clone(), 0), true);
        }

        let resolved = apply_rule_overlay(&base, Some(&ov));
        // Real `meow` drops `FINAL,节点选择` and normalizes types/casing/logic operators.
        let live = vec![
            entry(0, "IPCIDR", "2001:0db8:0000::1/32", "DIRECT"),
            entry(1, "GeoIP", "CN", "DIRECT"),
            entry(2, "DomainSuffix", "sub.example.com", "DIRECT"),
            entry(3, "DomainKeyword", "github", "DIRECT"),
            entry(
                4,
                "AND",
                "((DomainSuffix,google.com) && (DstPort,443))",
                "DIRECT",
            ),
            entry(
                5,
                "OR",
                "((Domain,a.test) || (NOT,(!(Domain,b.test))))",
                "DIRECT",
            ),
            entry(6, "NOT", "(!(GeoIP,CN))", "DIRECT"),
            entry(7, "Match", "", "节点选择"),
        ];
        assert_eq!(
            resolved.live_disabled_indices(&live),
            vec![0, 1, 2, 3, 4, 5, 6]
        );
        for (live_idx, raw) in base[1..8].iter().enumerate() {
            assert_eq!(
                resolved.rule_ref_at(Some(&live), live_idx),
                Some(RuleRef::new(raw.clone(), 0))
            );
        }
    }

    #[test]
    fn malformed_utf8_and_unbalanced_logic_rules_never_panic_during_alignment() {
        let base = strs(&[
            "AND,中文,DIRECT",
            "OR,((中文,DIRECT",
            "AND,((DOMAIN-SUFFIX,Google.COM),(DST-PORT,443)),DIRECT",
            "MATCH,节点选择",
        ]);
        let mut ov = RuleOverlay::default();
        ov.set_disabled(
            RuleRef::new("AND,((DOMAIN-SUFFIX,Google.COM),(DST-PORT,443)),DIRECT", 0),
            true,
        );
        let resolved = apply_rule_overlay(&base, Some(&ov));
        let live = vec![
            entry(
                0,
                "AND",
                "((DomainSuffix,google.com) && (DstPort,443))",
                "DIRECT",
            ),
            entry(1, "Match", "", "节点选择"),
        ];
        assert_eq!(resolved.live_disabled_indices(&live), vec![0]);
        assert_eq!(
            resolved.rule_ref_at(Some(&live), 0),
            Some(RuleRef::new(
                "AND,((DOMAIN-SUFFIX,Google.COM),(DST-PORT,443)),DIRECT",
                0
            ))
        );
    }

    #[test]
    fn prefix_rules_preserve_overlay_alignment_including_duplicate_and_skipped_rules() {
        let base = strs(&[
            "BAD-UNPARSEABLE,skip.test,DIRECT",
            "DOMAIN,api.dev.test,DIRECT",
            "DOMAIN-SUFFIX,example.test,节点选择",
            "MATCH,节点选择",
        ]);
        let mut ov = RuleOverlay::default();
        ov.set_disabled(RuleRef::new("DOMAIN,api.dev.test,DIRECT", 0), true);
        ov.set_disabled(RuleRef::new("DOMAIN-SUFFIX,example.test,节点选择", 0), true);

        let prefix = strs(&["DOMAIN,api.dev.test,DIRECT", "DOMAIN,db.dev.test,DIRECT"]);
        let resolved = apply_rule_overlay(&base, Some(&ov)).with_prefix_rules(prefix);

        assert_eq!(
            resolved.raw_rules(),
            vec![
                "DOMAIN,api.dev.test,DIRECT",
                "DOMAIN,db.dev.test,DIRECT",
                "BAD-UNPARSEABLE,skip.test,DIRECT",
                "DOMAIN,api.dev.test,DIRECT",
                "DOMAIN-SUFFIX,example.test,节点选择",
                "MATCH,节点选择",
            ]
        );

        // Case 1: core loaded all prefix rules and skipped the unparseable subscription rule
        // (note: live.len() == 5 != entries.len(), and live[0] duplicates user rule entries[1]).
        let live_skipped = vec![
            entry(0, "Domain", "api.dev.test", "DIRECT"),
            entry(1, "Domain", "db.dev.test", "DIRECT"),
            entry(2, "Domain", "api.dev.test", "DIRECT"),
            entry(3, "DomainSuffix", "example.test", "节点选择"),
            entry(4, "Match", "", "节点选择"),
        ];
        assert_eq!(
            resolved.align_with_live(&live_skipped),
            vec![None, None, Some(1), Some(2), Some(3)]
        );
        assert_eq!(resolved.live_disabled_indices(&live_skipped), vec![2, 3]);
        assert_eq!(resolved.rule_ref_at(Some(&live_skipped), 0), None);
        assert_eq!(resolved.rule_ref_at(Some(&live_skipped), 1), None);
        assert_eq!(
            resolved.rule_ref_at(Some(&live_skipped), 2),
            Some(RuleRef::new("DOMAIN,api.dev.test,DIRECT", 0))
        );
        assert_eq!(
            resolved.rule_ref_at(Some(&live_skipped), 3),
            Some(RuleRef::new("DOMAIN-SUFFIX,example.test,节点选择", 0))
        );

        // Case 2: exact coincidence where live.len() == entries.len() (1 prefix rule, 1 skipped
        // subscription rule) must NOT trigger a shifted 1:1 shortcut.
        let one_prefix = apply_rule_overlay(&base, Some(&ov))
            .with_prefix_rules(strs(&["DOMAIN,api.dev.test,DIRECT"]));
        let live_coincidence = vec![
            entry(0, "Domain", "api.dev.test", "DIRECT"),
            entry(1, "Domain", "api.dev.test", "DIRECT"),
            entry(2, "DomainSuffix", "example.test", "节点选择"),
            entry(3, "Match", "", "节点选择"),
        ];
        assert_eq!(live_coincidence.len(), one_prefix.entries.len());
        assert_eq!(
            one_prefix.align_with_live(&live_coincidence),
            vec![None, Some(1), Some(2), Some(3)]
        );
        assert_eq!(
            one_prefix.live_disabled_indices(&live_coincidence),
            vec![1, 2]
        );
        assert_eq!(one_prefix.rule_ref_at(None, 0), None);
        assert_eq!(
            one_prefix.slot_at(Some(&live_coincidence), 0),
            Some(LiveRuleSlot::SystemHostsPrefix)
        );
        assert_eq!(
            one_prefix.slot_at(Some(&live_coincidence), 1),
            Some(LiveRuleSlot::Managed(RuleRef::new(
                "DOMAIN,api.dev.test,DIRECT",
                0
            )))
        );
        assert_eq!(
            one_prefix.first_managed_live_index(Some(&live_coincidence)),
            Some(1)
        );
        assert_eq!(one_prefix.first_managed_live_index(None), Some(1));
        assert_eq!(
            one_prefix.rule_ref_at(None, 2),
            Some(RuleRef::new("DOMAIN,api.dev.test,DIRECT", 0))
        );
    }
}
