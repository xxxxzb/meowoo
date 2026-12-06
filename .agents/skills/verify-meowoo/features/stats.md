# Stats

Stats (`Page::Stats`, sidebar `统计`) provides two tabs — 「分流」 (local 90-day split-routing analytics with no export button, 4 KPIs including blocked count and ratio of new connections, Rune vector proxy/direct stacked bar chart, proxy/direct/unclassified donut ring, and App/Domain/Rule/Node rankings) and 「订阅用量」 (ProviderData / LocalEstimate / Unconfigured three-state tracking, cumulative curve + dashed cycle extrapolation + quota cap line, node-multiplier estimation breakdown, one-click calibration, in-app Toast + card highlight alerts deduplicated once per threshold per billing cycle, and the usage estimation config modal).

## Sub-features

- `stats-split-overview` renders `page-Stats` with tab switcher (`stats-tab-split`, `stats-tab-usage`), explicit 90-day local retention badge (`stats-retention-note`), 4 time windows (`stats-range-today`, `stats-range-7d`, `stats-range-30d`, `stats-range-90d`), zero export actions, 4 KPIs (`stats-kpi-total`, `stats-kpi-proxy`, `stats-kpi-direct`, `stats-kpi-blocked` showing blocked count and percentage of new connections), Rune native vector stacked bar chart (`stats-split-bar-chart`), and donut ring (`stats-split-donut-chart` with `stats-donut-proxy`, `stats-donut-direct`, and `stats-donut-unclassified`).
- `stats-split-ranking-and-empty` switches traffic rankings across `应用` (`stats-rank-app`), `域名` (`stats-rank-domain`), `规则` (`stats-rank-rule`), and `节点` (`stats-rank-node`) inside `stats-split-rank-card` (`stats-rank-row-*`), and renders a clean empty state (`stats-split-empty` in `stats-empty`) when no split records exist.
- `stats-usage-three-states` distinguishes `机场数据` (`stats-usage-provider`, `stats-usage-provider-light`), `本地估算` (`stats-usage-estimate`, `stats-usage-estimate-light` with 80%/90%/100% card highlight border and `stats-usage-alert-badge`), `同步失败 · 本地估算` degraded fallback (`stats-usage-degraded`, `stats-usage-degraded-light` and `overview-usage-degraded`, `overview-usage-degraded-light` showing preserved baseline + post-anchor weighted proxy delta, `stats-sync-err`, manual GB input `stats-calibrate-in`, and `stats-resync-btn`), and `未设置` (`stats-usage-unset` with `stats-usage-unset-card` and `stats-unset-config-btn`), rendering `stats-usage-projection-chart` (cumulative curve + dashed extrapolation + quota cap line) and `stats-usage-breakdown-card` (node multiplier parsing + reserved per-node override slot).
- `stats-usage-calibration-and-alerts` uses the unified "last provider snapshot baseline + post-anchor weighted proxy delta" model (never double-counting historical traffic or direct traffic): clicking `一键校准` in `ProviderData` dispatches a real remote `UiCommand::SyncSubscriptionUsage` probe (never faking local success); sync failure preserves the last known baseline & quota, degrades to `LocalEstimate` with `stats-calibrate-in` + `stats-resync-btn`, and persists across restarts; manual calibration validates GB input (`stats-calibrate-in`, `stats-calibrate-btn`, `stats-calibrate-err`), persists via `SaveSettings` + `CalibrateSubscriptionUsage`, and emits at most one in-app Toast per threshold per billing cycle.
- `stats-usage-config-modal` opens `stats-usage-modal` via `stats-usage-settings-btn` or `stats-unset-config-btn` (or `stats-usage-modal` scene), clears macOS traffic lights (`y >= 46`), validates quota (`stats-modal-quota-in` + presets `stats-quota-preset-*`) and reset day (`stats-modal-reset-in`), toggles auto-multiplier parsing (`stats-modal-auto-mult`) and alert thresholds (`stats-modal-alerts`, `stats-thresh-80`/`90`/`100`), saves (`stats-modal-save`), clears (`stats-modal-clear`), and dismisses on `Escape` or outside scrim click (`stats-modal-scrim`).
- `stats-motion-and-idle` passes `--trace` idle zero-redraw verification (`at-rest frames` drawing none) across tab/range/rank/modal interactions.

## How to get to it (user POV)

