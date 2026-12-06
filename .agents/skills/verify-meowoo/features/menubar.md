# Menubar icon & floating popover

Meowoo runs a persistent macOS menu bar status item (`NSStatusItem`, monochrome template `M` + two-line real-time upload/download readout when active; dimmed `M` without rates when off) paired with a standalone non-activating floating popover (`menubar-popover`) and a native right-click context menu.

The legacy in-window preview button (`tb-menubar-toggle`) has been removed from the main toolbar.

## Sub-features

- `menubar-status-item` shows a monochrome template `M` + stacked right-aligned `↑`/`↓` compact rates while taking over traffic, and dims to `M` only (~55% alpha) when traffic is not taken over.
- `menubar-toggles` shows and toggles `mb-sysproxy` (`mb-sysproxy-sw`) and `mb-tun` (`mb-tun-sw`) with instant 1-frame optimistic feedback synchronized with the main window and native tray, reflecting enabled (`menubar`, `menubar-tun-running`, `menubar-tun-running-light`), disabled (`menubar-off`), TUN helper states (`menubar-tun-installing`, `menubar-tun-blocked`, `menubar-tun-mismatch` with `mb-tun-notice`), external-app conflict (`menubar-other-app` / `menubar-other-app-light` with `mb-sysproxy-other-notice`), and inline takeover confirmation (`menubar-takeover` / `menubar-takeover-light` with `mb-sysproxy-takeover`, `mb-sysproxy-takeover-confirm`, `mb-sysproxy-takeover-cancel`) states.
- `menubar-modes` switches outbound routing mode via `mb-mode-rule`, `mb-mode-global`, and `mb-mode-direct` with an independently scoped sliding indicator (`menubar:mode-seg/seg-indicator`, isolated from main toolbar `main:mode-seg`) on `theme::motion::CONTROL`.
- `menubar-glass-material` backs `FlyoutSurface::NativePopover` with `SystemMaterial::Glass` (`NSGlassEffectView` on macOS 26+ with automatic `SystemMaterial::Popover` fallback on older macOS / `RUNE_SYSTEM_MATERIAL=legacy`) and `continuous_corners`, while keeping `FlyoutSurface::ScenePreview` opaque in both Catppuccin Mocha and Latte themes for high-contrast readability.
- `menubar-nodes` selects quick nodes (`mb-node-自动选择`, `mb-node-东京 03`, etc.) or jumps to all nodes (`mb-all-nodes`).
- `menubar-window-actions` opens the main window (`mb-open-main` / `mb-open-win`), opens Settings (`mb-open-settings` / `mb-sub-item`), renders unified subscription usage (`mb-sub-usage`, `mb-sub-quota`, and `mb-sub-est-badge` for local estimation via `AppState::resolve_subscription_usage_view`, matching Overview, Settings, and Stats across `menubar`, `menubar-usage-estimate`, and `menubar-usage-estimate-light`), triggers app update restart/download (`mb-app-update` in `menubar-update-ready` and `menubar-update-manual`), or quits (`mb-quit`).
- `menubar-context-menu` opens on right-click with checkable `系统代理` / `TUN 模式`, separator, dynamic application update item (`检查应用更新…` / `重启更新 Meowoo vX.Y.Z` / `下载新版本 vX.Y.Z…`), `打开 Meowoo`, and `退出 Meowoo`.
- `menubar-dock-lifecycle` hides the Dock icon and releases the main window's `NSWindow`, `CAMetalLayer` swapchain, and `Arc<Gpu>` (`release_gpu_when_closed()`) when closing the main window (`Cmd+W` / red close button), clearing and `shrink_to_fit()`-ing transient buffers (connections, logs, DNS records) while preserving page selection, scroll position, and input drafts across reopen; restores the Dock icon on reopen.
- `menubar-popover-gpu-release` runs the popover as a non-activating panel (`nonactivating_panel(true).corner_radius(14.0).shadow(true).level(25)` + `.fit_content_height().windowless().keep_running().release_gpu_when_closed()`) instead of `launcher_panel()`, sends a trimmed `popover_snapshot()` (excluding connections, logs, rules, and DNS tables), pre-measures first-open natural height (`measure_popover_height`) to prevent first-open clipping, and clears the popover snapshot + releases GPU resources on dismiss (`hide_and_clear_popover`).
- `menubar-background-launch` starts silently with `--background` (accessory mode, no Dock icon, no main window), installs the native tray, starts `meow` core, reports initial `SetUiVisibility { main_visible: false, popover_visible: false }` on first resume, and stops the 250 ms `on_poll` timer while both windows are hidden and no auto-dismissing toast is active.

