//! Structured per-subscription user rule overlay (add, reorder, disable) and deterministic merge.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use serde::{Deserialize, Serialize};

use crate::api::RuleEntry;

/// Scope key used in `AppSettings::rule_overlays` when no subscription is active (bootstrap mode).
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

impl RuleRef {
    fn is_final(&self) -> bool {
        self.rule
            .split_once(',')
            .is_some_and(|(kind, _)| kind.trim().eq_ignore_ascii_case("final"))
    }

    fn is_fallback(&self) -> bool {
        self.rule
            .split_once(',')
            .is_some_and(|(kind, _)| is_fallback(kind))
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
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "StoredMove", into = "StoredMove")]
pub struct RuleMove {
    pub rule: RuleRef,
    pub placement: RulePlacement,
}

// Older readers understand concrete anchors and ignore the additional placement policy.
#[derive(Serialize, Deserialize)]
struct StoredMove {
    rule: RuleRef,
    placement: RulePlacement,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    follow_fallback: bool,
}

impl From<RuleMove> for StoredMove {
    fn from(mv: RuleMove) -> Self {
        let follow_fallback = mv.placement.is_insertion();
        let placement = match mv.placement {
            RulePlacement::BeforeFirstFallback { anchor } => RulePlacement::Before {
                // A move relative to itself is a no-op when there is no catch-all.
                anchor: anchor.unwrap_or_else(|| mv.rule.clone()),
            },
            placement => placement,
        };
        Self {
            rule: mv.rule,
            placement,
            follow_fallback,
        }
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
            placement => placement,
        };
        Self {
            rule: mv.rule,
            placement,
        }
    }
}