- Click `统计` (`nav-Stats`) in the left sidebar or press `Cmd+4`.
- Switch between `分流` (`stats-tab-split`) and `订阅用量` (`stats-tab-usage`).
- On `分流`, pick `今天` / `7 天` / `30 天` / `90 天` and switch ranking dimensions `应用` / `域名` / `规则` / `节点`.
- On `订阅用量`, switch subscriptions (`stats-sub-*`), enter actual GB in `stats-calibrate-in` and click `一键校准` (`stats-calibrate-btn`), or click `预估设置` (`stats-usage-settings-btn`) / `配置用量预估` (`stats-unset-config-btn`) to edit quota, reset day, auto-multiplier switch, and alert thresholds.

## Driving it with verify-meowoo

Preconditions:

- `verify-meowoo.sh doctor` reports `READY`.
- Scratch directory `/tmp/meowoo-verify-$RUN_ID` exists.

- **Capture Split tab across Dark/Light and 1280x820/960x640 (plus empty state).** Run `.agents/skills/verify-meowoo/scripts/verify-meowoo.sh drive --run-id "$RUN_ID" --feature stats --scene stats --label split-dark-1280 --chrome` and repeat for `--scene stats-light`, `--size 960x640`, and `--scene stats-empty`. Assert `page-Stats`, `stats-retention-note`, `stats-kpi-total`, `stats-kpi-proxy`, `stats-kpi-direct`, `stats-kpi-blocked`, `stats-split-bar-chart`, `stats-split-donut-chart`, `stats-donut-unclassified`, and `stats-split-rank-card` are present on `split-dark-1280.tree.json`, and `stats-split-empty` is present on `stats-empty.tree.json`.
- **Switch Split time windows and ranking dimensions.** Write `/tmp/meowoo-verify-$RUN_ID/stats-split-switch.json` containing `[{"t": 0.1, "type": "tap", "key": "stats-range-30d"}, {"t": 0.35, "type": "tap", "key": "stats-rank-node"}, {"t": 0.6, "type": "mark", "name": "end"}]` and drive from `--scene stats` with `--at mark:end --chrome`.
- **Capture Usage three states (ProviderData / LocalEstimate / Sync-Failed Degraded / Unconfigured) across Dark/Light and 1280x820/960x640.** Drive `--scene stats-usage-provider`, `--scene stats-usage-provider-light`, `--scene stats-usage-estimate`, `--scene stats-usage-estimate-light`, `--scene stats-usage-degraded`, `--scene stats-usage-degraded-light`, `--scene overview-usage-degraded`, `--scene overview-usage-degraded-light`, `--scene stats-usage-unset`, and `--scene stats-usage-modal` at both `1280x820` and `960x640` with `--chrome`. Verify zero traffic-light overlap warnings in every `.log` file and inspect all PNGs via `read_file` to confirm zero truncation or overlap.
- **Drive Usage modal save and inline calibration + alert toast.**
  - Write `/tmp/meowoo-verify-$RUN_ID/stats-modal-flow.json` tapping `stats-usage-settings-btn`, `stats-quota-preset-500`, `stats-modal-auto-mult`, and `stats-modal-save` (with `mark:end`) and drive from `--scene stats-usage-estimate`.
  - Write `/tmp/meowoo-verify-$RUN_ID/stats-calibrate-flow.json` tapping `stats-calibrate-in`, pasting `184`, and tapping `stats-calibrate-btn` (with `mark:end`) from `--scene stats-usage-estimate`; assert `toast-card` appears with the 90% threshold alert and `stats-usage-alert-badge` updates cleanly.
- **Verify `--trace` idle zero-redraw.** Write `/tmp/meowoo-verify-$RUN_ID/stats-trace.json` switching `stats-tab-usage`, opening/closing `stats-usage-modal` via `Escape`, and waiting cleanly at rest, then run `.agents/skills/verify-meowoo/scripts/verify-meowoo.sh motion-audit --run-id "$RUN_ID" --feature stats --scene stats --script "/tmp/meowoo-verify-$RUN_ID/stats-trace.json" --frames 150`. Confirm `at-rest frames` reports zero draws.

## Gotchas

- `stats-usage-modal` scrims intentionally leave top-left `84x46pt` clear of macOS traffic lights; always verify `--chrome` logs report zero overlaps at both `1280x820` and `960x640`.
- When driving calibration or modal save in `--trace` / `motion-audit`, a non-error Toast schedules the auto-dismiss poll timer (`4.5s`) while visible; test idle zero-redraw either after closing the toast (`toast-close`) or on non-toast transitions (tab/range/rank/modal open + Escape close).
