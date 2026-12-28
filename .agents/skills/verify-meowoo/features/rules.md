# Rules

Rules let a user inspect routing rules and rule providers, filter by target chip or search, toggle/reorder/add rules, refresh rule providers, and persist rule edits across reloads and restarts.

## Sub-features

- Open `rule-add-open` and verify `rule-position` shows the subscription scope and the first enabled catch-all. Successful saves locate the new row by its one-based `#` number. Invalid submissions restore the draft. Check that `rule-before-*` explicitly moves a shadowed rule while locked hosts stay at the top.
- Verify `rule-load-more` on profiles with over 150 rules. Check both disabled MATCH and FINAL and change outbound mode before adding a rule.

- `rules-filter-chip` / `rules-search`: target chips (`rule-chip-all`, `rule-chip-DIRECT`, `rule-chip-OpenAI`, `rule-chip-REJECT`, `rule-chip-节点选择`, etc.), `rule-search` (`Cmd+F`), and `rule-count-summary` / `rule-filtered-count`.
- `rules-nomatch-reset`: distinguishes truly empty (`暂无规则`) from filtered no-match (`rules-nomatch`: `rule-empty-state` + `rule-clear-filter`).
- `rules-toggle-and-reorder` / `rules-provider-refresh` / `rules-add-open`: row switches (`rule-sw-*`), move-up (`rule-up-*`; leading `/etc/hosts` `DIRECT` prefix rows are locked non-interactive at the top and the first managed rule moves down instead of crossing above them), wrapped provider card grid (`rp-cards-grid`, `rp-card-*`, `rp-refresh-all`, `rp-ref-*`), and add-rule form (`rule-add-open`, `add-rule-input`, `add-rule-submit`).
- `rules-overlay-persistence`: persists added, reordered, and disabled rules per subscription across reload, port rebind, TUN hot-reload, subscription refresh, and app restart without mutating source profile YAML. If a provider fails validation, check that its saved rules disappear from the active list, unrelated rules remain editable, and fixing the provider restores the saved rules and disabled flags. Move two unrelated rules and undo the move while the provider is unavailable. Repeat with a saved move anchored to the missing rule and a custom insertion before the catch-all. Confirm the original priority when the provider returns. Change the upstream catch-all action and check that moving the replacement back to its original position survives a reload. Adding a rule for the rejected provider should leave the active list unchanged.

## How to get to it (user POV)

- Click `规则` (`nav-Rules`) or press `Cmd+5`.
- Click a target chip, press `Cmd+F` for `rule-search`, click `添加规则` (`rule-add-open`), or toggle `rule-sw-0`.

## Driving it with verify-meowoo

Preconditions: `doctor` reports `READY` and `/tmp/meowoo-verify-$RUN_ID` exists (`V=.agents/skills/verify-meowoo/scripts/verify-meowoo.sh`).

- **Baseline, card corners & responsive width:** drive `--scene rules`, `--scene rules-light`, `--scene rules-system-hosts`, `--scene rules-system-hosts-light` (plus `--crop rule-table-card`), and `chrome-audit --scene rules --size 960x640`. Assert `page-Rules`, `rule-table-card`, `rule-table-header`, `rule-chip-all`, `rule-add-open`, and `rule-0`; on `rules-system-hosts*`, confirm locked `/etc/hosts` rows stay compact-switch aligned (`26x15`, dimmed non-interactive) while the first managed row displays `↓`.
- **Chip filter & no-match reset:**
  - Tap `rule-chip-OpenAI` (`t=0.1`, `mark:end` at `t=0.35`) on `--scene rules`; confirm only OpenAI rules remain.
  - In an isolated live profile, add `DOMAIN-SUFFIX,example.test,DIRECT` and `DOMAIN,domainsuffix.test,DIRECT`. Replace the automatic `#` search with `DOMAIN-SUFFIX`. Verify the `DomainSuffix` row appears and the plain `Domain` row stays hidden. Search for `ip-cidr` with an `IPCIDR` row present and verify it appears. Check that a target chip still narrows the results.
  - Drive `--scene rules-nomatch --chrome` (assert `rule-empty-state`, `rule-clear-filter`, `rule-filtered-count` present and `rule-0` absent), then tap `rule-clear-filter` (`t=0.1`, `mark:end` at `t=0.65`) and assert `rule-0` returns while empty/filter keys disappear.
