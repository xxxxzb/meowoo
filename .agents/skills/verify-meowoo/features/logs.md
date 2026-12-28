# Logs

Logs let a user stream core logs, filter by severity (`全部`, `调试`, `信息`, `警告`, `错误`), search timestamps, modules, and messages, freeze and resume the visible log, and open the log directory in Finder.

## Sub-features

- Verify the minimum severity labels and the visible count with more than 150 matches. Click `log-load-more` and then expand a row, check `log-preview` for sensitive URLs or local paths, and compare the clipboard from `log-copy` with the preview.
- Pause freezes the visible list. Send more rows, resume and verify that the bounded buffer contains the newest entries.

- `logs-level-filter`: severity pills `lv-all`, `lv-dbg`, `lv-inf`, `lv-wrn`, `lv-err`, updating `log-count-summary`.
- `logs-nomatch-reset`: distinguishes truly empty logs (`暂无日志输出`) from filtered no-match (`logs-nomatch`: `log-empty-state` + `log-clear-filter`).
- Filtering matches timestamps, messages and modules. Only ASCII letters fold case. Search for Chinese text and punctuation as literal text, including a two-byte query beside a Chinese character.
- `logs-search` / `logs-pause` / `logs-open-folder`: `log-search` (`Cmd+F`), `log-pause`, and `log-open-folder`.

## How to get to it (user POV)

- Click `日志` (`nav-Logs`) or press `Cmd+7`.
- Click a severity pill, press `Cmd+F` to focus `log-search`, click `暂停` (`log-pause`), or click `log-open-folder`.

## Driving it with verify-meowoo

Preconditions: `doctor` reports `READY` and `/tmp/meowoo-verify-$RUN_ID` exists (`V=.agents/skills/verify-meowoo/scripts/verify-meowoo.sh`).

- **Baseline & light contrast:** drive `--scene logs` and `--scene logs-light` with `--chrome`. Assert `page-Logs`, `log-table-card`, `lv-all`, `lv-err`, `log-search`, `log-pause`, and `log-1` are present; inspect `logs-light.png` for badge contrast.
- **Timestamp search** — In `--scene logs`, focus `log-search` and type `12:27:47`. Check that only `log-6` and `log-7` remain and `log-count-summary` shows `匹配 2 / 10 条`. Tap `lv-err` and verify that only `log-7` remains.
- **Filter & pause:** on `--scene logs`, tap `lv-err` (`t=0.1`) and `log-pause` (`t=0.25`) with `mark:end` at `t=0.5`; confirm non-error rows disappear and pause state reflects paused.
- Tap `log-search-clear` to clear only the search. Type another query immediately and check that the severity and pause state are unchanged.
- Run `cargo test -p meowoo-ui --lib log_copy_omits`. Expand lines containing a quoted credential field, an email login, or a password with spaces. The copy preview and clipboard should hide the sensitive suffix and preserve the preceding diagnostic message. Ordinary timestamps and host ports remain visible.
- **No-match reset:** drive `--scene logs-nomatch --chrome` (assert `log-empty-state`, `log-clear-filter`, `log-count-summary` present and `log-1` absent), then tap `log-clear-filter` (`t=0.1`, `mark:end` at `t=0.65`) and assert `log-1` returns while `log-empty-state` and `log-clear-filter` disappear.

## Gotchas

- `log-open-folder` triggers a Finder action that is a no-op in pure `--scene` headless mode without a backend bridge.
- Log row keys are indexed (`log-1`..`log-10` in demo data); assert non-matching rows disappear rather than assuming fixed IDs stay stable after filtering.