/// Structured user rule modifications layered over a subscription's (or bootstrap) base rules.
///
/// Stored per subscription scope in `AppSettings::rule_overlays` so:
/// - Original profile YAML files under `profiles/` are never mutated or corrupted.
/// - Refreshing a subscription cleanly re-merges user additions, surviving reorders, and disables.
/// - Switching subscriptions isolates each profile's rules and target proxy groups.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "StoredOverlay", into = "StoredOverlay")]
pub struct RuleOverlay {
    pub added_rules: Vec<String>,
    pub moves: Vec<RuleMove>,
    pub disabled_rules: Vec<RuleRef>,
    legacy_occurrences: Vec<usize>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct StoredOverlay {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    added_rules: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    moves: Vec<RuleMove>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    disabled_rules: Vec<RuleRef>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    stable_occurrences: Vec<usize>,
}

impl From<RuleOverlay> for StoredOverlay {
    fn from(mut overlay: RuleOverlay) -> Self {
        overlay.swap_occurrences();
        Self {
            added_rules: overlay.added_rules,
            moves: overlay.moves,
            disabled_rules: overlay.disabled_rules,
            stable_occurrences: overlay.legacy_occurrences,
        }
    }
}

impl From<StoredOverlay> for RuleOverlay {
    fn from(stored: StoredOverlay) -> Self {
        let mut overlay = Self {
            added_rules: stored.added_rules,
            moves: stored.moves,
            disabled_rules: stored.disabled_rules,
            legacy_occurrences: stored.stable_occurrences,
        };
        overlay.swap_occurrences();
        overlay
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
    fn insertion_ids(&self) -> impl DoubleEndedIterator<Item = &RuleRef> {
        self.moves
            .iter()
            .filter(|m| m.placement.is_insertion())
            .map(|m| &m.rule)
    }

    // On disk the moves use consecutive IDs and the side list holds stable IDs, in insertion order.
    // In memory their roles are reversed. Validate the entire mapping before changing any reference.
    fn swap_occurrences(&mut self) {
        if self.legacy_occurrences.is_empty()
            || self
                .insertion_ids()
                .map(|id| id.occurrence)
                .eq(self.legacy_occurrences.iter().copied())
        {
            return;
        }
        let targets = std::mem::take(&mut self.legacy_occurrences);
        let mut maps = BTreeMap::<String, OccurrenceMap>::new();
        let mut original = Vec::with_capacity(targets.len());
        for id in self.insertion_ids() {
            let Some(&target) = targets.get(original.len()) else {
                return;
            };
            let map = maps.entry(id.rule.clone()).or_default();
            if map.insertions.insert(id.occurrence, target).is_some()
                || !map.reserved.insert(target)
            {
                return;
            }
            original.push(id.occurrence);
        }
        if original.len() != targets.len() {
            return;
        }
        self.legacy_occurrences = original;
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
        let mut occurrence = base
            .iter()
            .chain(&self.added_rules)
            .filter(|r| r.trim() == raw)
            .count();
        let referenced: HashSet<_> = self
            .moves
            .iter()
            .flat_map(|mv| std::iter::once(&mv.rule).chain(mv.placement.anchor()))
            .chain(&self.disabled_rules)
            .filter(|id| id.rule == raw)
            .map(|id| id.occurrence)
            .collect();
        while referenced.contains(&occurrence) {
            occurrence += 1;
        }
        self.record_append(raw);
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

    fn legacy_insertion_ids(&self, items: &[RuleRef]) -> Vec<usize> {
        let mut counts: BTreeMap<_, _> = self
            .insertion_ids()
            .map(|id| (id.rule.as_str(), 0usize))
            .collect();
        for item in items {
            if let Some(count) = counts.get_mut(item.rule.as_str()) {
                *count += 1;
            }
        }
        // As in build_base_with_added, the last copies of each rule are the insertions.
        let mut ids = self
            .insertion_ids()
            .rev()
            .map(|id| {
                let next = counts.get_mut(id.rule.as_str())?;
                *next = next.checked_sub(1)?;
                Some(*next)
            })
            .collect::<Option<Vec<_>>>()
            .unwrap_or_default();
        ids.reverse();
        ids
    }

    /// Keep the placement used by earlier versions in sync with the current profile.
    pub fn refresh_fallback_anchors(&mut self, base: &[String]) {
        if !self.has_insertions() {
            return;
        }
        let mut items = build_base_with_added(base, self);
        self.legacy_occurrences = self.legacy_insertion_ids(&items);
        for mv in &mut self.moves {
            let target = apply_move(&mut items, mv, &self.disabled_rules, PlacementMode::Meow);
            if let RulePlacement::BeforeFirstFallback { anchor } = &mut mv.placement {
                *anchor = Some(
                    target
                        .and_then(|idx| items.get(idx))
                        .unwrap_or(&mv.rule)
                        .clone(),
                );
            }
        }
    }

    /// Records a rule reorder and prunes superseded earlier moves of the same rule.
    pub fn record_move(&mut self, rule: RuleRef, placement: RulePlacement, base_rules: &[String]) {
        if placement.anchor() == Some(&rule) {
            return;
        }
        let mut remove_indices = Vec::new();
        for (idx, mv) in self.moves.iter().enumerate().rev() {
            if mv.placement.is_insertion() && (mv.rule == rule || rule.is_fallback()) {
                break;
            }
            if mv.rule == rule {
                remove_indices.push(idx);
            } else if mv.placement.anchor() == Some(&rule) {
                break;
            }
        }
        for idx in remove_indices {
            self.moves.remove(idx);
        }
        self.moves.push(RuleMove { rule, placement });

        if self.has_insertions() {
            self.refresh_fallback_anchors(base_rules);
            return;
        }
        let unmoved = build_base_with_added(base_rules, self);
        let moved = apply_moves(unmoved.clone(), self, PlacementMode::Standard);
        if moved == unmoved {
            self.moves.clear();
        }
    }

    pub fn set_disabled(&mut self, rule: RuleRef, disabled: bool) {
        if disabled {
            if !self.disabled_rules.contains(&rule) {
                self.disabled_rules.push(rule);
            }
        } else {
            self.disabled_rules.retain(|r| r != &rule);
        }
    }
}

/// A single resolved runtime rule entry with its stable identity and disabled flag.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedRule {
    pub id: RuleRef,
    pub raw: String,
    pub disabled: bool,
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

    #[must_use]
    pub fn raw_rules(&self) -> Vec<String> {
        self.prefix_rules
            .iter()
            .cloned()
            .chain(self.entries.iter().map(|e| e.raw.clone()))
            .collect()
    }

    #[must_use]
    pub fn meow_rule_count(&self) -> usize {
        self.prefix_rules.len()
            + self
                .entries
                .iter()
                .filter(|entry| !entry.id.is_final())
                .count()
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
        let prefix_len = self.prefix_rules.len();
        if live.len() == prefix_len + self.entries.len()
            && self
                .prefix_rules
                .iter()
                .zip(live.iter())
                .all(|(raw, entry)| rule_matches_entry(raw, entry))
        {
            return (0..prefix_len)
                .map(|_| None)
                .chain((0..self.entries.len()).map(Some))
                .collect();
        }

        let mut out = Vec::with_capacity(live.len());
        let mut live_idx = 0usize;
        let mut prefix_cursor = 0usize;
        while prefix_cursor < prefix_len && live_idx < live.len() {
            if let Some(rel) = self.prefix_rules[prefix_cursor..]
                .iter()
                .position(|raw| rule_matches_entry(raw, &live[live_idx]))
            {
                prefix_cursor += rel + 1;
                out.push(None);
                live_idx += 1;
            } else {
                break;
            }
        }

        let remaining = &live[live_idx..];
        if remaining.len() == self.entries.len()
            && self
                .entries
                .iter()
                .zip(remaining.iter())
                .all(|(cand, entry)| rule_matches_entry(&cand.raw, entry))
        {
            out.extend((0..self.entries.len()).map(Some));
            return out;
        }

        let mut cursor = 0usize;
        for live_rule in remaining {
            if let Some(rel) = self.entries[cursor..]
                .iter()
                .position(|cand| rule_matches_entry(&cand.raw, live_rule))
            {
                let matched = cursor + rel;
                out.push(Some(matched));
                cursor = matched + 1;
            } else {
                out.push(None);
            }
        }
        out
    }

    /// Classifies each live `/rules` slot as either a locked `/etc/hosts` prefix rule, a
    /// managed subscription/user rule, or unrecognized (`None`).
    #[must_use]
    pub fn align_slots_with_live(&self, live: &[RuleEntry]) -> Vec<Option<LiveRuleSlot>> {
        let prefix_len = self.prefix_rules.len();
        let mut out = Vec::with_capacity(live.len());
        let mut live_idx = 0usize;
        let mut prefix_cursor = 0usize;
        while prefix_cursor < prefix_len && live_idx < live.len() {
            if let Some(rel) = self.prefix_rules[prefix_cursor..]
                .iter()
                .position(|raw| rule_matches_entry(raw, &live[live_idx]))
            {
                prefix_cursor += rel + 1;
                out.push(Some(LiveRuleSlot::SystemHostsPrefix));
                live_idx += 1;
            } else {
                break;
            }
        }

        let remaining = &live[live_idx..];
        if remaining.len() == self.entries.len()
            && self
                .entries
                .iter()
                .zip(remaining.iter())
                .all(|(cand, entry)| rule_matches_entry(&cand.raw, entry))
        {
            out.extend(
                self.entries
                    .iter()
                    .map(|e| Some(LiveRuleSlot::Managed(e.id.clone()))),
            );
            return out;
        }

        let mut cursor = 0usize;
        for live_rule in remaining {
            if let Some(rel) = self.entries[cursor..]
                .iter()
                .position(|cand| rule_matches_entry(&cand.raw, live_rule))
            {
                let matched = cursor + rel;
                out.push(Some(LiveRuleSlot::Managed(
                    self.entries[matched].id.clone(),
                )));
                cursor = matched + 1;
            } else {
                out.push(None);
            }
        }
        out
    }

    /// Resolves the [`LiveRuleSlot`] for a live `/rules` index.
    #[must_use]
    pub fn slot_at(&self, live: Option<&[RuleEntry]>, index: usize) -> Option<LiveRuleSlot> {
        match live {
            Some(live_rules) => self
                .align_slots_with_live(live_rules)
                .get(index)
                .cloned()
                .flatten(),
            None => {
                if index < self.prefix_rules.len() {
                    Some(LiveRuleSlot::SystemHostsPrefix)
                } else {
                    self.entries
                        .get(index - self.prefix_rules.len())
                        .map(|e| LiveRuleSlot::Managed(e.id.clone()))
                }
            }
        }
    }

    /// Returns the live `/rules` index of the first managed (non-prefix) rule, if any.
    #[must_use]
    pub fn first_managed_live_index(&self, live: Option<&[RuleEntry]>) -> Option<usize> {
        match live {
            Some(live_rules) => self
                .align_slots_with_live(live_rules)
                .into_iter()
                .position(|slot| matches!(slot, Some(LiveRuleSlot::Managed(_)))),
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
        self.align_with_live(live)
            .into_iter()
            .enumerate()
            .filter_map(|(live_idx, resolved_idx)| {
                let idx = resolved_idx?;
                self.entries
                    .get(idx)
                    .filter(|e| e.disabled)
                    .map(|_| live_idx)
            })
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
    let tagged = build_base_with_added(base_rules, ov);
    let ordered = apply_moves(tagged, ov, mode);
    let disabled_set: HashSet<&RuleRef> = ov.disabled_rules.iter().collect();
    let entries = ordered
        .into_iter()
        .map(|id| {
            let disabled = disabled_set.contains(&id);
            let raw = id.rule.clone();
            ResolvedRule { id, raw, disabled }
        })
        .collect();
    ResolvedRules {
        prefix_rules: Vec::new(),
        entries,
    }
}

fn build_base_with_added(base_rules: &[String], overlay: &RuleOverlay) -> Vec<RuleRef> {
    let mut insertions = BTreeMap::<&str, Vec<usize>>::new();
    for id in overlay.insertion_ids() {
        insertions.entry(&id.rule).or_default().push(id.occurrence);
    }
    // Match from the end so legacy appends predating insertion records keep their old numbering.
    let added = &overlay.added_rules;
    let mut assigned = vec![None; added.len()];
    let mut reserved = HashSet::new();
    for (raw, slot) in added.iter().zip(&mut assigned).rev() {
        let key = raw.trim();
        if let Some(n) = insertions.get_mut(key).and_then(Vec::pop)
            && reserved.insert((key, n))
        {
            *slot = Some(n);
        }
    }
    let mut counts = BTreeMap::<&str, usize>::new();
    let mut out = Vec::with_capacity(base_rules.len() + added.len());
    let base = base_rules.iter().map(|raw| (raw, None));
    for (raw, slot) in base.chain(added.iter().zip(assigned)) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let occurrence = slot.unwrap_or_else(|| {
            let next = counts.entry(trimmed).or_default();
            while reserved.contains(&(trimmed, *next)) {
                *next += 1;
            }
            let occurrence = *next;
            *next += 1;
            occurrence
        });
        out.push(RuleRef::new(trimmed, occurrence));
    }
    out
}

fn apply_moves(
    mut items: Vec<RuleRef>,
    overlay: &RuleOverlay,
    mode: PlacementMode,
) -> Vec<RuleRef> {
    for mv in &overlay.moves {
        apply_move(&mut items, mv, &overlay.disabled_rules, mode);
    }
    items
}

// The returned index identifies the concrete fallback after inserting the rule.
fn apply_move(
    items: &mut Vec<RuleRef>,
    mv: &RuleMove,
    disabled: &[RuleRef],
    mode: PlacementMode,
) -> Option<usize> {
    let src = items.iter().position(|r| r == &mv.rule)?;
    let enabled_fallback = |r: &RuleRef| {
        r.is_fallback()
            && (mode == PlacementMode::Standard || !r.is_final())
            && !disabled.contains(r)
    };
    let item = items.remove(src);
    let target = match &mv.placement {
        RulePlacement::Top => Some(0),
        RulePlacement::BeforeFirstFallback { anchor } if mode == PlacementMode::Legacy => anchor
            .as_ref()
            .and_then(|anchor| items.iter().position(|r| r == anchor)),
        RulePlacement::BeforeFirstFallback { .. } => items.iter().position(enabled_fallback),
        RulePlacement::Before { anchor } => items.iter().position(|r| r == anchor).or_else(|| {
            if mode != PlacementMode::Legacy && anchor != &mv.rule && anchor.is_fallback() {
                items.iter().position(enabled_fallback)
            } else {
                None
            }
        }),
        RulePlacement::After { anchor } => {
            items.iter().position(|r| r == anchor).map(|idx| idx + 1)
        }
    };
    items.insert(target.unwrap_or(src), item);
    target
        .filter(|_| mv.placement.is_insertion())
        .map(|idx| idx + 1)
}

fn canonical_rule_type(s: &str) -> String {
    let norm: String = s
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    // `meow` reports both IP-CIDR and IP-CIDR6 as `IPCIDR` (and likewise for SRC-IP-CIDR6).
    match norm.as_str() {
        "ipcidr6" => "ipcidr".into(),
        "srcipcidr6" => "srcipcidr".into(),
        _ => norm,
    }
}

fn canonical_leaf_payload(canon_type: &str, payload: &str) -> String {
    let trimmed = payload.trim();
    match canon_type {
        "domain" | "domainsuffix" | "domainkeyword" | "geoip" | "network" | "ipcidr"
        | "srcipcidr" | "dstport" | "srcport" | "inport" | "intype" | "inname" => {
            trimmed.to_ascii_lowercase()
        }
        _ => trimmed.to_string(),
    }
}

/// Strips a single outer matching pair of parentheses if the opening `(` at byte 0 closes at the end.
fn strip_outer_parens(s: &str) -> &str {
    let trimmed = s.trim();
    if !trimmed.starts_with('(') || !trimmed.ends_with(')') {
        return trimmed;
    }
    let mut depth = 0usize;
    for (idx, ch) in trimmed.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 && idx + ch.len_utf8() < trimmed.len() {
                    return trimmed;
                }
            }
            _ => {}
        }
    }
    if depth != 0 {
        return trimmed;
    }
    &trimmed[1..trimmed.len() - 1]
}

