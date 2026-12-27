# Meowoo — Agent Rules

Read a failing check's message; do not work around it.

## Rules & Enforcement

| Rule | Enforced by |
| --- | --- |
| Dual-binary crate boundaries (only `meowoo-ui` depends on `rune`; `meowoo`/`meowoo-ipc`/`meowoo-tray` have zero transitive `rune` or UI deps; `meowoo-model` depends only on `serde`; zero `meow-rs` crate deps) | `crates/meowoo/tests/architecture_dag.rs`, `verify-meowoo.sh resident-audit` (`otool -L`) |
| No `unsafe`, `dbg!`, `todo!`, `await_holding_lock`, `unwrap`/`expect` in prod, `redundant_clone`, `manual_let_else`, or `uninlined_format_args` | `Cargo.toml` `[workspace.lints]` (`forbid`/`deny`) + `clippy.toml` + `scripts/ci.sh` |
| Public-repo hygiene (no local home/temp absolute paths, tokens, or `verify-proof` artifacts across tracked `.rs`/`.toml`/`.md`/`.sh`/`.py`/`.swift`/config files; valid skill links/headings and no stale palette/key names) | `crates/meowoo/tests/repo_hygiene.rs` |
| Every `UiCommand` and `BackendEvent` variant has one primary IPC roundtrip sample | `roundtrip_variants!` generates an exhaustive match and denies duplicate patterns in `crates/meowoo-ipc/tests/protocol_regression.rs` |
| Every control-API wire struct in `api.rs` tolerates JSON `null` on non-`Option` fields | `crates/meowoo-model/src/api.rs` (`all_wire_structs_require_null_tolerant_deserializers`) |
| Every `Page` variant has CLI slug, dark/light scenes, 960×640 card bounds coverage, `doctor`, and `chrome-audit` from one source of truth; skill `--scene` refs exist | `Page::ALL` / `Page::scene_name()` (`crates/meowoo-model/src/types.rs`), `meowoo-window --list-page-scenes`, `crates/meowoo-ui/src/page_regression_tests/{scenes,layout}.rs` (`every_page_has_dark_and_light_scenes`, `all_pages_cards_hold_bounds_and_stretch_invariants_at_960x640`, `verify_meowoo_skill_scenes_exist_in_scenes_table`) |
| Headless runs and tests cannot bypass `SystemProxyPolicy` to touch host macOS system proxy | `MacSystemProxy` is crate-private; `PolicySystemProxy` opaque type + `compile_fail` doctests (`crates/meowoo-platform/src/sysproxy.rs`) |
| `ToastNotice::new` redacts embedded URLs and error toasts route backend errors through `error_format.rs` | `ToastNotice::new` (`crates/meowoo-model/src/app_state.rs`), `crates/meowoo/tests/code_guards.rs` (`no_raw_error_toast_bypassing_error_format`) |
| Pasted subscription names and suggested node aliases share credential detection | `credential_field` in `meowoo-model/src/settings.rs`, `single_node_name_and_manual_names_reject_the_same_credentials` in `meowoo-core-manager/src/config_gen.rs` |
| Provider usage and its billing cycle come from the same committed header snapshot | `TrafficAccountingRuntime::anchor_synced_usage`, `TrafficLedger::reconcile_provider_anchor`, `provider_snapshot_*` and `subscription_import` tests |
| Each scope owns one `SubscriptionState`. Deletion and orphan pruning preserve other scopes, including bootstrap. Settings still use the six legacy maps on disk and over IPC | `AppSettings::subscription_states`, scope cleanup tests in `crates/meowoo-model/src/settings.rs`, and the legacy JSON contract in `crates/meowoo-ipc/tests/protocol_regression.rs` |
| UI inputs use themed caret/selection and never fade `accent_ink` below WCAG 2.1 AA | `crates/meowoo-ui/src/page_regression_tests/source_guards.rs` (`no_bare_text_input_without_themed_caret_in_ui_crate`, `no_translucent_accent_ink_breaking_wcag_aa_in_ui_crate`) |
| State machine formal checkers stay in sync with `CoreMachine` / `AppUpdateMachine` | `crates/meowoo-model/tests/formal_core_machine.rs`, `crates/meowoo-model/tests/formal_app_update_machine.rs` |
| Every tracked `*.sh` script and `.githooks/*` hook parses cleanly | `scripts/check-shell-syntax.sh` (local `scripts/ci.sh` & `.github/workflows/ci.yml`) |
| Changed production source has permanent regression tests (`meowoo-ui/src/` → `page_regression_tests.rs` / `page_regression_tests/` / `meowoo-ui/tests/` / inline UI `#[test]`; `core_machine.rs` / `app_update_machine.rs` → formal test or inline `#[test]`) | `scripts/check-regression-ratchet.sh` (local `scripts/ci.sh` & `.github/workflows/ci.yml`) |
| Never push or report CI status on a dirty working tree | `.githooks/pre-push`, `scripts/ci.sh --push --report` |
| Same-repository code PRs need the latest owner-reported `local-ci` for the head commit and integration tree. Fork checks run on a disposable hosted Mac | `.github/workflows/ci.yml`, `scripts/check-local-ci.sh`, `scripts/test-pipeline.sh` |
| Local CI and packaging isolate Cargo outputs and intermediates per checkout | `scripts/cargo-worktree.sh`, `scripts/test-cargo-worktrees.sh` |
| Only publish verified assets from the current main commit and the same draft. Resume interrupted uploads without replacing completed assets. Keep the update signing private key on GitHub | `scripts/release-macos.sh`, `scripts/release-assets.sh`, `scripts/test-pipeline.sh`, `.github/workflows/release.yml` |
| `main` is protected: every change lands via squash-merged PR | GitHub branch protection ruleset on `main` |
| One `git worktree` off `origin/main` per concurrent agent; remove after merge | Process / judgment |
| UI, user flows, layout, tray, IPC, or live core verification (`.agents/skills/verify-meowoo/SKILL.md`), visual inspection of every generated `.png`, feature-doc updates, skeptical diff audit (`/interrogate`), independent `PASS`/`PASS+NOTES`, and never auto-merging fork PRs | Process / judgment |

## Workflow

- Run `./scripts/ci.sh` before pushing. On the trusted owner Mac use `./scripts/ci.sh --push --report` for a committed PR branch. See [the release guide](CONTRIBUTING.md) before publishing.
- Never execute untrusted fork code on the maintainer Mac. A bare tag push does not publish a release.
- One checkout per concurrent agent: give each PR owner its own `git worktree` off `origin/main` (e.g. `../meowoo-wt/<branch>`) and remove it after merge.
- Land via squash-merged PR (`gh pr merge <pr> --squash`; `--auto` only after verification covers the current head). Only merge PRs explicitly in the operator's current queue.
- A PR verified only manually gets `FAIL`; update `.agents/skills/verify-meowoo/features/` when user-visible behavior changes.
- When an agent repeats a mistake, fix it at the highest level (architecture → types → lint/CI check → test) and update the table above; drop a row once its mistake becomes impossible.
