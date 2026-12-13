//! Exhaustive finite-state BFS model checker executed directly against the real
//! `CoreMachine::step` implementation in `crates/meowoo-model/src/core_machine.rs`.
//!
//! Instead of a hand-translated model that can drift from Rust code, this checker
//! enumerates every reachable `CoreMachine` state under canonical abstract payloads
//! and verifies safety and liveness invariants across every `(state, event)` pair,
//! reporting the shortest concrete event trace on any violation.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use meowoo_model::core_machine::{
    CoreEffect, CoreEvent, CoreMachine, CoreStatus, MAX_BACKOFF_SECS, MAX_CONSECUTIVE_FAILURES,
    UpgradeStage, backoff_secs,
};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct StateKey(String);

fn state_key(m: &CoreMachine) -> StateKey {
    // Debug representation captures both `status` and internal `pre_upgrade_running`.
    StateKey(format!("{m:?}"))
}

fn canonical_events() -> Vec<(&'static str, CoreEvent)> {
    vec![
        ("StartRequested", CoreEvent::StartRequested),
        (
            "HealthCheckPassed(v1,user)",
            CoreEvent::HealthCheckPassed {
                version: "0.30.0".into(),
                pid: Some(100),
                started_at_unix: 1,
                under_helper: false,
            },
        ),
        (
            "HealthCheckPassed(v1,helper)",
            CoreEvent::HealthCheckPassed {
                version: "0.30.0".into(),
                pid: Some(150),
                started_at_unix: 1,
                under_helper: true,
            },
        ),
        (
            "SupervisionTransferred(helper)",
            CoreEvent::SupervisionTransferred {
                version: "0.30.0".into(),
                pid: Some(150),
                started_at_unix: 1,
                under_helper: true,
            },
        ),
        (
            "SupervisionTransferred(user)",
            CoreEvent::SupervisionTransferred {
                version: "0.30.0".into(),
                pid: Some(100),
                started_at_unix: 1,
                under_helper: false,
            },
        ),
        (
            "HealthCheckFailed",
            CoreEvent::HealthCheckFailed {
                reason: "hc-fail".into(),
            },
        ),
        (
            "ProcessExited",
            CoreEvent::ProcessExited {
                code: Some(1),
                reason: "exit".into(),
            },
        ),
        ("BackoffElapsed", CoreEvent::BackoffElapsed),
        ("StopRequested", CoreEvent::StopRequested),
        ("RetryRequested", CoreEvent::RetryRequested),
        (
            "UpgradeRequested(v2)",
            CoreEvent::UpgradeRequested {
                target_version: "0.31.0".into(),
            },
        ),
        (
            "UpgradeStage(Verifying)",
            CoreEvent::UpgradeStageChanged(UpgradeStage::Verifying),
        ),
        (
            "UpgradeStage(Extracting)",
            CoreEvent::UpgradeStageChanged(UpgradeStage::Extracting),
        ),
        (
            "UpgradeStage(Validating)",
            CoreEvent::UpgradeStageChanged(UpgradeStage::Validating),
        ),
        (
            "UpgradeStage(Restarting)",
            CoreEvent::UpgradeStageChanged(UpgradeStage::Restarting),
        ),
        (
            "UpgradeStage(HealthChecking)",
            CoreEvent::UpgradeStageChanged(UpgradeStage::HealthChecking),
        ),
        (
            "UpgradeSucceeded(v2,user)",
            CoreEvent::UpgradeSucceeded {
                version: "0.31.0".into(),
                pid: Some(200),
                started_at_unix: 2,
                under_helper: false,
            },
        ),
        (
            "UpgradeSucceeded(v2,helper)",
            CoreEvent::UpgradeSucceeded {
                version: "0.31.0".into(),
                pid: Some(250),
                started_at_unix: 2,
                under_helper: true,
            },
        ),
        (
            "UpgradeAborted",
            CoreEvent::UpgradeAborted {
                reason: "sha-mismatch".into(),
            },
        ),
        (
            "UpgradeFailed",
            CoreEvent::UpgradeFailed {
                reason: "health-timeout".into(),
            },
        ),
        (
            "RollbackSucceeded(v1,user)",
            CoreEvent::RollbackSucceeded {
                version: "0.30.0".into(),
                pid: Some(101),
                started_at_unix: 3,
                under_helper: false,
            },
        ),
        (
            "RollbackSucceeded(v1,helper)",
            CoreEvent::RollbackSucceeded {
                version: "0.30.0".into(),
                pid: Some(151),
                started_at_unix: 3,
                under_helper: true,
            },
        ),
        (
            "RollbackFailed",
            CoreEvent::RollbackFailed {
                reason: "rollback-err".into(),
            },
        ),
    ]
}

