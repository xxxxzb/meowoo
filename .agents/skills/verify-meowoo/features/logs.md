# Logs

Logs let a user stream core logs, filter by severity (`全部`, `调试`, `信息`, `警告`, `错误`), search lines, pause/resume streaming, and open the log directory in Finder.

## Sub-features

- `logs-level-filter`: severity pills `lv-all`, `lv-dbg`, `lv-inf`, `lv-wrn`, `lv-err`, updating `log-count-summary`.
- `logs-nomatch-reset`: distinguishes truly empty logs (`暂无日志输出`) from filtered no-match (`logs-nomatch`: `log-empty-state` + `log-clear-filter`).
- `logs-search` / `logs-pause` / `logs-open-folder`: `log-search` (`Cmd+F`), `log-pause`, and `log-open-folder`.

## How to get to it (user POV)

- Click `日志` (`nav-Logs`) or press `Cmd+7`.
- Click a severity pill, press `Cmd+F` to focus `log-search`, click `暂停` (`log-pause`), or click `log-open-folder`.

## Driving it with verify-meowoo

Preconditions: `doctor` reports `READY` and `/tmp/meowoo-verify-$RUN_ID` exists (`V=.agents/skills/verify-meowoo/scripts/verify-meowoo.sh`).

- **Baseline & light contrast:** drive `--scene logs` and `--scene logs-light` with `--chrome`. Assert `page-Logs`, `log-table-card`, `lv-all`, `lv-err`, `log-search`, `log-pause`, and `log-1` are present; inspect `logs-light.png` for badge contrast.
- **Filter & pause:** on `--scene logs`, tap `lv-err` (`t=0.1`) and `log-pause` (`t=0.25`) with `mark:end` at `t=0.5`; confirm non-error rows disappear and pause state reflects paused.
- **No-match reset:** drive `--scene logs-nomatch --chrome` (assert `log-empty-state`, `log-clear-filter`, `log-count-summary` present and `log-1` absent), then tap `log-clear-filter` (`t=0.1`, `mark:end` at `t=0.65`) and assert `log-1` returns while `log-empty-state` and `log-clear-filter` disappear.

## Gotchas

- `log-open-folder` triggers a Finder action that is a no-op in pure `--scene` headless mode without a backend bridge.
- Log row keys are indexed (`log-1`..`log-10` in demo data); assert non-matching rows disappear rather than assuming fixed IDs stay stable after filtering.
