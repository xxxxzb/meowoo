# Meowoo — Agent & Auto-Merge Operating Rules

This repository is set up for poteto-style autonomous PR development and verified merging (`/poteto-mode`, `Shipping`, `Autopilot-full`). Every agent working in this repo must follow these structural gates.

## 1. Architecture & Code Gates

- Dual-binary native macOS architecture inside `Meowoo.app/Contents/MacOS/` (enforced by `crates/meowoo/tests/architecture_dag.rs` across all 11 workspace crates):
  - `meowoo` (`crates/meowoo`): lightweight resident `Accessory` daemon hosting `meow` core supervision, pure native `NSMenu` tray (`meowoo-tray`), `flock` single-instance lock, and `0600` + same-UID `getpeereid` `ui.sock` IPC (`meowoo-ipc`) with **zero** transitive `rune` / `meowoo-ui` / `Metal` / `QuartzCore` dependencies.
  - `meowoo-window` (`crates/meowoo-window` + `crates/meowoo-ui`): on-demand GPU-rendered Rune UI binary connecting over `ui.sock` and exiting cleanly on window close so 100% of GPU/Rune memory is reclaimed; **zero** transitive `meowoo-tray` / `tokio` / backend dependencies.
- `rune` is ONLY allowed in `crates/meowoo-ui` (enforced by `crates/meowoo/tests/architecture_dag.rs`).
- `meowoo-model` stays pure (no network, IO, async, or UI deps).
- `meowoo-ipc` stays pure (protocol + std client; zero `rune`, `tokio`, `meowoo-ui`, or `meowoo-tray` deps).
- Workspace lints in `Cargo.toml` are strict (`unsafe_code = "forbid"`, `await_holding_lock = "deny"`, `dbg_macro = "deny"`).
- Run `./scripts/ci.sh` before pushing any PR head (`cargo fmt --check`, `cargo check --workspace --all-targets`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, `resident-audit`, 8-page `960x640` `chrome-audit`, and dual-binary `live-e2e`).
- GitHub Actions runs `.github/workflows/ci.yml` (`macOS CI`) automatically on GitHub-hosted `macos-15` runners (never run untrusted PRs on a local self-hosted runner).

## 2. Parallel Worktree Isolation (Required for Multi-PR / Autopilot)

- Never run two PR owners or concurrent agents inside the same checkout directory.
- Give each PR owner its own `git worktree` branched cleanly off `origin/main` (for example under `../meowoo-wt/<branch>`), and clean it up after merge (`git worktree remove`).
- Share `CARGO_TARGET_DIR` (or a dedicated worktree cache dir) when appropriate, or let each worktree keep its own target dir if running concurrent builds.

## 3. Mandatory Verification Skills

- **UI / user flows / visual layout / live core**: follow `.agents/skills/verify-meowoo/SKILL.md` and its full feature map under `features/` (covering all 8 pages, native menubar & headless preview, resident lightweight baseline, and live backend).
  - Drive `target/debug/meowoo-window` with Rune's headless AI tooling (`--scene`, `--script`, `--tree`, `--snap`, `--crop`, `--chrome`, `--trace`, `--strip`, `--video`, `--first-pixels`) via `.agents/skills/verify-meowoo/scripts/verify-meowoo.sh`.
  - Visually inspect every generated `.png` / `.strip.png` artifact before reporting pass.
  - Run `resident-audit` (zero `Metal`/`QuartzCore` linkage on `meowoo`, `0600` `ui.sock`, zero lingering `meowoo-window` after close, settled `meowoo` `footprint` ≤ 20 MB), `live-e2e` (dual-binary `meowoo` + `meowoo-window` over `ui.sock` + real `meow` core in an isolated `MEOWOO_DATA_DIR`), and `live-backend` for any change touching `meowoo`, `meowoo-window`, `meowoo-ipc`, `meowoo-tray`, `meowoo-core-manager`, `meowoo-core-client`, or `meowoo-helper`.
  - Keep the skill and feature map in sync regularly with `/maintain-verification-skill`.
- **Core state machine (`crates/meowoo-model/src/core_machine.rs`)**: follow `.agents/skills/verify-formal-core-machine/SKILL.md` and run `cargo test -p meowoo-model --test formal_core_machine -- --nocapture`. Keep in sync with `/maintain-formal-verification-skill`.

## 4. Regression Ratchet & PR Auto-Merge Discipline

- **No permanent regression test, no merge (Ratchet Rule).** Every feature PR or bug-fix PR MUST add or update automated regression coverage that stays in the repo permanently:
  - UI behavior or page changes: add/update a headless Rune `Runtime` behavior test in `crates/meowoo-ui/src/page_regression_tests.rs` (or `lib.rs`) AND update `.agents/skills/verify-meowoo/features/`.
  - Backend / core / helper / platform changes: add/update a Rust unit or integration test under `cargo test --workspace`.
  - State machine changes (`core_machine.rs`): update `crates/meowoo-model/tests/formal_core_machine.rs` and `sync_commit`.
  - A PR that only verified its new behavior manually or with a throwaway script without locking it into `cargo test` MUST receive `FAIL` from reviewers/verifiers so future features cannot silently break it.
- **Green CI alone never authorizes a merge.** Every PR must pass:
  1. `CI Gate` (`gh pr checks` green on the exact head SHA — runs `macOS CI` on code/build changes for `fmt`, `check`, `clippy`, dual-binary build, and all workspace tests including formal state-machine verification, `architecture_dag`, `ipc_runtime`, & 8-page UI regression tests, and fast-skips `macOS CI` on doc-only changes) plus local `./scripts/ci.sh` (`resident-audit`, 8-page `960x640` Rune `chrome-audit`, and dual-binary `live-e2e` smoke).
  2. Skeptical diff audit (`/interrogate` in addition to `Autopilot-full`'s built-in swarm diff audit).
  3. Independent user-path verification by an **agent that did not write the code** using `verify-meowoo` (and `verify-formal-core-machine` when `core_machine.rs` changed), posting `PASS` or `PASS+NOTES`.
- Keep PRs small, independent off `main`, and squash-merged (`gh pr merge <pr> --squash`, or `--auto` only after verification covers the current head). `main` is enforced server-side by the `Protect main` Ruleset (`CI Gate` required, no admin bypass), so every change — including doc-only updates — must land via PR.
- Never push or report on a dirty working tree.
- When an agent repeats a mistake, encode the fix structurally (lint, test, architecture guard, or skill update) via `/correct` or `/reflect` instead of adding ad-hoc prompt reminders.

## 5. Public Repository Hygiene & External PR Boundaries

- This repository is **public**. Never commit local absolute paths (`/Users/...`, `/private/var/...`), tokens/credentials, real subscription URLs, private machine names, or temporary verification screenshots/logs (`target/verify-proof/`).
- Agents may only auto-merge or land PRs explicitly granted in the operator's current queue. Never auto-merge external contributor PRs from forks; stop external PRs at review/merge-ready for human approval.
