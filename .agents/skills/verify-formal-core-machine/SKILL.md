---
name: verify-formal-core-machine
description: "Formally verify the Meowoo core-supervisor state machine (crates/meowoo-model/src/core_machine.rs) via the exhaustive finite-state BFS model checker in crates/meowoo-model/tests/formal_core_machine.rs. Use whenever changing CoreStatus, CoreEvent, CoreEffect, backoff_secs, crash retry bounds, stop idempotency, or upgrade/rollback transitions."
---

# Formally Verify `CoreMachine`

`crates/meowoo-model/tests/formal_core_machine.rs` runs an exhaustive finite-state BFS model checker directly against `CoreMachine::step` (`crates/meowoo-model/src/core_machine.rs`), enforcing compile-time and runtime coverage of all `CoreEvent`, `CoreStatus`, and `UpgradeStage` variants plus invariants `I1`–`I8` (quiet/idempotent `Stopped`, bounded retries/backoff, pre-swap `ProcessExited` stream disconnect and `Backoff` recovery on `UpgradeAborted`/`UpgradeCanceled`, live pre-swap `UpgradeAborted`/`UpgradeCanceled` preservation, post-swap `UpgradeFailed` rollback, single-spawn discipline, and no wedged state).

## Scope

- **Covered**: Every reachable `CoreMachine` state across `CoreStatus` (user-mode and `under_helper`), `UpgradeStage` (including `Downloading` through `HealthChecking`), retry attempts, and `CoreStatus::Upgrading.previous` (alive vs exited).
- **Not covered**: Real OS process spawning, Tokio scheduling, Unix socket I/O, or filesystem atomicity in `crates/meowoo-core-manager` (covered by `verify-meowoo`'s `live-backend` suite).

## Command

```bash
cargo test -p meowoo-model --test formal_core_machine -- --nocapture
```

## Interpreting failures

- **Real bug**: The assertion prints the violated invariant (`I1`–`I8`) and the shortest `Trace: Event1 -> Event2 -> ...`. Fix `core_machine.rs`; never weaken an invariant.
- **Intentional design change**: Update `crates/meowoo-model/tests/formal_core_machine.rs`, confirm the updated check catches a scratch break, then advance `sync_commit` below (or run `/maintain-formal-verification-skill`).

## Coverage record

- `covered_files`: `crates/meowoo-model/src/core_machine.rs`
- `checker_file`: `crates/meowoo-model/tests/formal_core_machine.rs`
- `sync_commit`: `7a05f2e2fd1da3c1b0416c3c9cc63a4fcec0ace4`
