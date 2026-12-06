# Meowoo verification map

This directory is the maintained source for verifying the user-facing behavior of Meowoo. Read this index before driving the app, then follow the matching feature file as the recipe.

## Baseline preconditions

- Build both desktop binaries once: `cargo build -p meowoo -p meowoo-window`.
- Pick a unique `RUN_ID` (for example `date +%Y%m%d-%H%M%S`) and put scratch input scripts in `/tmp/meowoo-verify-$RUN_ID`.
- Run `.agents/skills/verify-meowoo/scripts/verify-meowoo.sh doctor` and require `READY`.
- Headless Rune drives (`target/debug/meowoo-window` with `--scene` / `--script` / `--tree` / `--snap`), `resident-audit`, `live-backend` tests, and dual-binary `live-e2e` runs (`meowoo --background` + `meowoo-window --socket <ui.sock> --realtime` with `MEOWOO_NO_TRAY=1 MEOWOO_NO_SYSPROXY=1 MEOWOO_DATA_DIR=...`) are fully isolated and never touch the user's real system proxy or `AppDirs::default_platform()`.
- Never drive an already-running live desktop instance owned by the user.

## Driving conventions

- Start every UI recipe from its named scene unless its preconditions say otherwise.
- Target controls by stable Rune element `key` (such as `nav-Proxies`, `tb-theme`, `pe-add-btn`, `conn-c2`, `rule-chip-OpenAI`, `dns-query-btn`, `lv-err`, `theme-浅色`, `mb-mode-global`) or keyboard shortcut, never brittle pixel coordinates.
- Run headless UI drives through `.agents/skills/verify-meowoo/scripts/verify-meowoo.sh drive`.
- Run tree assertions through `.agents/skills/verify-meowoo/scripts/verify-meowoo.sh assert-key`.
- Run macOS traffic-light clearance checks through `.agents/skills/verify-meowoo/scripts/verify-meowoo.sh chrome-audit`.
- Run motion/idle-redraw checks through `.agents/skills/verify-meowoo/scripts/verify-meowoo.sh motion-audit`.
- Run real-core backend verification through `.agents/skills/verify-meowoo/scripts/verify-meowoo.sh live-backend`, dual-binary lightweight invariants through `verify-meowoo.sh resident-audit`, and full-stack GUI+IPC+core verification through `verify-meowoo.sh live-e2e`.
- Clean up `/tmp/meowoo-verify-$RUN_ID` after each run; never remove proof artifacts under `target/verify-proof/$RUN_ID/`.

## Proof and skip reporting

- Capture before and after (or the user action and resulting state), not only the final screen.
- UI proof includes both the `.tree.json` accessibility snapshot and the `.png` screenshot (visually inspected).
- Full-stack `live-e2e` proof confirms real UI status `内核运行中` hydrated over `ui.sock`, renders `.png` + `.tree.json`, and verifies `meow.pid`, `controller.sock`, and `ui.sock` are cleanly removed on exit.
- Resident lightweight proof (`resident-audit/resident-audit.log`) verifies zero `Metal`/`QuartzCore`/`AVFoundation`/`IOSurface` linkage on `meowoo`, `0600` `ui.sock`, zero lingering `meowoo-window` after close, and settled `meowoo` `phys_footprint` ≤ 20 MB.
- Backend proof includes the full command transcript (`transcript.log`) with exit code `0`.
- If `live-backend` reports a skipped test because no `meow` binary is installed, report the skip explicitly rather than claiming it passed.
- Record the feature ID and entry point used with every artifact.

## Feature entry contract

Each feature file starts with an H1 title and one paragraph describing the user-visible behavior. It then uses exactly four H2 sections in this order:

1. `Sub-features` lists short IDs with one line for each behavior.
2. `How to get to it (user POV)` lists every user entry point.
3. `Driving it with verify-meowoo` starts with `Preconditions:` and pairs each user action with an exact command and observable result.
4. `Gotchas` lists traps that can waste or invalidate a verification run.

## Features (100% page & surface coverage)

