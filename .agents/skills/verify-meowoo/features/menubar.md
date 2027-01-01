# Menubar native menu & headless preview

In production, the resident `meowoo` daemon hosts a macOS `NSStatusItem` (paw icon with optional upload and download rates) paired with a pure native `NSMenu` (left- and right-click) via `crates/meowoo-tray`. `crates/meowoo-ui/src/menubar.rs` is headless-only (`--scene menubar*` visual preview cards) and is never spawned as a live Rune popover.

## Sub-features

- `menubar-rate-refresh`: keeps speed-only updates independent of the full app state and retains pending menu changes when updates coalesce (`cargo test -p meowoo --bin meowoo rate_refresh_skips_menu_work_and_preserves_queued_checks`).
- `menubar-status-item` shows a bright paw when the system proxy or TUN is active and a dim paw otherwise. By default, active sessions show upload and download rates next to the paw. Hiding rates keeps the active paw bright and frees the space used by the numbers.
- `menubar-native-menu` uses one native menu for either mouse button. The first group aligns the current values of `端口`, `节点`, `订阅` and `模式` beside native symbols. Long names retain their endings. The second group contains the system proxy and TUN switches. Open and update actions sit above a separate quit action.
- `menubar-subscription` shows remaining quota, risk, source and daily budget above the plan choices inside the subscription submenu. Choosing a plan sends its ID and waits for backend confirmation. Selecting a different plan on the Stats page leaves the menu unchanged.
  - With usage alerts enabled, the subscription icon changes to a warning triangle and the submenu shows the highest threshold currently reached alongside the forecast, even with the window closed or system notifications off. Check that `用量已达 90%` remains visible with `预计够用` or `暂无预测` and clears when usage drops below all thresholds.
- `menubar-shortcuts` shows latency when measured and lists available strategy groups under `节点`. The checked `常用节点` and `最近使用` submenus appear only when they contain choices. Direct mode, removed nodes and candidates belonging only to other groups do not offer a shortcut. Screenshot privacy replaces names with numbered labels and hides the exit IP throughout the menu.
  - `策略组`, `常用节点`, `最近使用` and the main window bind each node choice to the subscription shown when it was rendered. If the subscription changes, the backend rejects a queued choice even when both plans share the same group and node names. Reopen the menu to select a node on the new plan.
- `menubar-proxy-copy` writes the local HTTP address or a shell export command for HTTP, HTTPS and SOCKS to the macOS pasteboard. It reads the serving mixed port again at click time and disables both actions while the port is unknown or the core is unavailable or restoring.
- `menubar-exit-check` distinguishes an untested exit, an in-flight check, a failed check with retry and the last successful result. Opening the menu does not start a probe.
- `menubar-window-lifecycle`: `打开 Meowoo` (or relaunching `meowoo`) spawns/focuses `meowoo-window`; `Cmd+W` exits `meowoo-window` cleanly while resident `meowoo` and `meow` stay running; `Cmd+Q` or `退出 Meowoo` shuts down both binaries and `meow`.
- `menubar-background-launch`: `meowoo --background` (or `MEOWOO_NO_WINDOW=1`) starts silently as an `Accessory` process with `NSStatusItem` and `ui.sock`, no Dock icon, and zero `meowoo-window`.
- `menubar-preview-cards`: headless `--scene menubar*` scenes cover active/light/off, local usage estimate, TUN/helper states, external-app conflict & inline takeover confirmation, and app update footers.

## How to get to it (user POV)

- Left-click or right-click the Meowoo icon in the macOS menu bar to open the native `NSMenu`.
- Choose a plan under `订阅`, then open `节点 → 常用节点` or `节点 → 最近使用` to select a node on the current route. Reopen the menu to check the confirmed selection, exit latency and remaining budget.
- Select `节点 → 检测当前出口` to request a fresh check. Under `端口`, use `复制代理地址` or `复制终端代理命令` and paste into a plain-text editor to inspect the local endpoint.
- With the window closed, apply a ready update from the menu. The app should return in the background without raising a window. With a window open it should return to its last page. Run `cargo test -p meowoo --test ipc_runtime update_window_opens` and `cargo test -p meowoo --bin meowoo relaunch_restores` for the isolated checks.
- During an app update the status line shows recovery or the specific port it is waiting for. The two proxy controls display `恢复中` until confirmed. A core update shows its current stage and keeps the app restart action disabled until it finishes.
- Choose `打开 Meowoo` to open/focus the main window; press `Cmd+W` to close the window while keeping the proxy running; press `Cmd+Q` or choose `退出 Meowoo` to quit completely.

## Driving it with verify-meowoo

- Inspect the native menu of an isolated instance. Expect nine top-level rows excluding separators. Check that the IP, usage and budget appear only in submenus. Switch to direct mode, back to rule mode, and then to another plan. Verify shortcut visibility, checkmarks and the usage header after each change. During a port conflict verify the warning opens the main window, both copy actions are unavailable and the submenu returns once listening resumes.

- In an isolated instance with `MEOWOO_NO_SYSPROXY=1` and the native menu bar enabled, turn on the simulated system proxy. Turn off `设置 → 通用 → 菜单栏显示网速`. Verify the item shrinks to the paw, stays compact across traffic updates and a restart, and expands again when enabled. Confirm the main window still reports traffic and the menu actions remain available.