## How to get to it (user POV)

- Left-click the Meowoo status bar icon in the macOS menu bar to open or dismiss the floating popover directly beneath it.
- Right-click the Meowoo status bar icon to open the native macOS context menu.
- Press `Escape` or click outside to dismiss the popover; press `Cmd+O` to open Overview, `Cmd+,` to open Settings, or `Cmd+Q` to quit.

## Driving it headlessly with verify-meowoo

Preconditions:

- `verify-meowoo.sh doctor` reports `READY`.
- Scratch directory `/tmp/meowoo-verify-$RUN_ID` exists.

1. **Assert main toolbar has no legacy preview toggle.** Run:
   - `.agents/skills/verify-meowoo/scripts/verify-meowoo.sh drive --run-id "$RUN_ID" --feature menubar --scene overview --label overview-no-toggle`
   - `.agents/skills/verify-meowoo/scripts/verify-meowoo.sh assert-key "target/verify-proof/$RUN_ID/menubar/overview-no-toggle.tree.json" --present page-Overview --present tb-theme --absent tb-menubar-toggle --absent menubar-flyout`
2. **Capture active, light, multi-pastel, and off states.** Run:
   - `.agents/skills/verify-meowoo/scripts/verify-meowoo.sh drive --run-id "$RUN_ID" --feature menubar --scene menubar --label menubar-dark --crop menubar-flyout`
   - `.agents/skills/verify-meowoo/scripts/verify-meowoo.sh drive --run-id "$RUN_ID" --feature menubar --scene menubar-light --label menubar-light --crop menubar-flyout`
   - `.agents/skills/verify-meowoo/scripts/verify-meowoo.sh drive --run-id "$RUN_ID" --feature menubar --scene menubar-off --label menubar-off --crop menubar-flyout`
   - Local-estimated subscription usage in flyout (dark & light): drive `--scene menubar-usage-estimate --label menubar-usage-estimate --crop menubar-flyout` and `--scene menubar-usage-estimate-light --label menubar-usage-estimate-light --crop menubar-flyout`. Assert `mb-sub-item`, `mb-sub-usage`, `mb-sub-est-badge`, and `mb-sub-quota` are present and match Overview/Settings/Stats usage values.
   - Multi-pastel menubar presets (dark & light): drive `--scene menubar-aurora`, `--scene menubar-aurora-light`, `--scene menubar-cloud-iris`, `--scene menubar-cloud-iris-light`, `--scene menubar-pastel-porcelain`, and `--scene menubar-pastel-porcelain-light` with `--crop menubar-flyout` and visually inspect every PNG.