- [Navigation and theme](./navigation-and-theme.md) covers sidebar clicks, keyboard shortcuts (`Cmd+1`..`Cmd+8`, `Cmd+,`), toolbar TUN switch (`tb-tun`, `tb-tun-warn-dot`, `tb-tun-busy-dot`, `rules-toolbar-stress*`), dark/light mode toggling (`tb-theme`), topbar color-theme popover (`tb-theme-preset`, `theme-popover`, `theme-preset-*`), multi-pastel theme scenes (`overview-aurora*`, `overview-cloud-iris*`, `overview-pastel-porcelain*`), themed light/dark text-input caret & `Cmd+A` selection visibility, redesigned Overview (`ov-traffic-card` Proxy/Direct stacked area chart + live rates `ov-proxy-col`/`ov-direct-col`, `ov-today-cell` + `ov-today-ratio-bar`, compact `ov-conn-cell`/`ov-mem-cell`, Row 2 `ov-exit-card` + `ov-usage-card`/`ov-usage-ring`/`ov-usage-source-badge`/`ov-usage-go-stats` with `overview-usage-estimate*`/`overview-usage-unset`, Row 3 today's `ov-top-hosts-card` with route pills + connection-count-ranked `ov-rule-hits-card`, 60s/5m rate stability `overview-5m*`), and traffic-light clearance.
- [Proxies and subscriptions](./proxies-and-subscriptions.md) covers strategy-group sidebar card layout (`px-groups-card`, `grp-*`) across dark/light themes (`proxies`, `proxies-light`) and `960x640`/`1280x820`, empty-state onboarding, inline URL validation, clipboard paste, local file import, and no-match filter reset.
- [Connections and drawer](./connections-and-drawer.md) covers connection filtering, empty vs filtered no-match reset (`connections-empty`, `connections-nomatch`, `cx-clear-filter`, `cx-filtered-count`), opening the inspector drawer on a connection row, and dismissing it with `Escape`.
- [Stats](./stats.md) covers the top-level `统计` (`Page::Stats`) page: `分流` (Today/7d/30d/90d, 90-day retention note, no export, 4 KPIs incl. blocked ratio, Rune vector stacked bar + donut with unclassified slice, App/Domain/Rule/Node rankings, `stats-empty`) and `订阅用量` (`stats-usage-provider*`, `stats-usage-estimate*`, `stats-usage-unset`, `stats-usage-modal`, cumulative curve + dashed extrapolation + quota cap line, node multiplier breakdown, one-click calibration, and once-per-cycle threshold alerts).
- [Rules](./rules.md) covers target chip filtering, rule search, filtered no-match reset (`rules-nomatch`, `rule-clear-filter`, `rule-filtered-count`), toggle/reorder controls, rule provider refresh, and add-rule entry.
- [DNS](./dns.md) covers ad-hoc DNS lookup, cache/Fake-IP flush actions, record search, and capability-gated modes (`dns` vs `dns-caps`).
- [Logs](./logs.md) covers severity level pills, log search, filtered no-match reset (`logs-nomatch`, `log-clear-filter`, `log-count-summary`), stream pause, and log folder reveal.
- [Settings](./settings.md) covers appearance selection, subscription CRUD controls, network/port/DNS settings, TUN mode & privileged helper states (`settings-tun-*`, `set-tun-row`, `set-helper-row`), system proxy OtherApp conflict & takeover confirmation, application self-update states (`settings-update-*` and sidebar pill `sb-app-update-pill`), core update channel, and log verbosity.
- [Menubar native menu & headless preview](./menubar.md) covers the resident `meowoo` daemon's pure native macOS `NSMenu` status item (`meowoo-tray`: status summary, System Proxy / TUN checkmarks, Outbound Mode submenu, dynamic Proxy Group submenu, App Update, Open Meowoo, Quit), on-demand `meowoo-window` spawn/exit lifecycle (`resident-audit`), and the headless-only `--scene menubar*` visual preview cards (`menubar`, `menubar-light`, `menubar-off`, `menubar-other-app`, `menubar-takeover`, `menubar-tun-*`, `menubar-update-*`).
- [Core lifecycle and backend](./core-lifecycle-and-backend.md) covers isolated real `meow` core lifecycle tests, `ui.sock` IPC server/client & single-instance lock tests, isolated real `meowoo-helper` security & hot-TUN reload tests, unified helper hosting backend tests (`live-backend`), resident lightweight baseline verification (`resident-audit`), and full-stack dual-binary `meowoo` + `meowoo-window` + real `meow` core verification (`live-e2e`).
