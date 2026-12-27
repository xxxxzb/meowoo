# Connections and drawer

Connections and drawer let a user inspect active proxy/direct connections, filter or search them, open the slide-over detail drawer by clicking a row, and dismiss it with `Escape`.

## Sub-features

- Search until one of seven rows matches, click `cx-close-matched` and check the six unrelated IDs survive. No matching action should be offered for an empty result. `cx-close-all` shows the hidden count. Check Escape and `cx-cancel`, then `cx-confirm` with a new connection created after the prompt appeared.
- Editing or clearing the search, switching filter pills, clearing filters or loading more rows cancels a pending “全部断开” confirmation. A fresh prompt counts hidden connections under the new filters.
- With over 120 connections, load more rows and verify the total confirmation includes unshown rows. Confirm a sniffed host can seed a rule. A fake IP without a domain must not be copied or inserted.
- In `conn-drawer`, use `drawer-locate-rule`, `drawer-dns`, `drawer-logs`, and `drawer-add-rule`. Verify the prefilled search or rule and that returning preserves the connection filter.

- `conn-list-filters`: filter pills `cx-all`, `cx-proxy`, `cx-direct` and search `cx-search`, updating `cx-active-count` and `cx-filtered-count` inside `conn-table-card` / `conn-table-header`.
- `conn-empty-and-nomatch-reset`: distinguishes truly empty (`connections-empty`: `暂无活跃连接`, `cx-clear-filter` absent) from filtered no-match (`connections-nomatch`: filter summary + `cx-clear-filter` one-click reset).
- `conn-drawer-open` / `conn-drawer-escape`: clicking a row (`conn-c2`) cancels any pending close-all confirmation and opens the inspector drawer. One press of `Escape` dismisses it.
- `conn-card-clip`: keeps `conn-table-header` and first/last rows cleanly clipped inside `conn-table-card`'s 1px rounded border across dark and light themes at `960x640` and `1280x820`.

## How to get to it (user POV)

- Open `连接` (`nav-Connections` or `Cmd+3`).
- Click `全部` / `经代理` / `直连`, press `Cmd+F` to focus `cx-search`, or click `清除筛选` (`cx-clear-filter`).
- Click a connection row (`conn-c2`) to open the drawer; press `Escape` to close it.

## Driving it with verify-meowoo

Preconditions: `doctor` reports `READY` and `/tmp/meowoo-verify-$RUN_ID` exists (`V=.agents/skills/verify-meowoo/scripts/verify-meowoo.sh`).

- **Baseline & card framing:** drive `--scene connections` and `--scene connections-light` at `1280x820` and `960x640` with `--chrome` (plus `--crop conn-table-card`). Assert `page-Connections`, `cx-active-count`, `cx-search`, `conn-table-card`, `conn-table-header`, and `conn-c2` are present.
- **Change filters during close-all confirmation**
  - On `--scene connections`, tap `cx-close-all` and check the prompt shows 7 total and 0 hidden. Enter `chatgpt` in `cx-search`. Only `conn-c2` should match. Check that `cx-confirm` disappears and `cx-close-matched` returns.
  - Tap `cx-close-all` again and check the prompt shows 7 total and 6 hidden. Tap `cx-direct` and verify that both `cx-confirm` and `cx-close-matched` are absent.
  - Tap `cx-close-all` once more, then `cx-clear-filter`. Verify that `cx-confirm` disappears, all seven rows return, and `cx-active-count` stays at 7 throughout.
- **Empty vs no-match reset:**
  - Drive `--scene connections-empty --chrome`; assert `conn-empty-state` and `cx-active-count` present, `cx-clear-filter` and `cx-filtered-count` absent.
  - Drive `--scene connections-nomatch --chrome` (and `--scene connections-nomatch-light --size 960x640`); assert `conn-empty-state`, `cx-clear-filter`, `cx-active-count`, `cx-filtered-count` present and `conn-c2` absent.
  - Tap `cx-clear-filter` (`t=0.1`) with `mark:end` at `t=0.65` on `--scene connections-nomatch`; assert `conn-c2` returns and `conn-empty-state` / `cx-clear-filter` / `cx-filtered-count` are absent.
- **Open & dismiss drawer:**
  - Tap `conn-c2` (`t=0.1`, `mark:end` at `t=0.35`) on `--scene connections`; inspect PNG to confirm drawer overlays the list with `chatgpt.com` details.
  - Press `Escape` (`t=0.1`, `mark:end` at `t=0.35`) on `--scene drawer`; compare PNG against baseline to confirm drawer dismissed.
  - On `--scene connections`, tap `cx-close-all` and verify `cx-confirm` appears. Tap `conn-c2` and verify `conn-drawer` appears and `cx-confirm` disappears. Press `Escape` once and verify the drawer closes, `cx-close-all` returns, and `cx-active-count` is unchanged.

## Gotchas

- Wait at least `0.25s` after tapping `conn-c2` or pressing `Escape` before `mark:end` so the drawer animation finishes, and `0.5s` after `cx-clear-filter` so the exiting empty-state fade settles.
- Always compare both `.tree.json` and `.png` — a drawer rendering behind content or clipping off-screen is only caught visually.