fn format_trace(trace: &[&'static str]) -> String {
    if trace.is_empty() {
        "<initial: Stopped>".into()
    } else {
        trace.join(" -> ")
    }
}

fn check_state_invariants(m: &CoreMachine, trace: &[&'static str]) {
    match &m.status {
        CoreStatus::Starting { attempt } => {
            assert!(
                (1..=MAX_CONSECUTIVE_FAILURES).contains(attempt),
                "I3 violated: Starting.attempt={attempt} out of 1..={MAX_CONSECUTIVE_FAILURES}\nTrace: {}",
                format_trace(trace)
            );
        }
        CoreStatus::Backoff {
            attempt, wait_secs, ..
        } => {
            assert!(
                (1..MAX_CONSECUTIVE_FAILURES).contains(attempt),
                "I3 violated: Backoff.attempt={attempt} out of 1..{MAX_CONSECUTIVE_FAILURES}\nTrace: {}",
                format_trace(trace)
            );
            assert!(
                (1..=MAX_BACKOFF_SECS).contains(wait_secs) && *wait_secs == backoff_secs(*attempt),
                "I3 violated: Backoff.wait_secs={wait_secs} inconsistent with backoff_secs({attempt})\nTrace: {}",
                format_trace(trace)
            );
        }
        _ => {}
    }
}

fn check_transition_invariants(
    before: &CoreStatus,
    pre_upgrade_under_helper: Option<bool>,
    ev_name: &'static str,
    event: &CoreEvent,
    after: &CoreStatus,
    effects: &[CoreEffect],
    trace: &[&'static str],
) {
    // I1: Stopped only reacts to StartRequested; never spawns/schedules/upgrades on anything else.
    if *before == CoreStatus::Stopped && !matches!(event, CoreEvent::StartRequested) {
        assert_eq!(
            after,
            &CoreStatus::Stopped,
            "I1 violated: Stopped changed to {after:?} on {ev_name}\nTrace: {}",
            format_trace(trace)
        );
        assert!(
            effects.is_empty(),
            "I1 violated: Stopped emitted {effects:?} on {ev_name}\nTrace: {}",
            format_trace(trace)
        );
    }

    // I2: StopRequested always reaches Stopped; idempotent when already Stopped.
    if matches!(event, CoreEvent::StopRequested) {
        assert_eq!(
            after,
            &CoreStatus::Stopped,
            "I2 violated: StopRequested left status {after:?}\nTrace: {}",
            format_trace(trace)
        );
        if *before == CoreStatus::Stopped {
            assert!(
                effects.is_empty(),
                "I2 violated: StopRequested on Stopped emitted {effects:?}\nTrace: {}",
                format_trace(trace)
            );
        } else {
            assert_eq!(
                effects,
                &[CoreEffect::DisconnectStreams, CoreEffect::StopCore],
                "I2 violated: StopRequested emitted unexpected effects {effects:?}\nTrace: {}",
                format_trace(trace)
            );
        }
    }

    // I3 (effect side): every ScheduleBackoff is bounded and matches backoff_secs.
    for fx in effects {
        if let CoreEffect::ScheduleBackoff { attempt, wait_secs } = fx {
            assert!(
                (1..MAX_CONSECUTIVE_FAILURES).contains(attempt)
                    && *wait_secs <= MAX_BACKOFF_SECS
                    && *wait_secs == backoff_secs(*attempt),
                "I3 violated: ScheduleBackoff({attempt}, {wait_secs}) out of bounds\nTrace: {}",
                format_trace(trace)
            );
        }
    }

    // I5: Pre-swap UpgradeAborted restores Running with the exact pre-upgrade version and
    // `under_helper` ownership, and never disconnects/stops/spawns.
    if let (CoreStatus::Upgrading { from_version, .. }, CoreEvent::UpgradeAborted { .. }) =
        (before, event)
    {
        assert!(
            matches!(
                after,
                CoreStatus::Running {
                    version,
                    under_helper,
                    ..
                } if version == from_version && Some(*under_helper) == pre_upgrade_under_helper
            ),
            "I5 violated: UpgradeAborted did not restore Running({from_version}, under_helper={pre_upgrade_under_helper:?}), got {after:?}\nTrace: {}",
            format_trace(trace)
        );
        for forbidden in [
            CoreEffect::DisconnectStreams,
            CoreEffect::StopCore,
            CoreEffect::SpawnCore,
            CoreEffect::SpawnPreviousCore,
        ] {
            assert!(
                !effects.contains(&forbidden),
                "I5 violated: UpgradeAborted emitted forbidden effect {forbidden:?}\nTrace: {}",
                format_trace(trace)
            );
        }
    }

    // Helper supervision transfer updates Running in place without spawning or stopping.
    if let (
        CoreStatus::Running { .. },
        CoreEvent::SupervisionTransferred {
            version,
            under_helper,
            ..
        },
    ) = (before, event)
    {
        assert!(
            matches!(
                after,
                CoreStatus::Running {
                    version: after_ver,
                    under_helper: after_uh,
                    ..
                } if after_ver == version && after_uh == under_helper
            ),
            "SupervisionTransferred did not update Running ownership cleanly: got {after:?}\nTrace: {}",
            format_trace(trace)
        );
        assert_eq!(
            effects,
            &[CoreEffect::ConnectStreams],
            "SupervisionTransferred must only emit ConnectStreams (no spawn/stop), got {effects:?}\nTrace: {}",
            format_trace(trace)
        );
    }

    // I6: Post-swap UpgradeFailed transitions to RollingBack(from_version) and spawns previous core.
    if let (CoreStatus::Upgrading { from_version, .. }, CoreEvent::UpgradeFailed { .. }) =
        (before, event)
    {
        assert!(
            matches!(after, CoreStatus::RollingBack { to_version, .. } if to_version == from_version),
            "I6 violated: UpgradeFailed did not enter RollingBack({from_version}), got {after:?}\nTrace: {}",
            format_trace(trace)
        );
        assert!(
            effects.contains(&CoreEffect::DisconnectStreams)
                && effects.contains(&CoreEffect::SpawnPreviousCore),
            "I6 violated: UpgradeFailed missing DisconnectStreams/SpawnPreviousCore: {effects:?}\nTrace: {}",
            format_trace(trace)
        );
    }

    // I7: Single-spawn discipline — never emit multiple spawn/upgrade effects or spawn + stop in one step.
    let spawn_like = effects
        .iter()
        .filter(|e| {
            matches!(
                e,
                CoreEffect::SpawnCore
                    | CoreEffect::SpawnPreviousCore
                    | CoreEffect::RunUpgrade { .. }
            )
        })
        .count();
    assert!(
        spawn_like <= 1,
        "I7 violated: multiple spawn/upgrade effects in one step: {effects:?}\nTrace: {}",
        format_trace(trace)
    );
    if effects.contains(&CoreEffect::StopCore) {
        assert!(
            spawn_like == 0,
            "I7 violated: StopCore emitted alongside spawn/upgrade effect: {effects:?}\nTrace: {}",
            format_trace(trace)
        );
    }
}

fn core_event_kind(event: &CoreEvent) -> &'static str {
    match event {
        CoreEvent::StartRequested => "StartRequested",
        CoreEvent::HealthCheckPassed { .. } => "HealthCheckPassed",
        CoreEvent::HealthCheckFailed { .. } => "HealthCheckFailed",
        CoreEvent::ProcessExited { .. } => "ProcessExited",
        CoreEvent::BackoffElapsed => "BackoffElapsed",
        CoreEvent::StopRequested => "StopRequested",
        CoreEvent::RetryRequested => "RetryRequested",
        CoreEvent::UpgradeRequested { .. } => "UpgradeRequested",
        CoreEvent::UpgradeStageChanged(_) => "UpgradeStageChanged",
        CoreEvent::UpgradeSucceeded { .. } => "UpgradeSucceeded",
        CoreEvent::UpgradeAborted { .. } => "UpgradeAborted",
        CoreEvent::UpgradeFailed { .. } => "UpgradeFailed",
        CoreEvent::RollbackSucceeded { .. } => "RollbackSucceeded",
        CoreEvent::RollbackFailed { .. } => "RollbackFailed",
        CoreEvent::SupervisionTransferred { .. } => "SupervisionTransferred",
    }
}

const ALL_CORE_EVENT_KINDS: &[&str] = &[
    "StartRequested",
    "HealthCheckPassed",
    "HealthCheckFailed",
    "ProcessExited",
    "BackoffElapsed",
    "StopRequested",
    "RetryRequested",
    "UpgradeRequested",
    "UpgradeStageChanged",
    "UpgradeSucceeded",
    "UpgradeAborted",
    "UpgradeFailed",
    "RollbackSucceeded",
    "RollbackFailed",
    "SupervisionTransferred",
];

fn core_status_kind(status: &CoreStatus) -> &'static str {
    match status {
        CoreStatus::Stopped => "Stopped",
        CoreStatus::Starting { .. } => "Starting",
        CoreStatus::Running { .. } => "Running",
        CoreStatus::Backoff { .. } => "Backoff",
        CoreStatus::GaveUp { .. } => "GaveUp",
        CoreStatus::Upgrading { .. } => "Upgrading",
        CoreStatus::RollingBack { .. } => "RollingBack",
    }
}

const ALL_CORE_STATUS_KINDS: &[&str] = &[
    "Stopped",
    "Starting",
    "Running",
    "Backoff",
    "GaveUp",
    "Upgrading",
    "RollingBack",
];

fn upgrade_stage_kind(stage: UpgradeStage) -> &'static str {
    match stage {
        UpgradeStage::Downloading => "Downloading",
        UpgradeStage::Verifying => "Verifying",
        UpgradeStage::Extracting => "Extracting",
        UpgradeStage::Validating => "Validating",
        UpgradeStage::Restarting => "Restarting",
        UpgradeStage::HealthChecking => "HealthChecking",
    }
}

