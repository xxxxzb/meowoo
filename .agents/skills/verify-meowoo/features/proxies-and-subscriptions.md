# Proxies and subscriptions

Proxies and subscriptions guide first-time users from an empty node list through subscription URL validation, clipboard paste, or local config import, and let populated views browse/reorder strategy groups, filter by region/search, and reset no-match filters.

## Sub-features

- Profile parsing rejects duplicate YAML keys and nesting beyond 32 levels. YAML diagnostics omit source lines. Error messages hide node share payloads and subscription paths, including Unicode paths. Local profile input must be a regular file.
- Settings and empty Proxies share validation for remote subscriptions, node links, YAML and files. Preview errors distinguish parsing failures, core lookup and launch failures, temporary file errors and a failed core check. A failed preview cannot be confirmed.
- Profile imports normalize safe provider field aliases and keep legacy HTTP cache paths under `providers/`. File providers must already point inside that directory. The import drops providers with conflicting fields or unsafe locations, along with references to them.
- Subscription imports exclude quota and expiry notices from node counts and strategy groups. Regenerating the runtime config also filters cached profiles.
- Subscription downloads and usage queries follow bounded redirects without sending a `Referer`. An HTTPS hop cannot redirect back to HTTP.
- After a remote source change is saved, late refresh and usage responses from the old URL cannot replace the new nodes or usage, even when both URLs share a host.

- `proxies-groups-card-layout`: left strategy-group card (`px-groups-card`) tightly frames all `grp-*` rows at `1280x820` and `960x640` in dark and light modes.
- `proxies-group-reorder`: dragging a `grp-*` row (`px-groups-reorder-hint`) reorders and persists per subscription without changing selection; plain tap selects.
- `proxies-target-group` opens a requested policy or falls back to the primary policy. It reveals the header once and preserves subsequent scrolling. In rule mode, groups on the active primary path show `主策略`. Global mode pins the selectable `grp-GLOBAL` above the draggable groups. The header distinguishes options from real nodes and the sidebar shows the active subscription.
- In rule mode, follow the first enabled unconditional `MATCH` or `FINAL` through the selected groups. With both `节点选择` and `出口B`, verify that `MATCH,出口B` sends Overview’s `切换` to `出口B`. The demo path starts at `兜底` and continues through `节点选择` and `自动选择`. A group name or saved order supplies a fallback only while the rule list is empty.
- `proxies-node-preferences` combines region and search with favorites, recent selections or low multipliers. The active subscription owns its favorites and ten most recent distinct successful leaf selections.
- `proxies-node-details` shows region, multiplier, delay and the last successful measurement. Expand names to read the complete policy, current selection, subscription and node names.
- `proxies-empty-onboarding`: `px-empty` previews URLs, node links, YAML and paths on `pe-add-btn`, pastes via `pe-paste` and accepts a file via `pe-import-file` or drop. See [Settings](settings.md) for import choices and system proxy actions.
- `proxies-subscription-error-toast`: shows wrapped Chinese summary (`toast-summary`) and inline error (`pe-msg`), hiding raw redacted diagnostics behind `toast-more` / `toast-copy` / `toast-collapse` without leaking URL paths/tokens.
- `proxies-nomatch-reset`: `px-clear-filter` clears active region/search filters and restores node cards.

## How to get to it (user POV)

- Open `代理` (`nav-Proxies` or `Cmd+2`) with nodes to select/drag groups (`grp-*`), switch nodes, or search (`Cmd+F` / `px-search`).
- In `proxies`, search for `东京`, tap `px-search-clear`, then type `香港` without refocusing. Check the result with `assert-key TREE.json --present "px-favorite-香港 01" --absent "px-favorite-东京 01"` to cover keys containing spaces.
- Tap the star on a node to save or remove it without switching. Tap `收藏`, `最近使用` or `低倍率 <1x` to narrow the group and tap the same filter to turn it off. Use `展开名称` and `收起名称` to change how names wrap.
- With no nodes, use `pe-url-in`, `pe-paste`, `pe-add-btn`, or `pe-import-file` inside `px-empty`.
- When filters match nothing, click `px-clear-filter`.

## Driving it with verify-meowoo

- Run `cargo test -p meowoo-core-manager profile_parsing_bounds` and `cargo test -p meowoo-model redaction_covers` to check parser errors and URI redaction.
- Run `cargo test -p meowoo-core-manager --lib single_node_name_` and `cargo test -p meowoo --bin meowoo preview_and_blank_name_import`. For a single Hysteria2 link or YAML node whose alias repeats its obfuscation password, verify that the preview and `settings.json` use the generic name. The private profile keeps the original alias and both passwords.
- Run `cargo test -p meowoo --bin meowoo subscription_import::preview_` to exercise an untrusted core version pointer and a non-executable validator in temporary directories. Check that the error points to the core or permissions, hides private paths and credentials, and never suggests fixing YAML for these failures. A duplicate YAML key should still fail before the core runs.
- Run `cargo test -p meowoo-core-manager legacy_http_aliases` and `cargo test -p meowoo-helper-proto legacy_http_aliases`. Check that an explicit HTTP provider with a safe relative `Path` keeps its group membership or block rule after import and reload. Verify that file providers cannot use this migration.
- Run `cargo test -p meowoo-core-manager provider_aliases_cannot_promote_local_files_or_leave_dangling_references` and `cargo test -p meowoo-helper-proto provider_`. Check safe remote aliases survive, unscoped file aliases disappear, and rule and group references agree with the generated config.
- Run `cargo test -p meowoo-core-manager subscription_notices` for cached YAML and empty-group rejection. In `live-backend`, the URI import test loads a quota notice before JP Test and checks the core exposes only the real node from the pair.
- Run `cargo test -p meowoo --bin meowoo subscription_import::usage_sync_clears_expiry` offline. A profile refresh or `同步机场用量` updates the expiry date for a valid timestamp, retains it for a missing or invalid timestamp and clears it for `expire=0` (no expiry). Check both the subscription event and the settings reloaded from disk, including when missing usage counters force a local estimate.
- Run `cargo test -p meowoo-core-manager subscription_redirects_` to check request headers at a second loopback origin and the HTTPS downgrade policy.
- Run `cargo test -p meowoo --bin meowoo subscription_import::remote_edit_discards_late_refresh`. In an isolated run, edit an active subscription to a different path on the same host. While the edit is downloading, request `同步机场用量` and `更新`. Let the edit finish first. Verify the new nodes and usage survive both late responses and a restart. If saving the edit fails, the old requests should still take effect.