3. **Assert flyout keys.** Run `.agents/skills/verify-meowoo/scripts/verify-meowoo.sh assert-key "target/verify-proof/$RUN_ID/menubar/menubar-dark.tree.json" --present menubar-flyout --present mb-sysproxy-sw --present mb-tun-sw --present mb-mode-rule --present mb-open-main --present mb-quit`.
4. **Switch outbound mode and optimistically toggle system proxy inside flyout.**
   - Write `/tmp/meowoo-verify-$RUN_ID/mb-global.json` containing `[{"t": 0.1, "type": "tap", "key": "mb-mode-global"}, {"t": 0.35, "type": "mark", "name": "end"}]` and run `.agents/skills/verify-meowoo/scripts/verify-meowoo.sh drive --run-id "$RUN_ID" --feature menubar --scene menubar --label after-mode-global --crop menubar-flyout --script "/tmp/meowoo-verify-$RUN_ID/mb-global.json" --at mark:end`. Visually inspect `after-mode-global.png` vs `menubar-dark.png` to confirm `全局` becomes active.
   - Write `/tmp/meowoo-verify-$RUN_ID/mb-sysproxy-toggle.json` containing `[{"t": 0.05, "type": "tap", "key": "mb-sysproxy-sw"}, {"t": 0.4, "type": "mark", "name": "end"}]` and run `.agents/skills/verify-meowoo/scripts/verify-meowoo.sh drive --run-id "$RUN_ID" --feature menubar --scene menubar --label after-sysproxy-off --crop menubar-flyout --script "/tmp/meowoo-verify-$RUN_ID/mb-sysproxy-toggle.json" --at mark:end`, plus `motion-audit --run-id "$RUN_ID" --feature menubar --scene menubar --script "/tmp/meowoo-verify-$RUN_ID/mb-sysproxy-toggle.json" --frames 48`. Visually inspect `after-sysproxy-off.png` to confirm the flyout switches immediately to the compact off layout (`未接管流量 · 代理已关闭`).
5. **Verify OtherApp conflict & inline takeover confirmation inside flyout (dark & light).**
   - Run `.agents/skills/verify-meowoo/scripts/verify-meowoo.sh drive --run-id "$RUN_ID" --feature menubar --scene menubar-other-app --label menubar-other-dark --crop menubar-flyout` and `--scene menubar-other-app-light --label menubar-other-light --crop menubar-flyout`. Assert `mb-sysproxy-other-notice` is present and visually inspect the PNGs to confirm clear Chinese annotation inside the 340pt card without truncation or overflow.
   - Run `.agents/skills/verify-meowoo/scripts/verify-meowoo.sh drive --run-id "$RUN_ID" --feature menubar --scene menubar-takeover --label menubar-takeover-dark --crop menubar-flyout` and `--scene menubar-takeover-light --label menubar-takeover-light --crop menubar-flyout`. Assert `mb-sysproxy-takeover`, `mb-sysproxy-takeover-confirm`, and `mb-sysproxy-takeover-cancel` are present.
   - Write `/tmp/meowoo-verify-$RUN_ID/mb-takeover-cancel.json` containing `[{"t": 0.1, "type": "tap", "key": "mb-sysproxy-takeover-cancel"}, {"t": 1.2, "type": "mark", "name": "end"}]` and drive `--scene menubar-takeover --label menubar-takeover-after-cancel --crop menubar-flyout --script "/tmp/meowoo-verify-$RUN_ID/mb-takeover-cancel.json" --at mark:end`; assert `mb-sysproxy-takeover` is absent.
6. **Verify application update footer row (`menubar-update-ready` & `menubar-update-manual`).**
   - Run `.agents/skills/verify-meowoo/scripts/verify-meowoo.sh drive --run-id "$RUN_ID" --feature menubar --scene menubar-update-ready --label menubar-update-ready --crop menubar-flyout` and `--scene menubar-update-manual --label menubar-update-manual --crop menubar-flyout`.
   - Assert `mb-app-update` is present in both scenes and absent in baseline `menubar`, and visually inspect both cropped PNGs to confirm clean fit within the 340pt card.
7. **Verify TUN & helper states inside flyout (dark & light).**
   - Run `.agents/skills/verify-meowoo/scripts/verify-meowoo.sh drive --run-id "$RUN_ID" --feature menubar --scene menubar-tun-running --label menubar-tun-running --crop menubar-flyout`, `--scene menubar-tun-running-light --label menubar-tun-running-light --crop menubar-flyout`, `--scene menubar-tun-installing --label menubar-tun-installing --crop menubar-flyout`, `--scene menubar-tun-blocked --label menubar-tun-blocked --crop menubar-flyout`, and `--scene menubar-tun-mismatch --label menubar-tun-mismatch --crop menubar-flyout`.
   - Assert `mb-tun-notice` is absent in `menubar-tun-running*` (where TUN activates the live speed/sparkline hero even with system proxy off) and present in `menubar-tun-installing`, `menubar-tun-blocked`, and `menubar-tun-mismatch`. Visually inspect every cropped PNG for clean fit inside the 340pt card.

