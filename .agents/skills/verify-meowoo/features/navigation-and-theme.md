# Navigation and theme

Navigation and theme let a user switch across all eight pages from the sidebar or keyboard shortcuts, toggle Obsidian Slate (dark) / Cool Porcelain (light) themes, inspect the Overview dashboard (live traffic wave/60s/5m, dual memory, exit stability, usage ring, top hosts/rules), and keep window chrome clear of macOS traffic lights.

## Sub-features

- On an empty installation, check that `ov-welcome` and `ov-add-sub` replace inactive charts. With a subscription, check that `ov-traffic-card` starts at the top of Overview in local-only, system proxy, TUN and externally managed states. Neither view should show a shortcut row.
- With a running core, leave the empty Overview open for three seconds. Check that the live log has no repeated unchanged-frame warning. The first available node should restore `ov-traffic-chart` and wave animation. Run `cargo test -p meowoo-ui --lib overview_exit_card_shows_placeholder` for this transition.
- Use `ov-refresh-exit` to check Cloudflare through the local proxy. Change nodes twice and verify that old probes cannot populate the current IP. Check the failure and retry states and the direct-mode region. The selected policy and the observed endpoint can differ.
- Open the menu bar paw, open the first submenu (`端口`) and verify that `复制代理地址` copies the address for that port. Refresh a subscription with identical node names and verify it cancels old site and exit results. Failed preference writes must keep the privacy summary in place until explicit exit.
- In Settings → General, enable `截图隐私模式` with `set-privacy`. Only the read-only `privacy-summary` and its exit control should remain. Test with a drawer and a queued toast. Leave via `privacy-end`. Check `set-auto-exit` in General.
- Open DNS from the sidebar and check `网站诊断`. Destination and rule tables describe active connections only.

- `nav-sidebar` / `nav-shortcuts`: clicks `nav-Overview`..`nav-Settings` or presses `Cmd+1`..`Cmd+8`, `Cmd+,` (Settings), `Cmd+O` (Overview), gliding `nav-active-bg` + `nav-active-indicator` smoothly with zero idle redraws at rest.
- `sb-port` shows the confirmed listening port under Meowoo on every page. During a startup conflict the toolbar shows the occupied port and `修改端口` until the port becomes available or you choose a different port.
- `toolbar-controls`: outbound mode segmented toggle (`tb-rule` / `tb-global` / `tb-direct`), `tb-sysproxy` + `tb-sysproxy-conflict-dot`, `tb-tun` + status dots (`tb-tun-warn-dot` / `tb-tun-busy-dot`), and theme button (`tb-theme`) stay aligned without overflow at `960x640` and `1280x820`.
- `toast-one-shot-and-wrap`: backend toasts deliver once (not replayed on every window reopen) and wrap long titles inside `toast-card` (`toast-title`).
- `input-caret-and-selection`: focused carets and `Cmd+A` selections remain high-contrast across dark and light inputs.
- `overview-cards`: Row 1 `ov-traffic-card` (`win-wave` / `win-60s` / `win-5m`, `ov-traffic-chart`, `ov-rate-row`, `ov-today-cell`, `ov-conn-cell`, `ov-mem-cell` client+core breakdown); Row 2 `ov-exit-card` (`ov-exit-ip`, `ov-exit-location`, `ov-exit-stability`: 5m attributed dial failures -> delay history -> `观察中`/`—`) + `ov-usage-card` (`ov-usage-ring`, `ov-usage-source-badge`, `ov-usage-go-stats`); Row 3 `ov-top-hosts-card` + `ov-rule-hits-card`.
- `chrome-clearance`: sidebar, toolbar, and modal scrims stay clear of macOS traffic lights (`--chrome`).

## How to get to it (user POV)

- Click sidebar items (`概览`..`设置`) or press `Cmd+1`..`Cmd+8`, `Cmd+,`, `Cmd+O`.
- Click `tb-theme` in the top toolbar or choose appearance in Settings.
- Search on Proxies, the chain editor, Connections, Rules, DNS or Logs. The × button replaces the shortcut hint while the field has text. Click it to clear only the keyword and continue typing.
- Click `tb-tun` or `tb-sysproxy` in the top toolbar to toggle traffic takeover from any page.

## Driving it with verify-meowoo

Preconditions: `doctor` reports `READY` and `/tmp/meowoo-verify-$RUN_ID` exists (`V=.agents/skills/verify-meowoo/scripts/verify-meowoo.sh`).