Preconditions: `doctor` reports `READY` and `/tmp/meowoo-verify-$RUN_ID` exists (`V=.agents/skills/verify-meowoo/scripts/verify-meowoo.sh`).

- On `--scene proxies`, tap `px-chains`, then `chain-pick-东京 01`. The exit and groups leading back to it are excluded. Select `chain-pick-东京 02` and tap `chain-save`. On `--scene overview-chain`, tap `ov-chain-details` and `ov-chain-edit` to change the upstream. Run `cargo test -p meowoo-ui overview_chain_editor` to verify the subscription ID, chain probe and `chain-restore` commands.

- **Group card framing:** drive `--scene proxies` and `--scene proxies-light` at `1280x820` and `960x640` with `--chrome`; assert `px-groups-card` is present and encloses all `grp-*` rows in both tree bounds and PNGs.
- **Drag reorder:** on `--scene proxies`, drag `grp-OpenAI` (`{"t": 0.3, "type": "drag", "key": "grp-OpenAI", "dy": 100, "dur": 1.0}`) with `mark:mid` (`t=0.95`) and `mark:end` (`t=2.4`); verify lifted shadow mid-drag and reordered list with `自动选择` still selected at `mark:end`.
- **Favorites and filters** — On `--scene proxies` tap `px-favorite-香港 01` and `px-favorites`. Check `px-member-count` reads `1 个选项 · 1 个节点` and the current selection is unchanged. Unstar the node, tap `px-clear-filter` and verify all options return. Check `px-recent` and `px-low-multiplier` against a live profile with successful selections and explicit multiplier labels.
- **Global and long names** — In an isolated live run with one node, an automatic group and DIRECT in a selector, check `px-member-count` shows three options and one node. Switch to global mode, tap `grp-GLOBAL`, choose a real node and verify the new current selection. At 960×640 toggle `px-expand-names` with long names and check `px-group-title`, `px-current-member` and `px-subscription` stay in bounds. Run `cargo test -p meowoo-ui --lib proxies_` for mode changes, focused navigation, filters and measurement labels.
- **Empty onboarding & inline validation:** drive `--scene proxies-empty --chrome` (assert `px-empty`, `pe-add-btn`, `pe-paste`, `pe-import-file` present; `px-search` absent), then tap `pe-add-btn` (`t=0.1`, `mark:end` at `t=0.3`) and confirm `请粘贴订阅链接、节点分享链接、YAML 内容或输入文件路径` appears in tree and PNG.
- **No-match reset:** on `--scene proxies-nomatch`, tap `px-clear-filter` (`t=0.1`, `mark:end` at `t=0.3`) and assert `px-nodes-empty` is absent.
- **Unreachable subscription & redacted retry (`live-e2e`):** bind and close an ephemeral loopback port `CLOSED_PORT`, then script `nav-Proxies` -> paste `http://127.0.0.1:${CLOSED_PORT}/api/v1/subscribe?token=secret-demo` -> tap `pe-add-btn` (`mark:first_fail`) -> tap `pe-add-btn` (`mark:retry_collapsed`) -> tap `toast-more` (`mark:retry_expanded`). Assert `toast-summary` & `toast-more` present and `toast-detail-box` absent when collapsed, `toast-detail-box` / `toast-copy` / `toast-collapse` present when expanded, and zero token/query leakage in `.tree.json` and `.png`.

- Queue a group or chain latency test on one subscription, then deliver it after switching to another with the same names. Expect a warning and no probe on the new subscription.

## Gotchas

- `--scene proxies` initializes with `ThemePreference::Dark`, so `--theme light` alone does not switch it; use `--scene proxies-light` or tap `tb-theme`.
- In pure `--scene` headless mode without a backend bridge, submitting a valid URL stays in `sub_importing` busy state; use `live-backend` / `live-e2e` to verify fetch completion.
- `Cmd+F` on `proxies-empty` intentionally does nothing while `px-search` is hidden.
- A missing measurement is `未测`. A zero history sample indicates `超时` and a standalone zero delay displays `失败`. During `测速中` the most recent positive history sample still supplies the success time. Low multipliers use the active subscription's overrides or automatic parsing and exclude unknown rates.