const ALL_UPGRADE_STAGE_KINDS: &[&str] = &[
    "Downloading",
    "Verifying",
    "Extracting",
    "Validating",
    "Restarting",
    "HealthChecking",
];

#[test]
fn exhaustive_bfs_verifies_core_machine_safety_and_liveness() {
    let events = canonical_events();
    let covered_events: BTreeSet<&'static str> =
        events.iter().map(|(_, ev)| core_event_kind(ev)).collect();
    let expected_events: BTreeSet<&'static str> = ALL_CORE_EVENT_KINDS.iter().copied().collect();
    assert_eq!(
        covered_events, expected_events,
        "canonical_events() must cover every CoreEvent variant"
    );
    let init = CoreMachine::new();
    let init_key = state_key(&init);

    let mut visited: BTreeMap<StateKey, (CoreMachine, Vec<&'static str>, Option<bool>)> =
        BTreeMap::new();
    let mut adj: BTreeMap<StateKey, Vec<StateKey>> = BTreeMap::new();
    let mut queue = VecDeque::new();

    check_state_invariants(&init, &[]);
    visited.insert(init_key.clone(), (init, Vec::new(), None));
    queue.push_back(init_key);

    let mut transitions_checked: usize = 0;

    while let Some(cur_key) = queue.pop_front() {
        let (cur_machine, cur_trace, cur_pre_uh) = visited
            .get(&cur_key)
            .cloned()
            .expect("queued key exists in visited");

        let mut next_keys = Vec::with_capacity(events.len());
        for (ev_name, ev) in &events {
            let mut next = cur_machine.clone();
            let effects = next.step(ev.clone());
            transitions_checked += 1;

            let mut next_trace = cur_trace.clone();
            next_trace.push(ev_name);

            check_transition_invariants(
                &cur_machine.status,
                cur_pre_uh,
                ev_name,
                ev,
                &next.status,
                &effects,
                &next_trace,
            );
            check_state_invariants(&next, &next_trace);

            let next_pre_uh = match (&cur_machine.status, &next.status) {
                (CoreStatus::Running { under_helper, .. }, CoreStatus::Upgrading { .. }) => {
                    Some(*under_helper)
                }
                (_, CoreStatus::Upgrading { .. }) => cur_pre_uh,
                _ => None,
            };

            let nk = state_key(&next);
            next_keys.push(nk.clone());
            if !visited.contains_key(&nk) {
                visited.insert(nk.clone(), (next, next_trace, next_pre_uh));
                queue.push_back(nk);
            }
        }
        adj.insert(cur_key, next_keys);
    }

    // Confirm state space is finite and reaches every CoreStatus variant (both user & helper)
    // and every UpgradeStage variant.
    assert!(
        visited.len() >= 10 && visited.len() <= 1500,
        "unexpected reachable state count: {}",
        visited.len()
    );
    let reached_statuses: BTreeSet<&'static str> = visited
        .values()
        .map(|(m, _, _)| core_status_kind(&m.status))
        .collect();
    let expected_statuses: BTreeSet<&'static str> = ALL_CORE_STATUS_KINDS.iter().copied().collect();
    assert_eq!(
        reached_statuses, expected_statuses,
        "BFS must reach every CoreStatus variant"
    );
    let reached_stages: BTreeSet<&'static str> = visited
        .values()
        .filter_map(|(m, _, _)| match m.status {
            CoreStatus::Upgrading { stage, .. } => Some(upgrade_stage_kind(stage)),
            _ => None,
        })
        .collect();
    let expected_stages: BTreeSet<&'static str> = ALL_UPGRADE_STAGE_KINDS.iter().copied().collect();
    assert_eq!(
        reached_stages, expected_stages,
        "BFS must reach every UpgradeStage variant"
    );
    assert!(
        visited.values().any(|(m, _, _)| m.status.is_under_helper()),
        "expected reachable Running state with under_helper == true"
    );

    // I4: Bounded crash loop — from every Starting/Backoff state, repeated failure + BackoffElapsed
    // reaches GaveUp within at most 2 * MAX_CONSECUTIVE_FAILURES steps.
    for (m, trace, _) in visited.values() {
        if matches!(
            m.status,
            CoreStatus::Starting { .. } | CoreStatus::Backoff { .. }
        ) {
            let mut sim = m.clone();
            let mut steps = 0;
            while !matches!(sim.status, CoreStatus::GaveUp { .. }) {
                assert!(
                    steps <= (MAX_CONSECUTIVE_FAILURES * 2) as usize,
                    "I4 violated: crash loop did not reach GaveUp within bound from {}\nCurrent: {:?}",
                    format_trace(trace),
                    sim.status
                );
                let ev = match sim.status {
                    CoreStatus::Starting { .. } => CoreEvent::HealthCheckFailed {
                        reason: "boom".into(),
                    },
                    CoreStatus::Backoff { .. } => CoreEvent::BackoffElapsed,
                    _ => unreachable!(),
                };
                sim.step(ev);
                steps += 1;
            }
        }
    }

    // I8: No wedged state — Running is reachable from EVERY reachable state.
    let mut rev_adj: BTreeMap<StateKey, Vec<StateKey>> = BTreeMap::new();
    for (src, dsts) in &adj {
        for dst in dsts {
            rev_adj.entry(dst.clone()).or_default().push(src.clone());
        }
    }
    let mut can_reach_running: BTreeSet<StateKey> = BTreeSet::new();
    let mut rev_q = VecDeque::new();
    for (k, (m, _, _)) in &visited {
        if m.status.is_running() {
            can_reach_running.insert(k.clone());
            rev_q.push_back(k.clone());
        }
    }
    while let Some(k) = rev_q.pop_front() {
        if let Some(preds) = rev_adj.get(&k) {
            for p in preds {
                if can_reach_running.insert(p.clone()) {
                    rev_q.push_back(p.clone());
                }
            }
        }
    }
    for (k, (m, trace, _)) in &visited {
        assert!(
            can_reach_running.contains(k),
            "I8 violated: wedged state {:?} cannot reach Running\nTrace: {}",
            m.status,
            format_trace(trace)
        );
    }

    eprintln!(
        "[formal_core_machine] Exhaustively verified {} reachable states and {} transitions across invariants I1-I8.",
        visited.len(),
        transitions_checked
    );
}