## Verifying the real macOS system menu bar (isolated live session)

Never use production `~/Library/Application Support/Meowoo` or kill unrelated processes. Always isolate with `MEOWOO_DEV=1` and a disposable `MEOWOO_DATA_DIR`:

1. **Launch isolated foreground instance:**
   ```bash
   MEOWOO_DEV=1 MEOWOO_NO_SYSPROXY=1 MEOWOO_DATA_DIR=/tmp/meowoo-menubar-live MEOWOO_MIXED_PORT=17990 target/debug/meowoo &
   ```
   (`MEOWOO_NO_SYSPROXY=1` prevents host `scutil`/`networksetup` side effects during manual menubar checks; use `MEOWOO_DEMO=1` to inspect the active `M` + 2-line speed state without starting a core.)
2. **Probe live `NSStatusItem` via `Quartz` (`uv run`)**: query `CGWindowListCopyWindowInfo` for `kCGWindowOwnerPID == <pid>` and confirm a status-bar-level (`kCGWindowLayer == 25`) window exists at the top of the screen, plus `meow.pid` / `controller.sock` inside `/tmp/meowoo-menubar-live`.
3. **Drive real menu bar interactions (Option 1A unified native `NSMenu`)**:
   - Left-click OR right-click the status item: confirm the unified native macOS `NSMenu` opens immediately with the read-only status summary line, `系统代理` / `TUN 模式` checkmarks, `出站模式` submenu (`规则模式` / `全局模式` / `直连模式`), `策略组` dynamic proxy node submenu, app update action, `打开 Meowoo`, and `退出 Meowoo`.
   - Close main window (`Cmd+W` or red close button): confirm `meowoo-window` exits cleanly (`pgrep -x meowoo-window` == 0), Dock icon disappears, and both the resident `meowoo` status item and `meow` proxy core remain alive.
   - Reopen via native menu (`打开 Meowoo`) or launching `meowoo` again (forwarded via `ui.sock`): confirm `meowoo-window` launches within 300 ms, hydrates live state immediately, and shows total elapsed core uptime.
4. **Verify resident memory & idle CPU (`footprint -p <pid>` / `ps`)**:
   - Build release (`./scripts/package-macos.sh --no-install`) and check `otool -L target/release/meowoo` links zero `Metal` / `QuartzCore` / `AVFoundation` / `IOSurface`.
   - After closing `meowoo-window` and settling 3 seconds: confirm `pgrep -x meowoo-window` == 0, resident `meowoo` `phys_footprint` ≤ 20 MB, and idle CPU ≤ 0.2%.
5. **Verify `--background` silent launch:**
   ```bash
   MEOWOO_DEV=1 MEOWOO_NO_SYSPROXY=1 MEOWOO_DATA_DIR=/tmp/meowoo-menubar-bg MEOWOO_MIXED_PORT=17991 target/debug/meowoo --background &
   ```
   Confirm zero `meowoo-window`, AppKit `Accessory` policy (no Dock icon), active `NSStatusItem` in the menu bar, `ui.sock` listening, and live `meow` core running inside `/tmp/meowoo-menubar-bg`.
6. **Verify clean quit teardown:** trigger Quit (`Cmd+Q` inside `meowoo-window` [Option 2B] or native menu `退出 Meowoo`) and confirm `meowoo`, `meowoo-window`, `meow`, `meow.pid`, `controller.sock`, `ui.sock`, and `NSStatusItem` are all gone. Remove temporary data directories afterwards.

## Gotchas

- Automated `live-e2e` runs set `MEOWOO_NO_TRAY=1` on the resident `meowoo` daemon so CI never pollutes the host menu bar.
- Use `--crop menubar-flyout` for headless `menubar*` scenes so screenshots focus cleanly on the popover card instead of empty canvas around it.
- Because `menubar*` scenes do not render the desktop window sidebar/chrome, do not run `chrome-audit` on `menubar*` scenes.