- Drive `--scene overview-chain` and `--scene overview-chain-light` at `960x640` and `1280x820`. Check that the configured chain below traffic reads 本机 → 香港 01 → 洛杉矶 01 → chatgpt.com. Tap `ov-chain-details` to see every hop and its protocol. Check that the unrelated Tokyo exit stays separate. Run `cargo test -p meowoo-ui overview_chain` for destination matching and direct mode. An ordinary overview without a chain keeps its original layout.

- **Overview baseline, usage variants & exit card:**
  - Drive `--scene overview`, `--scene overview-light`, `--scene overview-usage-estimate`, `--scene overview-usage-estimate-light`, `--scene overview-usage-unset` at `1280x820` and `960x640` with `--chrome` (plus `--crop ov-mem-cell`). Assert `page-Overview`, `nav-Proxies`, `tb-theme`, `ov-today-cell`, `ov-mem-total`, `ov-mem-client`, `ov-mem-core`, `ov-exit-card`, `ov-exit-stability`, `ov-usage-card`, `ov-usage-go-stats`, `ov-top-hosts-card`, and `ov-rule-hits-card`.
  - Drive `--scene overview-exit-flow`, `--scene overview-exit-failures`, and `--scene overview-light` at `--size 960x640 --crop ov-exit-card --chrome`; inspect `ov-exit-stability` for green `通畅`, amber `失败 3 次`, and `稳定性 · 测速` (`100%`).
  - Tap `ov-usage-go-stats` (`t=0.1`, `mark:end` at `t=0.4`) on `--scene overview-usage-estimate`; assert `page-Stats` and `stats-usage-view` present, and verify `backup-local` / `nebula` figures match across Overview, Menubar, Settings, and Stats.
- **Toast wrap & expandable detail scenes:**
  - Drive `--scene toast-long-title-light` and `--scene toast-port-conflict-light` at `--size 960x640 --chrome` and inspect PNG wrapping.
  - Drive `--scene toast-detail`, `--scene toast-detail-light`, `--scene toast-detail-glass`, and `--scene toast-detail-light-glass` at `--size 960x640` with a script tapping `toast-more` then `toast-collapse` and `--strip 370,360,440,280 --frames 126 --every 6`; inspect every `.strip.png` and mid-transition `.png` to confirm zero white-flash blowout and zero button overflow outside `toast-card`.
- **Navigation, shortcuts & theme toggle:**
  - On `--scene logs`, tap `lv-wrn`, pause the stream and search for `12:27:47`. Tap `log-search-clear`, then type again without clicking the field. Check the level and pause state stay selected. Repeat for `cx-search-clear` with a connection filter and `dns-search-clear` after paging through matches.
  - On `--scene overview`, tap `nav-Proxies` (`t=0.1`), tap `tb-theme` (`t=0.3`), `mark:end` (`t=0.5`); assert `page-Proxies` present, `page-Overview` absent.
  - Press `Cmd+,` (`t=0.1`, `mark:end` at `t=0.3`) on `--scene overview`; assert `page-Settings`, `theme-深色`, `theme-浅色` present.
- **Toolbar TUN stress & states:** drive `--scene rules-toolbar-stress` (`tb-tun-warn-dot`) and `--scene rules-toolbar-stress-busy` (`tb-tun-busy-dot`) at `960x640` and `1280x820` with `--chrome --crop toolbar`; inspect `--scene settings-tun-running`, `--scene settings-tun-running-light`, `--scene settings-tun-installing`, `--scene settings-tun-blocked`, `--scene settings-tun-mismatch` with `--crop toolbar`.
- **Overview 5m rate stability & motion audit:**
  - Drive `--scene overview-5m` at `1280x820` and `960x640` with `--chrome` (assert `win-wave`, `win-60s`, `win-5m`, `ov-traffic-chart`, `ov-direct-col`, `0 overlapping elements`).
  - On `--scene overview-5m-live` (`[{"t": 1.80, "type": "mark", "name": "end"}]`), capture `--strip 248,76,720,310 --frames 108 --every 12` and run `motion-audit --frames 130`; verify zero idle draws, zero horizontal bounce on `ov-direct-col`, and units glued to numbers across `B/s`–`MB/s`.
  - Run `motion-audit` (`--frames 210`) over rapid sidebar + mode-segment clicks on `--scene overview` and inspect `--strip 0,96,224,360` (sidebar) / `--strip 820,0,200,52` (mode pill).

## Gotchas

- Always pass `--at mark:end` (after animations settle) when driving with `--script`.
- Check `.log` whenever `--chrome` is enabled — Rune logs traffic-light collisions there.
- `motion-audit` runs the debug binary by default, where first-visit CJK glyph shaping can trigger debug-only CPU `hitch` warnings; verify frame CPU budgets against a `--release` build.
