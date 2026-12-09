# Meowoo — Agent Rules

Structure is enforced by code, not prose: crate boundaries by `crates/meowoo/tests/architecture_dag.rs`, lints by `Cargo.toml`, public-repo hygiene (no local paths, tokens, verification artifacts) by `crates/meowoo/tests/repo_hygiene.rs`, the regression ratchet (changed production source needs a test) by `scripts/check-regression-ratchet.sh` in CI. Read a failing check's message; do not work around it.

## Workflow

- Run `./scripts/ci.sh` before pushing a PR head.
- One checkout per concurrent agent: give each PR owner its own `git worktree` off `origin/main` (e.g. `../meowoo-wt/<branch>`) and remove it after merge.
- Never push or report on a dirty working tree.
- `main` is protected: every change, including docs, lands via PR, squash-merged (`gh pr merge <pr> --squash`; `--auto` only after verification covers the current head).

## Verification

- UI, user flows, layout, live core: follow `.agents/skills/verify-meowoo/SKILL.md`; visually inspect every generated `.png` before reporting pass. Changes touching `meowoo`, `meowoo-window`, `meowoo-ipc`, `meowoo-tray`, `meowoo-core-manager`, `meowoo-core-client`, or `meowoo-helper` also need `resident-audit`, `live-e2e`, and `live-backend`.
- `crates/meowoo-model/src/core_machine.rs`: follow `.agents/skills/verify-formal-core-machine/SKILL.md`.
- Regression tests must live in the repo: UI changes in `crates/meowoo-ui/src/page_regression_tests.rs` plus `.agents/skills/verify-meowoo/features/`; state machine changes in `crates/meowoo-model/tests/formal_core_machine.rs`. A PR verified only manually gets `FAIL`.

## Merge authority

Green CI never authorizes a merge. Also required: a skeptical diff audit (`/interrogate`) and `PASS`/`PASS+NOTES` from an agent that did not write the code, using `verify-meowoo`. Only merge PRs explicitly in the operator's current queue; never auto-merge fork PRs (stop at merge-ready for human approval). When an agent repeats a mistake, encode the fix as a lint, test, or guard, not a prompt reminder.