- Change the first enabled unconditional rule from `MATCH,出口B` to `MATCH,DIRECT`. Check that the menu updates immediately and removes shortcuts for the previous route. Repeat with `REJECT` and a fixed node. Only visible selectable groups on the active path can receive shortcut actions.

- Run `cargo test -p meowoo-tray tray_distinguishes_update_recovery_from_core_upgrade`. Check the port, disabled actions, observed proxy and TUN checkmarks, and the transition back to the running summary.
- Run `cargo test -p meowoo-tray quick_actions`, `cargo test -p meowoo --bin meowoo tests::tray_` and `cargo test -p meowoo --test ipc_runtime tray_menu_reads_live_backend_events_without_a_window` for the shortcut, budget, privacy, copy, command and background snapshot regressions. Run `cargo test -p meowoo-ipc --test protocol_regression` after changing exit events or commands.

Preconditions: `doctor` reports `READY` and `/tmp/meowoo-verify-$RUN_ID` exists (`V=.agents/skills/verify-meowoo/scripts/verify-meowoo.sh`).

- **Headless preview cards (always pass `--crop menubar-flyout`):**
  - Baseline & usage: drive `--scene menubar`, `--scene menubar-light`, `--scene menubar-off`, `--scene menubar-usage-estimate`, `--scene menubar-usage-estimate-light`. Assert `menubar-flyout`, `mb-sysproxy-sw`, `mb-tun-sw`, `mb-mode-rule`, `mb-open-main`, `mb-quit` (and `mb-sub-usage`, `mb-sub-est-badge`, `mb-sub-quota` on usage scenes).
  - Mode & optimistic proxy toggle: on `--scene menubar`, tap `mb-mode-global` (`t=0.1`, `mark:end` at `t=0.35`), and separately tap `mb-sysproxy-sw` (`t=0.05`, `mark:end` at `t=0.4`) + `motion-audit --frames 48` to confirm immediate compact off-state switch.
  - Conflict & takeover: drive `--scene menubar-other-app`, `--scene menubar-other-app-light` (assert `mb-sysproxy-other-notice`), `--scene menubar-takeover`, `--scene menubar-takeover-light` (assert `mb-sysproxy-takeover*`), and tap `mb-sysproxy-takeover-cancel` (`mark:end` at `t=1.2`, assert `mb-sysproxy-takeover` absent).
  - App update & TUN states: drive `--scene menubar-update-ready`, `--scene menubar-update-manual` (assert `mb-app-update` present here and absent on baseline `menubar`); drive `--scene menubar-tun-running`, `--scene menubar-tun-running-light` (`mb-tun-notice` absent), and `--scene menubar-tun-installing`, `--scene menubar-tun-blocked`, `--scene menubar-tun-mismatch` (`mb-tun-notice` present).
- **Resident lightweight audit:** run `"$V" resident-audit --run-id "$RUN_ID"` (or with `--release`).
- **Real macOS status item (isolated manual session):**
  - Foreground: `MEOWOO_DEV=1 MEOWOO_NO_SYSPROXY=1 MEOWOO_DATA_DIR=/tmp/meowoo-menubar-live MEOWOO_MIXED_PORT=17990 target/debug/meowoo &`
  - Background: `MEOWOO_DEV=1 MEOWOO_NO_SYSPROXY=1 MEOWOO_DATA_DIR=/tmp/meowoo-menubar-bg MEOWOO_MIXED_PORT=17991 target/debug/meowoo --background &`
  - With two test subscriptions, close the window, switch subscriptions and confirm that the active checkmark, usage and node lists follow the backend. Change the selected node in Rule and Global modes, then check the strategy groups under `节点` and the current exit. Confirm the window stays closed.
  - Verify the copied address and all three exported URLs use the actual port shown in the status line, including after an explicit port change. When another process holds the configured port at startup, the first line must show `端口 7890 已被占用` for port 7890. Both copy actions stay disabled until the core starts. With privacy on, inspect all submenus and the last exit result for raw names, domains and IPs.
  - With automatic exit checks off, open the menu and confirm there is no request. Request one check, verify repeat clicks are disabled while pending, then verify success and failure followed by retry.
  - Verify layer-25 `NSStatusItem` via `Quartz` (`CGWindowListCopyWindowInfo`), test left/right-click native `NSMenu`, `Cmd+W` (0 `meowoo-window` while `meowoo` + `meow` stay up), reopen via `打开 Meowoo`, and `退出 Meowoo` clean teardown (`meow.pid`, `controller.sock`, `ui.sock` removed).

- Simulate a successful subscription switch followed by a failed node-list request. Check that the new subscription has no shortcuts from the previous list and that new shortcuts only appear after a fresh snapshot arrives.

## Gotchas

- Automated `live-e2e` sets `MEOWOO_NO_TRAY=1` so CI does not pollute the host menu bar.
- The menu uses the latest resident accounting snapshot. Rate-only ticks do not recompute quota. Missing cycle data suppresses a daily estimate. Check the real status item for these actions because the headless preview has its own controls.
- Always pass `--crop menubar-flyout` on `--scene menubar*` scenes, and do not run `chrome-audit` on them (they have no window traffic lights).
- Never test against production `~/Library/Application Support/Meowoo` or kill unrelated processes.
