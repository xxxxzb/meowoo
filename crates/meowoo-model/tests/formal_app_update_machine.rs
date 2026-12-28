//! Exhaustive finite-state BFS model checker executed directly against the real
//! `AppUpdateMachine::step` implementation in `crates/meowoo-model/src/app_update_machine.rs`.
//!
//! Uses a sound bisimulation projection that factors out raw monotonic `op_id` values while
//! firing BOTH matching (`active_op_id`) and stale (`active_op_id + 99`) operation IDs from
//! every reachable state, verifying safety and liveness invariants A1-A10.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use meowoo_model::app_update_machine::{
    AppUpdateEffect, AppUpdateEvent, AppUpdateFailureStage, AppUpdateMachine, AppUpdateOffer,
    AppUpdateStatus, AppVersion, ManualUpdateReason, UpdateCapability,
};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct StateKey {
    status_repr: String,
    has_active_op: bool,
    active_manual: bool,
    staged_version: Option<String>,
    suppressed_auto_version: Option<String>,
}

fn state_key(m: &AppUpdateMachine) -> StateKey {
    StateKey {
        status_repr: format!("{:?}", m.status),
        has_active_op: m.active_op_id().is_some(),
        active_manual: m.active_manual(),
        staged_version: m.staged_ready_version().map(str::to_string),
        suppressed_auto_version: m.suppressed_auto_version().map(str::to_string),
    }
}

fn sample_offer(version: &str) -> AppUpdateOffer {
    AppUpdateOffer {
        version: version.into(),
        release_url: format!("https://github.com/xxxxzb/meowoo/releases/tag/v{version}"),
        notes: Some("notes".into()),
        asset_name: format!("Meowoo-{version}-macos-arm64.zip"),
        size_bytes: 1_000,
    }
}