/// Splits top-level commas outside balanced parentheses (handles Clash `AND`/`OR`/`NOT` rules).
fn split_top_level_commas(raw: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (idx, ch) in raw.char_indices() {
        match ch {
            '(' => depth = depth.saturating_add(1),
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parts.push(raw[start..idx].trim());
                start = idx + 1;
            }
            _ => {}
        }
    }
    parts.push(raw[start..].trim());
    parts
}

/// Splits top-level logical operands separated by `op_sep` (`&&` / `||`) or `,` outside parens.
fn split_top_level_logic_terms<'a>(raw: &'a str, op_sep: &str) -> Vec<&'a str> {
    let bytes = raw.as_bytes();
    let sep_bytes = op_sep.as_bytes();
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    let mut idx = 0usize;
    while idx < bytes.len() {
        match bytes[idx] {
            b'(' => {
                depth = depth.saturating_add(1);
                idx += 1;
            }
            b')' => {
                depth = depth.saturating_sub(1);
                idx += 1;
            }
            _ if depth == 0 && bytes[idx..].starts_with(sep_bytes) => {
                parts.push(raw[start..idx].trim());
                idx += sep_bytes.len();
                start = idx;
            }
            b',' if depth == 0 => {
                parts.push(raw[start..idx].trim());
                idx += 1;
                start = idx;
            }
            _ => idx += 1,
        }
    }
    parts.push(raw[start..].trim());
    parts
}

