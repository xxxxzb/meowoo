# Meowoo — Agent Rules

Read a failing check's message; do not work around it.

## Workflow

- Run `./scripts/ci.sh` before pushing.
- One checkout per concurrent agent: give each PR owner its own `git worktree` off `origin/main` (e.g. `../meowoo-wt/<branch>`) and remove it after merge.
- Never push or report on a dirty working tree.
- `main` is protected: every change, including docs, lands via PR, squash-merged (`gh pr merge <pr> --squash`; `--auto` only after verification covers the current head).

## Verification

- UI, user flows, layout, tray, IPC, or live core changes: follow `.agents/skills/verify-meowoo/SKILL.md` and visually inspect every generated `.png` before reporting pass.
- A PR verified only manually gets `FAIL`; update `.agents/skills/verify-meowoo/features/` when user-visible behavior changes.

## Merge authority

Green CI never authorizes a merge. Also required: a skeptical diff audit (`/interrogate`) and `PASS`/`PASS+NOTES` from an agent that did not write the code, using `verify-meowoo`. Only merge PRs explicitly in the operator's current queue; never auto-merge fork PRs (stop at merge-ready for human approval). When an agent repeats a mistake, encode the fix as a lint, test, or guard, not a prompt reminder.
