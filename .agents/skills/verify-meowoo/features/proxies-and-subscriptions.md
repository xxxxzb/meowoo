# Proxies and subscriptions

Proxies and subscriptions guide a first-time user from an empty node list through subscription URL validation, clipboard paste, or local config file import, and let users search, filter by region, and clear no-match filters once populated.

## Sub-features

- `proxies-groups-card-layout` renders the left strategy-group sidebar card (`px-groups-card`) with full gradient surface, 1px border, outer drop shadow in light mode, and inner rounded clipping tightly wrapping all visible `grp-*` rows at both `1280x820` and `960x640` in dark and light themes.
- `proxies-empty-validation` blocks empty or non-`http(s)://` URLs with inline error messages when clicking `pe-add-btn`.
- `proxies-empty-paste` pastes a subscription URL from clipboard via `pe-paste` and clears any prior validation error.
- `proxies-empty-file` opens a native file dialog via `pe-import-file` and dispatches local profile import.
- `proxies-subscription-error-toast` shows a clean wrapped Chinese summary (`toast-summary`) and inline error (`pe-msg`) when remote subscription import or retry fails, keeps raw technical diagnostics hidden until `toast-more` (`详情`) is clicked, supports copying redacted diagnostics via `toast-copy` (`复制详情`), collapses via `toast-collapse` (`收起`), and never leaks URL paths/tokens/credentials.
- `proxies-nomatch-reset` clears active region and search filters via `px-clear-filter` to restore node cards.
- `proxies-group-reorder` drags a `grp-*` row (hint `px-groups-reorder-hint` `拖动排序`) to a new place: the lifted row follows the pointer above its neighbours, they step aside, and the drop saves the order per subscription via `SaveSettings` (`proxy_group_orders`) without selecting the dragged group; a plain tap still selects.

## How to get to it (user POV)

- Open the `代理` (`nav-Proxies` or `Cmd+2`) page with imported nodes to browse strategy groups inside `px-groups-card` (`grp-*`) and switch nodes in the right-hand grid.
- Open the `代理` (`nav-Proxies` or `Cmd+2`) page with no imported nodes to see the onboarding card (`px-empty`).
- Enter a URL in `pe-url-in`, click `pe-paste` (`从剪贴板粘贴`), click `pe-add-btn` (`添加订阅`), or click `pe-import-file` (`导入配置文件`).
- On a populated Proxies page, press `Cmd+F` or click `px-search` to filter nodes; when no nodes match, click `px-clear-filter`.

## Driving it with verify-meowoo

Preconditions:

- `verify-meowoo.sh doctor` reports `READY`.
- Scratch directory `/tmp/meowoo-verify-$RUN_ID` exists.

