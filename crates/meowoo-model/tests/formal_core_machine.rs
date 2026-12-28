//! Exhaustive finite-state BFS model checker executed directly against the real
//! `CoreMachine::step` implementation in `crates/meowoo-model/src/core_machine.rs`.
//!
//! Instead of a hand-translated model that can drift from Rust code, this checker
//! enumerates every reachable `CoreMachine` state under canonical abstract payloads
//! and verifies safety and liveness invariants across every `(state, event)` pair,
//! reporting the shortest concrete event trace on any violation.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use meowoo_model::core_machine::{
    CoreEffect, CoreEvent, CoreMachine, CoreSession, CoreStatus, MAX_BACKOFF_SECS,
    MAX_CONSECUTIVE_FAILURES, UpgradeStage, backoff_secs,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExpectedPreUpgrade {
    None,
    Alive { under_helper: bool },
    Exited,
}

fn canonical_events() -> Vec<(&'static str, CoreEvent)> {
    vec![
        ("StartRequested", CoreEvent::StartRequested),
        (
            "HealthCheckPassed(v1,user)",
            CoreEvent::HealthCheckPassed(
                "0.30.0".into(),
                CoreSession {
                    pid: Some(100),
                    started_at_unix: 1,
                    under_helper: false,
                },
            ),
        ),
        (
            "HealthCheckPassed(v1,helper)",
            CoreEvent::HealthCheckPassed(
                "0.30.0".into(),
                CoreSession {
                    pid: Some(150),
                    started_at_unix: 1,
                    under_helper: true,
                },
            ),
        ),
        (
            "SupervisionTransferred(helper)",
            CoreEvent::SupervisionTransferred(
                "0.30.0".into(),
                CoreSession {
                    pid: Some(150),
                    started_at_unix: 1,
                    under_helper: true,
                },
            ),
        ),
        (
            "SupervisionTransferred(user)",
            CoreEvent::SupervisionTransferred(
                "0.30.0".into(),
                CoreSession {
                    pid: Some(100),
                    started_at_unix: 1,
                    under_helper: false,
                },
            ),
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
            "UpgradeStage(Downloading)",
            CoreEvent::UpgradeStageChanged(UpgradeStage::Downloading),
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
            "UpgradeStage(Authorizing)",
            CoreEvent::UpgradeStageChanged(UpgradeStage::Authorizing),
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
            CoreEvent::UpgradeSucceeded(
                "0.31.0".into(),
                CoreSession {
                    pid: Some(200),
                    started_at_unix: 2,
                    under_helper: false,
                },
            ),
        ),
        (
            "UpgradeSucceeded(v2,helper)",
            CoreEvent::UpgradeSucceeded(
                "0.31.0".into(),
                CoreSession {
                    pid: Some(250),
                    started_at_unix: 2,
                    under_helper: true,
                },
            ),
        ),
        (
            "UpgradeAborted",
            CoreEvent::UpgradeAborted {
                reason: "sha-mismatch".into(),
            },
        ),
        ("UpgradeCanceled", CoreEvent::UpgradeCanceled),
        (
            "UpgradeFailed",
            CoreEvent::UpgradeFailed {
                reason: "health-timeout".into(),
            },
        ),
        (
            "RollbackSucceeded(v1,user)",
            CoreEvent::RollbackSucceeded(
                "0.30.0".into(),
                CoreSession {
                    pid: Some(101),
                    started_at_unix: 3,
                    under_helper: false,
                },
            ),
        ),
        (
            "RollbackSucceeded(v1,helper)",
            CoreEvent::RollbackSucceeded(
                "0.30.0".into(),
                CoreSession {
                    pid: Some(151),
                    started_at_unix: 3,
                    under_helper: true,
                },
            ),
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

fn is_expected_pre_swap_stage(stage: UpgradeStage) -> bool {
    matches!(
        stage,
        UpgradeStage::Downloading
            | UpgradeStage::Verifying
            | UpgradeStage::Extracting
            | UpgradeStage::Validating
            | UpgradeStage::Authorizing
    )
}

fn check_state_invariants(
    m: &CoreMachine,
    pre_upgrade: ExpectedPreUpgrade,
    trace: &[&'static str],
) {
    if let CoreStatus::Upgrading { stage, .. } = m.status {
        assert_eq!(
            stage.is_pre_swap(),
            is_expected_pre_swap_stage(stage),
            "UpgradeStage::is_pre_swap() mismatch for {stage:?}\nTrace: {}",
            format_trace(trace)
        );
    }
    let expected_live = match (&m.status, pre_upgrade) {
        (CoreStatus::Running { .. }, _) => true,
        (CoreStatus::Upgrading { stage, .. }, ExpectedPreUpgrade::Alive { .. }) => {
            is_expected_pre_swap_stage(*stage)
        }
        _ => false,
    };
    assert_eq!(
        m.status.live_session().is_some(),
        expected_live,
        "published session must match process liveness: {}",
        format_trace(trace)
    );
    assert_eq!(
        m.has_live_core(),
        expected_live,
        "has_live_core() mismatch for status={:?}, pre_upgrade={pre_upgrade:?}\nTrace: {}",
        m.status,
        format_trace(trace)
    );
    let expected_pre_swap_helper = matches!(
        (&m.status, pre_upgrade),
        (
            CoreStatus::Upgrading { stage, .. },
            ExpectedPreUpgrade::Alive { under_helper: true }
        ) if is_expected_pre_swap_stage(*stage)
    );
    assert_eq!(
        m.is_pre_swap_under_helper(),
        expected_pre_swap_helper,
        "is_pre_swap_under_helper() mismatch for status={:?}, pre_upgrade={pre_upgrade:?}\nTrace: {}",
        m.status,
        format_trace(trace)
    );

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
    pre_upgrade: ExpectedPreUpgrade,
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

    if let (
        CoreStatus::Starting { attempt },
        CoreEvent::HealthCheckFailed { reason } | CoreEvent::ProcessExited { reason, .. },
    ) = (before, event)
    {
        let last = if *attempt >= MAX_CONSECUTIVE_FAILURES {
            CoreEffect::NotifyError {
                title: "内核连续启动失败".into(),
                detail: reason.clone(),
            }
        } else {
            CoreEffect::ScheduleBackoff {
                attempt: *attempt,
                wait_secs: backoff_secs(*attempt),
            }
        };
        assert_eq!(
            effects,
            &[CoreEffect::DisconnectStreams, CoreEffect::StopCore, last],
            "I3 violated: startup cleanup must precede retry or notification\nTrace: {}",
            format_trace(trace)
        );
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

    if let (CoreStatus::Upgrading { .. }, CoreEvent::ProcessExited { reason, .. }) = (before, event)
    {
        let mut expected = before.clone();
        if let CoreStatus::Upgrading { previous, .. } = &mut expected
            && matches!(pre_upgrade, ExpectedPreUpgrade::Alive { .. })
        {
            *previous = meowoo_model::PreUpgradeCore::Exited {
                reason: reason.clone(),
            };
        }
        assert_eq!(
            after,
            &expected,
            "I5 violated: an exit must only record the first exit reason during Upgrading\nTrace: {}",
            format_trace(trace)
        );
        match pre_upgrade {
            ExpectedPreUpgrade::Alive { .. } => {
                assert_eq!(
                    effects,
                    &[CoreEffect::DisconnectStreams],
                    "I5 violated: first ProcessExited during Upgrading must emit DisconnectStreams, got {effects:?}\nTrace: {}",
                    format_trace(trace)
                );
            }
            ExpectedPreUpgrade::Exited => {
                assert!(
                    effects.is_empty(),
                    "I5 violated: duplicate ProcessExited during Upgrading must be idempotent, got {effects:?}\nTrace: {}",
                    format_trace(trace)
                );
            }
            ExpectedPreUpgrade::None => {
                panic!(
                    "I5 violated: reached Upgrading with no pre-upgrade tracking\nTrace: {}",
                    format_trace(trace)
                );
            }
        }
    }

    if let (
        CoreStatus::Upgrading { from_version, .. },
        CoreEvent::UpgradeAborted { .. } | CoreEvent::UpgradeCanceled,
    ) = (before, event)
    {
        let is_canceled = matches!(event, CoreEvent::UpgradeCanceled);
        match pre_upgrade {
            ExpectedPreUpgrade::Alive {
                under_helper: expected_uh,
            } => {
                assert!(
                    matches!(
                        after,
                        CoreStatus::Running {
                            version,
                            under_helper,
                            ..
                        } if version == from_version && *under_helper == expected_uh
                    ),
                    "I5 violated: {ev_name} with live pre-upgrade core did not restore Running({from_version}, under_helper={expected_uh}), got {after:?}\nTrace: {}",
                    format_trace(trace)
                );
                if is_canceled {
                    assert!(
                        effects.is_empty(),
                        "I5 violated: UpgradeCanceled with live pre-upgrade core must emit no effects, got {effects:?}\nTrace: {}",
                        format_trace(trace)
                    );
                } else {
                    assert!(
                        matches!(effects, [CoreEffect::NotifyError { .. }]),
                        "I5 violated: UpgradeAborted with live pre-upgrade core must emit only NotifyError, got {effects:?}\nTrace: {}",
                        format_trace(trace)
                    );
                }
            }
            ExpectedPreUpgrade::Exited => {
                assert!(
                    matches!(
                        after,
                        CoreStatus::Backoff {
                            attempt: 1,
                            wait_secs,
                            ..
                        } if *wait_secs == backoff_secs(1)
                    ),
                    "I5 violated: {ev_name} after pre-swap ProcessExited must enter Backoff(1), got {after:?}\nTrace: {}",
                    format_trace(trace)
                );
                let expected_backoff = CoreEffect::ScheduleBackoff {
                    attempt: 1,
                    wait_secs: backoff_secs(1),
                };
                if is_canceled {
                    assert_eq!(
                        effects,
                        &[CoreEffect::DisconnectStreams, expected_backoff],
                        "I5 violated: UpgradeCanceled after pre-swap ProcessExited must emit DisconnectStreams + ScheduleBackoff without NotifyError, got {effects:?}\nTrace: {}",
                        format_trace(trace)
                    );
                } else {
                    assert!(
                        matches!(
                            effects,
                            [
                                CoreEffect::DisconnectStreams,
                                CoreEffect::ScheduleBackoff { attempt: 1, wait_secs },
                                CoreEffect::NotifyError { .. },
                            ] if *wait_secs == backoff_secs(1)
                        ),
                        "I5 violated: UpgradeAborted after pre-swap ProcessExited must emit DisconnectStreams + ScheduleBackoff + NotifyError, got {effects:?}\nTrace: {}",
                        format_trace(trace)
                    );
                }
            }
            ExpectedPreUpgrade::None => {
                panic!(
                    "I5 violated: {ev_name} reached with no pre-upgrade state\nTrace: {}",
                    format_trace(trace)
                );
            }
        }
    }

    let success_allowed = match event {
        CoreEvent::HealthCheckPassed(..) => matches!(before, CoreStatus::Starting { .. }),
        CoreEvent::SupervisionTransferred(..) => matches!(before, CoreStatus::Running { .. }),
        CoreEvent::UpgradeSucceeded(..) => matches!(before, CoreStatus::Upgrading { .. }),
        CoreEvent::RollbackSucceeded(..) => matches!(before, CoreStatus::RollingBack { .. }),
        _ => true,
    };
    if !success_allowed {
        assert_eq!(
            before,
            after,
            "out-of-phase {ev_name} changed state: {}",
            format_trace(trace)
        );
        assert!(
            effects.is_empty(),
            "out-of-phase {ev_name} produced {effects:?}: {}",
            format_trace(trace)
        );
    }

    if success_allowed
        && let CoreEvent::HealthCheckPassed(version, session)
        | CoreEvent::SupervisionTransferred(version, session)
        | CoreEvent::UpgradeSucceeded(version, session)
        | CoreEvent::RollbackSucceeded(version, session) = event
    {
        assert_eq!(
            after,
            &CoreStatus::Running {
                version: version.clone(),
                pid: session.pid,
                started_at_unix: session.started_at_unix,
                under_helper: session.under_helper,
            },
            "successful {ev_name} lost session information: {}",
            format_trace(trace)
        );
        assert_eq!(
            effects,
            [CoreEffect::ConnectStreams],
            "{ev_name} must only reconnect streams: {}",
            format_trace(trace)
        );
    }

    // Helper supervision transfer updates Running in place without spawning or stopping.
    if let (
        CoreStatus::Running { .. },
        CoreEvent::SupervisionTransferred(version, CoreSession { under_helper, .. }),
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
        CoreEvent::HealthCheckPassed(..) => "HealthCheckPassed",
        CoreEvent::HealthCheckFailed { .. } => "HealthCheckFailed",
        CoreEvent::ProcessExited { .. } => "ProcessExited",
        CoreEvent::BackoffElapsed => "BackoffElapsed",
        CoreEvent::StopRequested => "StopRequested",
        CoreEvent::RetryRequested => "RetryRequested",
        CoreEvent::UpgradeRequested { .. } => "UpgradeRequested",
        CoreEvent::UpgradeStageChanged(_) => "UpgradeStageChanged",
        CoreEvent::UpgradeSucceeded(..) => "UpgradeSucceeded",
        CoreEvent::UpgradeAborted { .. } => "UpgradeAborted",
        CoreEvent::UpgradeCanceled => "UpgradeCanceled",
        CoreEvent::UpgradeFailed { .. } => "UpgradeFailed",
        CoreEvent::RollbackSucceeded(..) => "RollbackSucceeded",
        CoreEvent::RollbackFailed { .. } => "RollbackFailed",
        CoreEvent::SupervisionTransferred(..) => "SupervisionTransferred",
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
    "UpgradeCanceled",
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
        UpgradeStage::Authorizing => "Authorizing",
        UpgradeStage::Restarting => "Restarting",
        UpgradeStage::HealthChecking => "HealthChecking",
    }
}

const ALL_UPGRADE_STAGE_KINDS: &[&str] = &[
    "Downloading",
    "Verifying",
    "Extracting",
    "Validating",
    "Authorizing",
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

    let mut visited: BTreeMap<CoreMachine, (Vec<&'static str>, ExpectedPreUpgrade)> =
        BTreeMap::new();
    let mut adj: BTreeMap<CoreMachine, Vec<CoreMachine>> = BTreeMap::new();
    let mut queue = VecDeque::new();

    check_state_invariants(&init, ExpectedPreUpgrade::None, &[]);
    visited.insert(init.clone(), (Vec::new(), ExpectedPreUpgrade::None));
    queue.push_back(init);

    let mut transitions_checked: usize = 0;

    while let Some(cur_machine) = queue.pop_front() {
        let (cur_trace, cur_pre) = visited
            .get(&cur_machine)
            .cloned()
            .expect("queued state exists in visited");

        let mut next_states = Vec::with_capacity(events.len());
        for (ev_name, ev) in &events {
            let mut next = cur_machine.clone();
            let effects = next.step(ev.clone());
            transitions_checked += 1;

            let mut next_trace = cur_trace.clone();
            next_trace.push(ev_name);

            check_transition_invariants(
                &cur_machine.status,
                cur_pre,
                ev_name,
                ev,
                &next.status,
                &effects,
                &next_trace,
            );
            let next_pre = match (&cur_machine.status, ev, &next.status) {
                (CoreStatus::Running { under_helper, .. }, _, CoreStatus::Upgrading { .. }) => {
                    ExpectedPreUpgrade::Alive {
                        under_helper: *under_helper,
                    }
                }
                (
                    CoreStatus::Upgrading { .. },
                    CoreEvent::ProcessExited { .. },
                    CoreStatus::Upgrading { .. },
                ) => ExpectedPreUpgrade::Exited,
                (_, _, CoreStatus::Upgrading { .. }) => cur_pre,
                _ => ExpectedPreUpgrade::None,
            };
            check_state_invariants(&next, next_pre, &next_trace);

            next_states.push(next.clone());
            if !visited.contains_key(&next) {
                visited.insert(next.clone(), (next_trace, next_pre));
                queue.push_back(next);
            }
        }
        adj.insert(cur_machine, next_states);
    }

    assert!(
        visited.len() >= 10 && visited.len() <= 1500,
        "unexpected reachable state count: {}",
        visited.len()
    );
    let reached_statuses: BTreeSet<&'static str> = visited
        .keys()
        .map(|m| core_status_kind(&m.status))
        .collect();
    let expected_statuses: BTreeSet<&'static str> = ALL_CORE_STATUS_KINDS.iter().copied().collect();
    assert_eq!(
        reached_statuses, expected_statuses,
        "BFS must reach every CoreStatus variant"
    );
    let reached_stages: BTreeSet<&'static str> = visited
        .keys()
        .filter_map(|m| match m.status {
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
        visited.keys().any(|m| m.status.is_under_helper()),
        "expected reachable Running state with under_helper == true"
    );
    assert!(
        visited
            .values()
            .any(|(_, pre)| *pre == ExpectedPreUpgrade::Exited),
        "expected reachable Upgrading state where pre-upgrade core exited"
    );

    // I4: Bounded crash loop — from every Starting/Backoff state, repeated failure + BackoffElapsed
    // reaches GaveUp within at most 2 * MAX_CONSECUTIVE_FAILURES steps.
    for (m, (trace, _)) in &visited {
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
    let mut rev_adj: BTreeMap<CoreMachine, Vec<CoreMachine>> = BTreeMap::new();
    for (src, dsts) in &adj {
        for dst in dsts {
            rev_adj.entry(dst.clone()).or_default().push(src.clone());
        }
    }
    let mut can_reach_running: BTreeSet<CoreMachine> = BTreeSet::new();
    let mut rev_q = VecDeque::new();
    for m in visited.keys() {
        if m.status.is_running() {
            can_reach_running.insert(m.clone());
            rev_q.push_back(m.clone());
        }
    }
    while let Some(m) = rev_q.pop_front() {
        if let Some(preds) = rev_adj.get(&m) {
            for p in preds {
                if can_reach_running.insert(p.clone()) {
                    rev_q.push_back(p.clone());
                }
            }
        }
    }
    for (m, (trace, _)) in &visited {
        assert!(
            can_reach_running.contains(m),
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