fn events_for_state(m: &AppUpdateMachine) -> Vec<(&'static str, AppUpdateEvent, bool)> {
    let active = m.active_op_id().unwrap_or(1);
    let stale = m.active_op_id().unwrap_or(0).wrapping_add(99);
    let has_active = m.active_op_id().is_some();

    // Tuple: (label, event, is_stale_op)
    vec![
        (
            "CheckRequested(silent)",
            AppUpdateEvent::CheckRequested { manual: false },
            false,
        ),
        (
            "CheckRequested(manual)",
            AppUpdateEvent::CheckRequested { manual: true },
            false,
        ),
        (
            "CheckFoundUpToDate(match)",
            AppUpdateEvent::CheckFoundUpToDate {
                op_id: active,
                checked_at_unix: 100,
            },
            !has_active,
        ),
        (
            "CheckFoundUpToDate(stale)",
            AppUpdateEvent::CheckFoundUpToDate {
                op_id: stale,
                checked_at_unix: 100,
            },
            true,
        ),
        (
            "CheckFoundNewer(v2,Replaceable,match)",
            AppUpdateEvent::CheckFoundNewer {
                op_id: active,
                offer: sample_offer("0.3.0"),
                capability: UpdateCapability::Replaceable,
            },
            !has_active,
        ),
        (
            "CheckFoundNewer(v3,Replaceable,match)",
            AppUpdateEvent::CheckFoundNewer {
                op_id: active,
                offer: sample_offer("0.4.0"),
                capability: UpdateCapability::Replaceable,
            },
            !has_active,
        ),
        (
            "CheckFoundNewer(v2,Translocation,match)",
            AppUpdateEvent::CheckFoundNewer {
                op_id: active,
                offer: sample_offer("0.3.0"),
                capability: UpdateCapability::ManualOnly(ManualUpdateReason::AppTranslocation),
            },
            !has_active,
        ),
        (
            "CheckFoundNewer(v2,ReadOnly,match)",
            AppUpdateEvent::CheckFoundNewer {
                op_id: active,
                offer: sample_offer("0.3.0"),
                capability: UpdateCapability::ManualOnly(ManualUpdateReason::ReadOnlyDirectory),
            },
            !has_active,
        ),
        (
            "CheckFoundNewer(v2,DevBuild,match)",
            AppUpdateEvent::CheckFoundNewer {
                op_id: active,
                offer: sample_offer("0.3.0"),
                capability: UpdateCapability::ManualOnly(ManualUpdateReason::DevelopmentBuild),
            },
            !has_active,
        ),
        (
            "CheckFoundNewer(v2,Unsupported,match)",
            AppUpdateEvent::CheckFoundNewer {
                op_id: active,
                offer: sample_offer("0.3.0"),
                capability: UpdateCapability::ManualOnly(ManualUpdateReason::UnsupportedPlatform),
            },
            !has_active,
        ),
        (
            "CheckFoundNewer(v2,MissingKey,match)",
            AppUpdateEvent::CheckFoundNewer {
                op_id: active,
                offer: sample_offer("0.3.0"),
                capability: UpdateCapability::ManualOnly(ManualUpdateReason::MissingPublicKey),
            },
            !has_active,
        ),
        (
            "CheckFoundNewer(stale)",
            AppUpdateEvent::CheckFoundNewer {
                op_id: stale,
                offer: sample_offer("0.3.0"),
                capability: UpdateCapability::Replaceable,
            },
            true,
        ),
        (
            "CheckFailed(match)",
            AppUpdateEvent::CheckFailed {
                op_id: active,
                reason: "net-err".into(),
            },
            !has_active,
        ),
        (
            "CheckFailed(stale)",
            AppUpdateEvent::CheckFailed {
                op_id: stale,
                reason: "stale-err".into(),
            },
            true,
        ),
        (
            "DownloadProgress(half,match)",
            AppUpdateEvent::DownloadProgress {
                op_id: active,
                received_bytes: 500,
                total_bytes: 1_000,
            },
            !has_active,
        ),
        (
            "DownloadProgress(over,match)",
            AppUpdateEvent::DownloadProgress {
                op_id: active,
                received_bytes: 1_500,
                total_bytes: 1_000,
            },
            !has_active,
        ),
        (
            "DownloadProgress(stale)",
            AppUpdateEvent::DownloadProgress {
                op_id: stale,
                received_bytes: 500,
                total_bytes: 1_000,
            },
            true,
        ),
        (
            "DownloadFinished(match)",
            AppUpdateEvent::DownloadFinished { op_id: active },
            !has_active,
        ),
        (
            "DownloadFinished(stale)",
            AppUpdateEvent::DownloadFinished { op_id: stale },
            true,
        ),
        (
            "VerifySucceeded(v2,match)",
            AppUpdateEvent::VerifySucceeded {
                op_id: active,
                version: "0.3.0".into(),
                release_url: "https://github.com/xxxxzb/meowoo/releases/tag/v0.3.0".into(),
                notes: Some("notes".into()),
            },
            !has_active,
        ),
        (
            "VerifySucceeded(v3,match)",
            AppUpdateEvent::VerifySucceeded {
                op_id: active,
                version: "0.4.0".into(),
                release_url: "https://github.com/xxxxzb/meowoo/releases/tag/v0.4.0".into(),
                notes: Some("notes".into()),
            },
            !has_active,
        ),
        (
            "VerifySucceeded(stale)",
            AppUpdateEvent::VerifySucceeded {
                op_id: stale,
                version: "0.3.0".into(),
                release_url: "https://github.com/xxxxzb/meowoo/releases/tag/v0.3.0".into(),
                notes: None,
            },
            true,
        ),
        (
            "DownloadFailed(match)",
            AppUpdateEvent::DownloadOrVerifyFailed {
                op_id: active,
                stage: AppUpdateFailureStage::Download,
                reason: "dl-err".into(),
            },
            !has_active,
        ),
        (
            "VerifyFailed(match)",
            AppUpdateEvent::DownloadOrVerifyFailed {
                op_id: active,
                stage: AppUpdateFailureStage::Verify,
                reason: "sig-err".into(),
            },
            !has_active,
        ),
        (
            "DownloadOrVerifyFailed(stale)",
            AppUpdateEvent::DownloadOrVerifyFailed {
                op_id: stale,
                stage: AppUpdateFailureStage::Verify,
                reason: "stale-sig".into(),
            },
            true,
        ),
        (
            "RestartToUpdateRequested",
            AppUpdateEvent::RestartToUpdateRequested,
            false,
        ),
        (
            "HandoffFailed",
            AppUpdateEvent::HandoffFailed {
                reason: "handoff-err".into(),
            },
            false,
        ),
        (
            "OpenManualDownloadRequested",
            AppUpdateEvent::OpenManualDownloadRequested,
            false,
        ),
        (
            "RollbackObserved",
            AppUpdateEvent::RollbackObserved {
                failed_version: "0.3.0".into(),
                reason: "crash".into(),
            },
            false,
        ),
        ("DismissError", AppUpdateEvent::DismissError, false),
    ]
}