- **Verify strategy-group card framing across sizes & themes.** Run `.agents/skills/verify-meowoo/scripts/verify-meowoo.sh drive --run-id "$RUN_ID" --feature proxies --scene proxies --label proxies-dark-1280 --size 1280x820 --chrome` and `--label proxies-dark-960 --size 960x640 --chrome`. For light mode, use the built-in `--scene proxies-light` (or tap `tb-theme` from `--scene proxies`) at `1280x820` and `960x640`. Assert `px-groups-card` is present in every `.tree.json`, inspect the `.tree.json` `elements` array to verify `px-groups-card` outer height matches its inner clip container + 2pt border (not collapsed to 18pt) and encloses every `grp-*` row, and visually inspect all four `.png` screenshots.
- **Drag a strategy group into a new place.** Write `/tmp/meowoo-verify-$RUN_ID/drag.json` containing `[{"t": 0.3, "type": "drag", "key": "grp-OpenAI", "dy": 100, "dur": 1.0}, {"t": 0.95, "type": "mark", "name": "mid"}, {"t": 2.4, "type": "mark", "name": "end"}]` and drive `--scene proxies --script "/tmp/meowoo-verify-$RUN_ID/drag.json"` with `--at mark:mid --label drag-mid` and `--at mark:end --label drag-end`. In `drag-mid.png` the lifted `grp-OpenAI` row floats with a shadow over its neighbours; in `drag-end.png` the list reads `兜底`, `国内直连`, `OpenAI`, … and `自动选择` stays selected. `proxies_group_rows_drag_to_reorder_and_persist_per_subscription` covers the saved order.
- **Capture empty-state baseline.** Run `.agents/skills/verify-meowoo/scripts/verify-meowoo.sh drive --run-id "$RUN_ID" --feature proxies --scene proxies-empty --label before-empty --chrome`. Assert `px-empty`, `pe-add-btn`, `pe-paste`, and `pe-import-file` are present and `px-search` is absent.
- **Trigger inline empty validation.** Write `/tmp/meowoo-verify-$RUN_ID/empty-submit.json` containing `[{"t": 0.1, "type": "tap", "key": "pe-add-btn"}, {"t": 0.3, "type": "mark", "name": "end"}]` and run `.agents/skills/verify-meowoo/scripts/verify-meowoo.sh drive --run-id "$RUN_ID" --feature proxies --scene proxies-empty --label after-empty-submit --script "/tmp/meowoo-verify-$RUN_ID/empty-submit.json" --at mark:end`. Confirm the inline error text `先粘贴一个订阅链接` appears in `after-empty-submit.tree.json` and `after-empty-submit.png`.
- **Reset no-match filter.** Write `/tmp/meowoo-verify-$RUN_ID/clear-filter.json` containing `[{"t": 0.1, "type": "tap", "key": "px-clear-filter"}, {"t": 0.3, "type": "mark", "name": "end"}]` and run `.agents/skills/verify-meowoo/scripts/verify-meowoo.sh drive --run-id "$RUN_ID" --feature proxies --scene proxies-nomatch --label after-clear-filter --script "/tmp/meowoo-verify-$RUN_ID/clear-filter.json" --at mark:end`. Assert `px-nodes-empty` is absent in `after-clear-filter.tree.json`.
- **Runtime end-to-end onboarding, card layout & toast proof.** Run `.agents/skills/verify-meowoo/scripts/verify-meowoo.sh live-backend --run-id "$RUN_ID"` and verify `proxies_groups_card_wraps_all_group_rows_across_sizes_themes_and_counts`, `all_seven_pages_cards_hold_bounds_and_stretch_invariants_at_960x640`, `proxies_empty_state_validates_submits_pastes_and_imports_file`, `proxies_nomatch_state_clears_region_and_search_filters`, and `toast_card_hides_raw_diagnostic_until_expanded_copies_and_allows_retry` pass in `transcript.log`.
- **Full-stack unreachable subscription & retry proof (`live-e2e`).** Bind and immediately close an ephemeral loopback port `CLOSED_PORT`, write `/tmp/meowoo-verify-$RUN_ID/sub-fail-retry.json` that taps `nav-Proxies`, pastes `http://127.0.0.1:${CLOSED_PORT}/api/v1/subscribe?token=secret-demo`, taps `pe-add-btn` (mark `first_fail`), taps `pe-add-btn` again to retry (mark `retry_collapsed`), then taps `toast-more` (mark `retry_expanded`). Run `.agents/skills/verify-meowoo/scripts/verify-meowoo.sh live-e2e --run-id "$RUN_ID" --script "/tmp/meowoo-verify-$RUN_ID/sub-fail-retry.json"` at each mark, assert `toast-summary` & `toast-more` present and `toast-detail-box` absent in collapsed marks, assert `toast-detail-box`, `toast-copy`, and `toast-collapse` present in `retry_expanded`, confirm zero raw English in collapsed state and zero sensitive URL query/path leakage in all `.tree.json` and `.png` artifacts.

## Gotchas

- `proxies` demo scene initializes with `ThemePreference::Dark`, so `--theme light` alone does not switch it to light mode; use `--scene proxies-light` or tap `tb-theme` in a script to capture Latte light screenshots.
- In headless `--scene` mode, no live backend bridge is attached, so clicking `pe-add-btn` with a valid URL enters the UI busy state (`sub_importing = true`) without completing a real network fetch; use `live-backend` tests to verify the backend import completion path.
- `Cmd+F` on `proxies-empty` intentionally does nothing because `px-search` is hidden until leaf nodes exist.