fn canonicalize_subrule(term: &str) -> String {
    let inner = strip_outer_parens(term).trim();
    let parts = split_top_level_commas(inner);
    match parts.as_slice() {
        [ty, payload, ..] => {
            let ctype = canonical_rule_type(ty);
            if matches!(ctype.as_str(), "and" | "or" | "not") {
                format!("({ctype},{})", canonicalize_logic_payload(&ctype, payload))
            } else {
                format!("({ctype},{})", canonical_leaf_payload(&ctype, payload))
            }
        }
        _ => inner.to_ascii_lowercase(),
    }
}

fn canonicalize_logic_payload(canon_op: &str, expr: &str) -> String {
    let inner = strip_outer_parens(expr).trim();
    match canon_op {
        "not" => {
            let sub = inner.strip_prefix('!').unwrap_or(inner).trim();
            format!("(!{})", canonicalize_subrule(sub))
        }
        "and" => {
            let terms: Vec<String> = split_top_level_logic_terms(inner, "&&")
                .into_iter()
                .map(canonicalize_subrule)
                .collect();
            format!("({})", terms.join(" && "))
        }
        "or" => {
            let terms: Vec<String> = split_top_level_logic_terms(inner, "||")
                .into_iter()
                .map(canonicalize_subrule)
                .collect();
            format!("({})", terms.join(" || "))
        }
        _ => inner.to_ascii_lowercase(),
    }
}