fn format_trace(trace: &[&'static str]) -> String {
    if trace.is_empty() {
        "<initial: Idle>".into()
    } else {
        trace.join(" -> ")
    }
}

fn check_state_invariants(m: &AppUpdateMachine, trace: &[&'static str]) {
    // A9: Active states always have active_op_id; quiescent states never do; progress is clamped.
    match &m.status {
        AppUpdateStatus::Checking { .. } | AppUpdateStatus::Verifying { .. } => {
            assert!(
                m.active_op_id().is_some(),
                "A9 violated: active status {:?} has active_op_id=None\nTrace: {}",
                m.status,
                format_trace(trace)
            );
        }
        AppUpdateStatus::Downloading {
            received_bytes,
            total_bytes,
            ..
        } => {
            assert!(
                m.active_op_id().is_some(),
                "A9 violated: Downloading has active_op_id=None\nTrace: {}",
                format_trace(trace)
            );
            if *total_bytes > 0 {
                assert!(
                    received_bytes <= total_bytes,
                    "A9 violated: received_bytes ({received_bytes}) > total_bytes ({total_bytes})\nTrace: {}",
                    format_trace(trace)
                );
            }
        }
        AppUpdateStatus::Idle
        | AppUpdateStatus::UpToDate { .. }
        | AppUpdateStatus::ReadyToRestart { .. }
        | AppUpdateStatus::ManualDownloadRequired { .. }
        | AppUpdateStatus::Installing { .. }
        | AppUpdateStatus::Failed { .. } => {
            assert!(
                m.active_op_id().is_none(),
                "A9 violated: quiescent status {:?} has active_op_id={:?}\nTrace: {}",
                m.status,
                m.active_op_id(),
                format_trace(trace)
            );
        }
    }
}

fn check_transition_invariants(
    before: &AppUpdateMachine,
    ev_name: &'static str,
    event: &AppUpdateEvent,
    is_stale_op: bool,
    after: &AppUpdateMachine,
    effects: &[AppUpdateEffect],
    trace: &[&'static str],
) {
    // A1: At most one network/install effect per step, never ApplyAndRestart with network ops.
    let net_or_install = effects
        .iter()
        .filter(|e| {
            matches!(
                e,
                AppUpdateEffect::StartCheck { .. }
                    | AppUpdateEffect::StartDownloadAndVerify { .. }
                    | AppUpdateEffect::ApplyAndRestart { .. }
            )
        })
        .count();
    assert!(
        net_or_install <= 1,
        "A1 violated: multiple network/install effects in one step: {effects:?}\nTrace: {}",
        format_trace(trace)
    );

    // A2: The operation ID and the callback phase are independent fences.
    let wrong_phase = match event {
        AppUpdateEvent::CheckFoundUpToDate { .. }
        | AppUpdateEvent::CheckFoundNewer { .. }
        | AppUpdateEvent::CheckFailed { .. } => {
            !matches!(before.status, AppUpdateStatus::Checking { .. })
        }
        AppUpdateEvent::DownloadProgress { .. } | AppUpdateEvent::DownloadFinished { .. } => {
            !matches!(before.status, AppUpdateStatus::Downloading { .. })
        }
        AppUpdateEvent::VerifySucceeded { .. } => {
            !matches!(before.status, AppUpdateStatus::Verifying { .. })
        }
        AppUpdateEvent::DownloadOrVerifyFailed { .. } => !matches!(
            before.status,
            AppUpdateStatus::Downloading { .. } | AppUpdateStatus::Verifying { .. }
        ),
        _ => false,
    };
    if is_stale_op || wrong_phase {
        assert_eq!(
            before.active_op_id(),
            after.active_op_id(),
            "A2 violated: rejected event {ev_name} changed operation ID\nTrace: {}",
            format_trace(trace)
        );
        assert_eq!(
            state_key(before),
            state_key(after),
            "A2 violated: rejected event {ev_name} mutated state from {:?} to {:?}\nTrace: {}",
            before.status,
            after.status,
            format_trace(trace)
        );
        assert!(
            effects.is_empty(),
            "A2 violated: rejected event {ev_name} emitted effects {effects:?}\nTrace: {}",
            format_trace(trace)
        );
    }

    match effects {
        [
            AppUpdateEffect::StartCheck { op_id, .. }
            | AppUpdateEffect::StartDownloadAndVerify { op_id, .. },
        ] => {
            assert_eq!(
                after.active_op_id(),
                Some(*op_id),
                "effect ID mismatch: {}",
                format_trace(trace)
            );
            assert_ne!(
                before.active_op_id(),
                Some(*op_id),
                "reused active ID: {}",
                format_trace(trace)
            );
        }
        _ if after.active_op_id().is_some() => assert_eq!(
            before.active_op_id(),
            after.active_op_id(),
            "unexpected ID change: {}",
            format_trace(trace)
        ),
        _ => {}
    }

    // A3: ManualOnly NEVER enters Downloading/Verifying/ReadyToRestart/Installing and NEVER starts download/apply.
    if matches!(
        event,
        AppUpdateEvent::CheckFoundNewer {
            capability: UpdateCapability::ManualOnly(_),
            ..
        }
    ) && !is_stale_op
        && matches!(before.status, AppUpdateStatus::Checking { .. })
    {
        assert!(
            matches!(after.status, AppUpdateStatus::ManualDownloadRequired { .. }),
            "A3 violated: ManualOnly transitioned to {:?}\nTrace: {}",
            after.status,
            format_trace(trace)
        );
        for fx in effects {
            assert!(
                !matches!(
                    fx,
                    AppUpdateEffect::StartDownloadAndVerify { .. }
                        | AppUpdateEffect::ApplyAndRestart { .. }
                ),
                "A3 violated: ManualOnly emitted forbidden effect {fx:?}\nTrace: {}",
                format_trace(trace)
            );
        }
    }

    // A4: ApplyAndRestart is ONLY emitted from ReadyToRestart on RestartToUpdateRequested.
    if effects
        .iter()
        .any(|e| matches!(e, AppUpdateEffect::ApplyAndRestart { .. }))
    {
        assert!(
            matches!(before.status, AppUpdateStatus::ReadyToRestart { .. })
                && matches!(event, AppUpdateEvent::RestartToUpdateRequested),
            "A4 violated: ApplyAndRestart emitted from {:?} on {ev_name}\nTrace: {}",
            before.status,
            format_trace(trace)
        );
    }

    // A5: Silent failures never clobber staged ReadyToRestart and when no staged update return quietly to Idle without NotifyError.
    let is_failure_event = matches!(
        event,
        AppUpdateEvent::CheckFailed { .. } | AppUpdateEvent::DownloadOrVerifyFailed { .. }
    );
    if is_failure_event && !is_stale_op && !before.active_manual() {
        let valid_before_phase = match event {
            AppUpdateEvent::CheckFailed { .. } => {
                matches!(before.status, AppUpdateStatus::Checking { .. })
            }
            AppUpdateEvent::DownloadOrVerifyFailed { .. } => matches!(
                before.status,
                AppUpdateStatus::Downloading { .. } | AppUpdateStatus::Verifying { .. }
            ),
            _ => false,
        };
        if valid_before_phase {
            assert!(
                !effects
                    .iter()
                    .any(|e| matches!(e, AppUpdateEffect::NotifyError { .. })),
                "A5 violated: silent failure emitted NotifyError: {effects:?}\nTrace: {}",
                format_trace(trace)
            );
            if let Some(staged_ver) = before.staged_ready_version() {
                assert!(
                    matches!(
                        &after.status,
                        AppUpdateStatus::ReadyToRestart { version, .. } if version == staged_ver
                    ),
                    "A5 violated: silent failure clobbered staged ReadyToRestart({staged_ver}) -> {:?}\nTrace: {}",
                    after.status,
                    format_trace(trace)
                );
            } else {
                assert_eq!(
                    after.status,
                    AppUpdateStatus::Idle,
                    "A5 violated: silent failure without staged update went to {:?}\nTrace: {}",
                    after.status,
                    format_trace(trace)
                );
            }
        }
    }

    // A6: Once in Installing, only HandoffFailed can exit Installing.
    if matches!(before.status, AppUpdateStatus::Installing { .. }) {
        if matches!(event, AppUpdateEvent::HandoffFailed { .. }) {
            assert!(
                matches!(
                    after.status,
                    AppUpdateStatus::Failed {
                        stage: AppUpdateFailureStage::Install,
                        ..
                    }
                ),
                "A6 violated: HandoffFailed from Installing went to {:?}\nTrace: {}",
                after.status,
                format_trace(trace)
            );
        } else {
            assert_eq!(
                before.status,
                after.status,
                "A6 violated: Installing hijacked by {ev_name} -> {:?}\nTrace: {}",
                after.status,
                format_trace(trace)
            );
            assert!(
                effects.is_empty(),
                "A6 violated: Installing emitted {effects:?} on {ev_name}\nTrace: {}",
                format_trace(trace)
            );
        }
    }

    // A7: OpenExternalUrl is only emitted from ManualDownloadRequired on OpenManualDownloadRequested with non-empty URL.
    for fx in effects {
        if let AppUpdateEffect::OpenExternalUrl { url } = fx {
            assert!(
                matches!(
                    before.status,
                    AppUpdateStatus::ManualDownloadRequired { .. }
                ) && matches!(event, AppUpdateEvent::OpenManualDownloadRequested)
                    && !url.trim().is_empty(),
                "A7 violated: OpenExternalUrl({url:?}) emitted from {:?} on {ev_name}\nTrace: {}",
                before.status,
                format_trace(trace)
            );
        }
    }

    // A10 (Rollback loop suppression):
    // 1. Silent checks never overwrite a visible Failed(Install) rollback/install error.
    if matches!(
        before.status,
        AppUpdateStatus::Failed {
            stage: AppUpdateFailureStage::Install,
            ..
        }
    ) && matches!(event, AppUpdateEvent::CheckRequested { manual: false })
    {
        assert_eq!(
            state_key(before),
            state_key(after),
            "A10 violated: silent check overwrote Failed(Install) -> {:?}\nTrace: {}",
            after.status,
            format_trace(trace)
        );
        assert!(
            effects.is_empty(),
            "A10 violated: silent check in Failed(Install) emitted {effects:?}\nTrace: {}",
            format_trace(trace)
        );
    }

    // 2. When a rolled-back version is suppressed, a silent Replaceable check discovering the
    //    same or older version never starts downloading it and returns quietly.
    if let AppUpdateEvent::CheckFoundNewer {
        offer,
        capability: UpdateCapability::Replaceable,
        ..
    } = event
        && !is_stale_op
        && matches!(before.status, AppUpdateStatus::Checking { .. })
        && !before.active_manual()
        && let Some(suppressed) = before.suppressed_auto_version()
    {
        let not_newer = offer.version == suppressed
            || matches!(
                (
                    AppVersion::parse_str(&offer.version),
                    AppVersion::parse_str(suppressed),
                ),
                (Some(o), Some(s)) if o <= s
            );
        if not_newer {
            assert!(
                effects.is_empty(),
                "A10 violated: silent check re-downloaded suppressed v{suppressed} (offer v{}): {effects:?}\nTrace: {}",
                offer.version,
                format_trace(trace)
            );
            assert!(
                !matches!(after.status, AppUpdateStatus::Downloading { .. }),
                "A10 violated: silent check entered Downloading for suppressed v{suppressed} -> {:?}\nTrace: {}",
                after.status,
                format_trace(trace)
            );
            if let Some(staged_ver) = before.staged_ready_version() {
                assert!(
                    matches!(
                        &after.status,
                        AppUpdateStatus::ReadyToRestart { version, .. } if version == staged_ver
                    ),
                    "A10 violated: suppressed silent check clobbered staged ReadyToRestart({staged_ver}) -> {:?}\nTrace: {}",
                    after.status,
                    format_trace(trace)
                );
            } else {
                assert_eq!(
                    after.status,
                    AppUpdateStatus::Idle,
                    "A10 violated: suppressed silent check without staged update went to {:?}\nTrace: {}",
                    after.status,
                    format_trace(trace)
                );
            }
        }
    }
}

fn reverse_reachable(
    adj: &BTreeMap<StateKey, Vec<StateKey>>,
    targets: impl IntoIterator<Item = StateKey>,
) -> BTreeSet<StateKey> {
    let mut rev: BTreeMap<StateKey, Vec<StateKey>> = BTreeMap::new();
    for (src, dsts) in adj {
        for dst in dsts {
            rev.entry(dst.clone()).or_default().push(src.clone());
        }
    }
    let mut seen = BTreeSet::new();
    let mut q = VecDeque::new();
    for t in targets {
        if seen.insert(t.clone()) {
            q.push_back(t);
        }
    }
    while let Some(k) = q.pop_front() {
        if let Some(preds) = rev.get(&k) {
            for p in preds {
                if seen.insert(p.clone()) {
                    q.push_back(p.clone());
                }
            }
        }
    }
    seen
}

fn app_update_event_kind(event: &AppUpdateEvent) -> &'static str {
    match event {
        AppUpdateEvent::CheckRequested { .. } => "CheckRequested",
        AppUpdateEvent::CheckFoundUpToDate { .. } => "CheckFoundUpToDate",
        AppUpdateEvent::CheckFoundNewer { .. } => "CheckFoundNewer",
        AppUpdateEvent::CheckFailed { .. } => "CheckFailed",
        AppUpdateEvent::DownloadProgress { .. } => "DownloadProgress",
        AppUpdateEvent::DownloadFinished { .. } => "DownloadFinished",
        AppUpdateEvent::VerifySucceeded { .. } => "VerifySucceeded",
        AppUpdateEvent::DownloadOrVerifyFailed { .. } => "DownloadOrVerifyFailed",
        AppUpdateEvent::RestartToUpdateRequested => "RestartToUpdateRequested",
        AppUpdateEvent::HandoffFailed { .. } => "HandoffFailed",
        AppUpdateEvent::OpenManualDownloadRequested => "OpenManualDownloadRequested",
        AppUpdateEvent::RollbackObserved { .. } => "RollbackObserved",
        AppUpdateEvent::DismissError => "DismissError",
    }
}

const ALL_APP_UPDATE_EVENT_KINDS: &[&str] = &[
    "CheckRequested",
    "CheckFoundUpToDate",
    "CheckFoundNewer",
    "CheckFailed",
    "DownloadProgress",
    "DownloadFinished",
    "VerifySucceeded",
    "DownloadOrVerifyFailed",
    "RestartToUpdateRequested",
    "HandoffFailed",
    "OpenManualDownloadRequested",
    "RollbackObserved",
    "DismissError",
];

fn manual_update_reason_kind(reason: ManualUpdateReason) -> &'static str {
    match reason {
        ManualUpdateReason::AppTranslocation => "AppTranslocation",
        ManualUpdateReason::ReadOnlyDirectory => "ReadOnlyDirectory",
        ManualUpdateReason::DevelopmentBuild => "DevelopmentBuild",
        ManualUpdateReason::UnsupportedPlatform => "UnsupportedPlatform",
        ManualUpdateReason::MissingPublicKey => "MissingPublicKey",
    }
}

const ALL_MANUAL_UPDATE_REASONS: &[&str] = &[
    "AppTranslocation",
    "ReadOnlyDirectory",
    "DevelopmentBuild",
    "UnsupportedPlatform",
    "MissingPublicKey",
];

#[test]
fn exhaustive_bfs_verifies_app_update_machine_invariants_a1_through_a10() {
    let init = AppUpdateMachine::new();
    let sample_events = events_for_state(&init);
    let covered_events: BTreeSet<&'static str> = sample_events
        .iter()
        .map(|(_, ev, _)| app_update_event_kind(ev))
        .collect();
    let expected_events: BTreeSet<&'static str> =
        ALL_APP_UPDATE_EVENT_KINDS.iter().copied().collect();
    assert_eq!(
        covered_events, expected_events,
        "events_for_state() must cover every AppUpdateEvent variant"
    );
    let covered_reasons: BTreeSet<&'static str> = sample_events
        .iter()
        .filter_map(|(_, ev, _)| match ev {
            AppUpdateEvent::CheckFoundNewer {
                capability: UpdateCapability::ManualOnly(reason),
                ..
            } => Some(manual_update_reason_kind(*reason)),
            _ => None,
        })
        .collect();
    let expected_reasons: BTreeSet<&'static str> =
        ALL_MANUAL_UPDATE_REASONS.iter().copied().collect();
    assert_eq!(
        covered_reasons, expected_reasons,
        "events_for_state() must cover every ManualUpdateReason variant"
    );
    let init_key = state_key(&init);

    let mut visited: BTreeMap<StateKey, (AppUpdateMachine, Vec<&'static str>)> = BTreeMap::new();
    let mut adj: BTreeMap<StateKey, Vec<StateKey>> = BTreeMap::new();
    let mut queue = VecDeque::new();

    check_state_invariants(&init, &[]);
    visited.insert(init_key.clone(), (init, Vec::new()));
    queue.push_back(init_key);

    let mut transitions_checked: usize = 0;

    while let Some(cur_key) = queue.pop_front() {
        let (cur_machine, cur_trace) = visited
            .get(&cur_key)
            .cloned()
            .expect("queued key exists in visited");

        let events = events_for_state(&cur_machine);
        let mut next_keys = Vec::with_capacity(events.len());
        for (ev_name, ev, is_stale_op) in events {
            let mut next = cur_machine.clone();
            let effects = next.step(ev.clone());
            transitions_checked += 1;

            let mut next_trace = cur_trace.clone();
            next_trace.push(ev_name);

            check_transition_invariants(
                &cur_machine,
                ev_name,
                &ev,
                is_stale_op,
                &next,
                &effects,
                &next_trace,
            );
            check_state_invariants(&next, &next_trace);

            let nk = state_key(&next);
            next_keys.push(nk.clone());
            if !visited.contains_key(&nk) {
                visited.insert(nk.clone(), (next, next_trace));
                queue.push_back(nk);
            }
        }
        adj.insert(cur_key, next_keys);
    }

    let mut reached_variants = BTreeSet::new();
    for (m, _) in visited.values() {
        let tag = match &m.status {
            AppUpdateStatus::Idle => "Idle",
            AppUpdateStatus::Checking { .. } => "Checking",
            AppUpdateStatus::UpToDate { .. } => "UpToDate",
            AppUpdateStatus::Downloading { .. } => "Downloading",
            AppUpdateStatus::Verifying { .. } => "Verifying",
            AppUpdateStatus::ReadyToRestart { .. } => "ReadyToRestart",
            AppUpdateStatus::ManualDownloadRequired { .. } => "ManualDownloadRequired",
            AppUpdateStatus::Installing { .. } => "Installing",
            AppUpdateStatus::Failed { .. } => "Failed",
        };
        reached_variants.insert(tag);
    }
    assert_eq!(
        reached_variants.len(),
        9,
        "expected all 9 AppUpdateStatus variants to be reachable, got: {reached_variants:?}"
    );

    // A8 (Liveness): From every reachable state, Checking, ReadyToRestart, and ManualDownloadRequired are reachable.
    let can_reach_checking = reverse_reachable(
        &adj,
        visited
            .iter()
            .filter(|(_, (m, _))| matches!(m.status, AppUpdateStatus::Checking { .. }))
            .map(|(k, _)| k.clone()),
    );
    let can_reach_ready = reverse_reachable(
        &adj,
        visited
            .iter()
            .filter(|(_, (m, _))| matches!(m.status, AppUpdateStatus::ReadyToRestart { .. }))
            .map(|(k, _)| k.clone()),
    );
    let can_reach_manual = reverse_reachable(
        &adj,
        visited
            .iter()
            .filter(|(_, (m, _))| {
                matches!(m.status, AppUpdateStatus::ManualDownloadRequired { .. })
            })
            .map(|(k, _)| k.clone()),
    );

    for (k, (m, trace)) in &visited {
        assert!(
            can_reach_checking.contains(k),
            "A8 violated: wedged state {:?} cannot reach Checking\nTrace: {}",
            m.status,
            format_trace(trace)
        );
        assert!(
            can_reach_ready.contains(k),
            "A8 violated: wedged state {:?} cannot reach ReadyToRestart\nTrace: {}",
            m.status,
            format_trace(trace)
        );
        assert!(
            can_reach_manual.contains(k),
            "A8 violated: wedged state {:?} cannot reach ManualDownloadRequired\nTrace: {}",
            m.status,
            format_trace(trace)
        );
    }

    eprintln!(
        "[formal_app_update_machine] Exhaustively verified {} reachable states and {} transitions across invariants A1-A10 (all 9 status variants covered).",
        visited.len(),
        transitions_checked
    );
}