- **Add-rule form & light input caret:** tap `rule-add-open` on `--scene rules` (inspect no clipping); on `--scene rules-light`, tap `rule-search` or `add-rule-input`, paste text, and `--crop` at focused and `Cmd+A` selected marks to verify caret/selection contrast.
- **Cancel a draft before creating a rule from a connection.** In `--scene rules`, tap `rule-add-open`, enter `DOMAIN,previous.test,DIRECT` in `add-rule-input`, then tap `add-rule-cancel`. Tap `nav-Connections`, `conn-c2`, and `drawer-add-rule`. Verify the form opens with `DOMAIN,chatgpt.com,OpenAI`. Repeat from a fresh scene using `rule-add-open` to collapse the form instead of cancelling. Verify the original draft remains.
- **Two-round live restart persistence:** share `--run-id "$RUN_ID"` across two `live-e2e` runs:
  1. Round 1: tap `nav-Rules`, `rule-add-open`, `add-rule-input`, paste `"DOMAIN-SUFFIX,persist-e2e.test,DIRECT"`, tap `add-rule-submit`, verify the first row is the new rule, then tap `rule-sw-0`, switch to `nav-Settings`, scroll (`wheel dy: -600` twice) and tap `set-reload-cfg`, return to `nav-Rules` (`mark:end`). Query `GET /rules` on `/tmp/meowoo-verify-$RUN_ID/live-data/controller.sock`.
  2. Round 2 (restart): tap `nav-Rules` (`mark:end`), query `GET /rules`, and confirm identical order/disabled state and row `001` showing `已停用` with switch OFF in both PNGs.

- Run `cargo test -p meowoo-core-manager removed_rule_providers_do_not_survive` and `cargo test -p meowoo-model provider_references_respect`. After import, check that a rejected provider leaves no references in the main rules, logical conditions or sub-rule lists. Verify that independent groups, valid rules, rule order and literal text in regular expressions survive.
- **Rollback.** Run `cargo test -p meowoo --bin meowoo rule_rollback`. Insert a REJECT before MATCH, disable an identical upstream copy, then remove the upstream copy on refresh. Open the saved settings in #100 and #101. The user rule must remain enabled before MATCH. Restore upstream copies and repeat with a manual move relative to a duplicate. Compare the active subscription, order and disabled rows with the current version, including a profile without an enabled MATCH. Older versions use consecutive occurrence numbers and a fixed anchor. They drop stable IDs and automatic placement when they rewrite settings.
- **Delayed migration.** Start with a #101 automatic insertion while the profile YAML is missing or invalid. Check that older versions can read the saved settings. Restore the YAML and restart the current version. Verify that the concrete anchor now points to the first enabled MATCH and that reopening in an older version preserves the rule's position and disabled state.
- **Refresh placement.** Add a rule to a profile ending in `MATCH,A` and another to a profile without a catch-all. Refresh both with a disabled catch-all followed by `MATCH,B` and `MATCH,A`. After restart the new rule must precede B. Repeat with an upstream FINAL before a regular rule and a MATCH. Meow 0.30 skips upstream FINAL lines. Verify the user rule lands immediately before the live MATCH, and an explicitly entered FINAL is saved as MATCH when no catch-all exists. Check that a later explicit move takes precedence, legacy appended rows retain their order, and the hosts prefix remains locked. Repeat after the upstream profile adds or removes an identical copy of the user rule and verify that the user copy stays in position.
- **Concurrent edits.** Submit a new rule and immediately try the previous first row's switch. Saving locks moves and switches. Replay an old toggle after insertion or a subscription switch and check that the app shows the current list and leaves both rules intact. Hit counts changing alone must allow an edit. If no completion event arrives for 30 seconds, check that the form unlocks and asks the user to verify the list before retrying.
- **First edit after handoff.** Start with two enabled IP-CIDR rules that differ only by `no-resolve` and no saved overlay. Reverse their order in the running configuration. Even though `GET /rules` shows identical rows, toggling, moving or adding a rule must prompt a reload and leave the core, settings and runtime YAML untouched. Repeat with missing runtime YAML or duplicate `rules` keys. Reload the subscription, disable the first rule, add and move another rule, then restart. Verify the same raw rule stays disabled and can be enabled again.
- **Live reload.** Simulate a lost reply after applying a changed subscription and a hosts refresh where the core rejects or ignores a disable request. Confirm the old runtime YAML, actual disabled states and hosts fingerprint are preserved. On startup, a second failed readback must surface an explicit warning.
- **Write failure.** In an isolated profile disable a rule and force either runtime YAML or settings writes to fail. Add and move rules, then compare both files and the ordered `GET /rules` rows, including disabled flags, with the originals. A failed add must retain the draft. If the core ignores disabled-state restoration, expect a recovery error and no success notice.

## Gotchas

- At narrow widths (`960x640`), the recent-hit column hides deliberately; verify `rule-sw-*` switches stay aligned and unclipped.
- Check both `--scene rules` and `--scene rules-light` when editing row colors, chips, or switches.