fn rule_matches_entry(raw: &str, entry: &RuleEntry) -> bool {
    let parts = split_top_level_commas(raw.trim());
    let (rule_type, payload, proxy) = match parts.as_slice() {
        [ty, target] => (*ty, "", *target),
        [ty, payload, target, ..] => (*ty, *payload, *target),
        _ => return false,
    };
    let raw_type = canonical_rule_type(rule_type);
    let entry_type = canonical_rule_type(&entry.rule_type);
    if raw_type != entry_type || proxy != entry.proxy.trim() {
        return false;
    }
    if matches!(raw_type.as_str(), "and" | "or" | "not") {
        canonicalize_logic_payload(&raw_type, payload)
            == canonicalize_logic_payload(&entry_type, &entry.payload)
    } else {
        canonical_leaf_payload(&raw_type, payload)
            == canonical_leaf_payload(&entry_type, &entry.payload)
    }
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
            assert_eq!(merged.entries[1].raw, "MATCH,A");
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

        // Re-enable gamma and verify it clears cleanly.
        ov.set_disabled(gamma, false);
        let resolved2 = apply_rule_overlay(&base, Some(&ov));
        assert!(!resolved2.entries[0].disabled);
        assert!(resolved2.entries[2].disabled);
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

        // Subscription v2 inserts a new rule and removes beta.test.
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
