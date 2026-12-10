---
name: verify-formal-core-machine
description: "Formally verify the Meowoo core-supervisor state machine (crates/meowoo-model/src/core_machine.rs) using an exhaustive finite-state BFS model checker executed directly against the real Rust CoreMachine::step implementation. Use whenever changing CoreStatus, CoreEvent, CoreEffect, backoff_secs, crash retry bounds, stop idempotency, or upgrade/rollback transitions."
---

# Formally Verify `CoreMachine`

`CoreMachine` (`crates/meowoo-model/src/core_machine.rs`) is the pure finite-state supervisor controlling `meow` core startup, crash backoff, stop/quit, atomic upgrades, and rollback. A bug here causes infinite restart loops, orphaned proxy processes, dropped live traffic during aborted upgrades, or a permanently wedged UI.

## Tool choice and why

We run an **exhaustive finite-state BFS model checker directly in Rust** (`crates/meowoo-model/tests/formal_core_machine.rs`) against the real `CoreMachine::step` code instead of an external hand-translated TLA+ file:
- Zero external binary setup required (runs in every local/CI environment via `cargo test` in < 10 ms).
- True to the real compiled Rust code — no drift between a separate specification and the implementation.
- Explores **every reachable state** (61 states, 1403 transitions — clearing `pre_upgrade_running` on `StopRequested` eliminated unreachable ghost states, while expanding `Running` / `UpgradeSucceeded` / `RollbackSucceeded` / `SupervisionTransferred` across both user-mode and `under_helper: true` supervision, plus the five non-initial `UpgradeStage` values as canonical events) under canonical payloads and prints the **shortest concrete event trace** on any violation.

## Verified properties (plain words)

- **I1 (Stopped is quiet)**: Once stopped, no stray event (crash, backoff timer, upgrade callback, supervision transfer) can restart or schedule a core — only an explicit `StartRequested` can.
- **I2 (Stop always stops, idempotently)**: From any reachable state, `StopRequested` moves immediately to `Stopped`, clears any saved `pre_upgrade_running`, emits `[DisconnectStreams, StopCore]` if not already stopped, and emits nothing if already stopped.
- **I3 (Bounded retries and backoff)**: `Starting.attempt` stays in `1..=5`, `Backoff.attempt` stays in `1..5`, and `wait_secs` always equals `backoff_secs(attempt)` capped at `30s`.
- **I4 (No infinite crash loop)**: From any `Starting` or `Backoff` state, repeated failures + `BackoffElapsed` always terminate in `GaveUp` within bounded steps.
- **I5 (Pre-swap upgrade abort & helper transfer preserve live core)**: `UpgradeAborted` restores `Running` with the exact prior version and `under_helper` ownership and never disconnects streams or restarts the core; `SupervisionTransferred` updates `Running` ownership cleanly emitting only `ConnectStreams`.
- **I6 (Post-swap upgrade failure rolls back)**: `UpgradeFailed` transitions to `RollingBack(from_version)` and emits `DisconnectStreams` + `SpawnPreviousCore`.
- **I7 (Single-spawn discipline)**: No single transition ever emits multiple spawn/upgrade effects or emits `StopCore` together with a spawn/upgrade effect.
- **I8 (No wedged state)**: From every reachable state, `Running` is reachable through a valid event sequence (no permanent deadlock).

## Scope and what is NOT covered

- **Covered**: All reachable combinations of `CoreStatus` (including `under_helper: bool`), `UpgradeStage`, `attempt`, and `pre_upgrade_running` under the 20 canonical `CoreEvent` shapes (including `SupervisionTransferred`) in `CoreMachine::step`.
- **Not covered**: Real OS process spawning, Tokio task scheduling, Unix socket I/O, or file-system atomicity inside `crates/meowoo-core-manager` (those are covered by `verify-meowoo`'s `live-backend` suite).

## When to run

Run this check whenever any commit touches:
- `crates/meowoo-model/src/core_machine.rs` (`CoreStatus`, `CoreEvent`, `CoreEffect`, `UpgradeStage`, `backoff_secs`, `CoreMachine::step`)

## Command

```bash
cargo test -p meowoo-model --test formal_core_machine -- --nocapture
```

## Interpreting failures

- **Real bug**: The assertion prints the violated invariant (`I1`–`I8`) and the exact shortest `Trace: Event1 -> Event2 -> ...`. Reproduce in `core_machine.rs` and fix the state machine, never weaken the invariant.
- **Intentional design change**: If a PR deliberately adds a new `CoreStatus` variant, `CoreEvent`, or changes a documented invariant, update `crates/meowoo-model/tests/formal_core_machine.rs` to include the new canonical event(s) and updated invariant, confirm it catches a scratch break, then advance `sync_commit` below. Use `/maintain-formal-verification-skill` after merging changes that drifted from `sync_commit`.

## Coverage record

- `covered_files`: `crates/meowoo-model/src/core_machine.rs`
- `covered_symbols`: `CoreMachine::step`, `CoreStatus`, `CoreEvent`, `CoreEffect`, `UpgradeStage`, `backoff_secs`, `MAX_CONSECUTIVE_FAILURES`, `MAX_BACKOFF_SECS`
- `checker_file`: `crates/meowoo-model/tests/formal_core_machine.rs`
- `sync_commit`: `b0bc99579b44d5ac6097f0c08eea17fa12672025`
