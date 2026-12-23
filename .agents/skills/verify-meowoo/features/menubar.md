# Menubar native menu & headless preview

In production, the resident `meowoo` daemon hosts a macOS `NSStatusItem` (monochrome `M` + two-line live upload/download rates when taking over traffic; dimmed `M` when off) paired with a pure native `NSMenu` (left- and right-click) via `crates/meowoo-tray`. `crates/meowoo-ui/src/menubar.rs` is headless-only (`--scene menubar*` visual preview cards) and is never spawned as a live Rune popover.

## Sub-features

- `menubar-rate-refresh`: keeps speed-only updates independent of the full app state and retains pending menu changes when updates coalesce (`cargo test -p meowoo --bin meowoo rate_refresh_skips_menu_work_and_preserves_queued_checks`).
- `menubar-status-item`: monochrome `M` + stacked `↑`/`↓` rates during traffic takeover (kept alive over `/traffic`-only stream while main window is closed); dimmed `M` without rates when off (hibernated).
- `menubar-native-menu`: unified left/right-click native `NSMenu` with status summary, checkable `系统代理` / `TUN 模式`, `出站模式` submenu, dynamic `策略组` node submenu, app update action, `打开 Meowoo`, and `退出 Meowoo`.
- `menubar-window-lifecycle`: `打开 Meowoo` (or relaunching `meowoo`) spawns/focuses `meowoo-window`; `Cmd+W` exits `meowoo-window` cleanly while resident `meowoo` and `meow` stay running; `Cmd+Q` or `退出 Meowoo` shuts down both binaries and `meow`.
- `menubar-background-launch`: `meowoo --background` (or `MEOWOO_NO_WINDOW=1`) starts silently as an `Accessory` process with `NSStatusItem` and `ui.sock`, no Dock icon, and zero `meowoo-window`.
- `menubar-preview-cards`: headless `--scene menubar*` scenes cover active/light/off, local usage estimate, TUN/helper states, external-app conflict & inline takeover confirmation, and app update footers.

## How to get to it (user POV)

- Left-click or right-click the Meowoo icon in the macOS menu bar to open the native `NSMenu`.
- With the window closed, apply a ready update from the menu. The app should return in the background without raising a window. With a window open it should return to its last page. Run `cargo test -p meowoo --test ipc_runtime update_window_opens` and `cargo test -p meowoo --bin meowoo relaunch_restores` for the isolated checks.
- During an app update the status line shows recovery or the specific port it is waiting for. The two proxy controls display `恢复中` until confirmed. A core update shows its current stage and keeps the app restart action disabled until it finishes.
- Choose `打开 Meowoo` to open/focus the main window; press `Cmd+W` to close the window while keeping the proxy running; press `Cmd+Q` or choose `退出 Meowoo` to quit completely.

## Driving it with verify-meowoo

- Run `cargo test -p meowoo-tray tray_distinguishes_update_recovery_from_core_upgrade`. Check the port, disabled actions, observed proxy and TUN checkmarks, and the transition back to the running summary.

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
  - Verify layer-25 `NSStatusItem` via `Quartz` (`CGWindowListCopyWindowInfo`), test left/right-click native `NSMenu`, `Cmd+W` (0 `meowoo-window` while `meowoo` + `meow` stay up), reopen via `打开 Meowoo`, and `退出 Meowoo` clean teardown (`meow.pid`, `controller.sock`, `ui.sock` removed).

## Gotchas

- Automated `live-e2e` sets `MEOWOO_NO_TRAY=1` so CI does not pollute the host menu bar.
- Always pass `--crop menubar-flyout` on `--scene menubar*` scenes, and do not run `chrome-audit` on them (they have no window traffic lights).
- Never test against production `~/Library/Application Support/Meowoo` or kill unrelated processes.
