# Settings

Settings let a user configure appearance (`跟随系统` / `深色` / `浅色`), manage subscriptions (add, switch active, refresh, delete), toggle system proxy/TUN/LAN/login-item, edit mixed port, choose DNS mode (`Fake-IP` / `Redir-Host`), manage Meowoo application self-updates (`检查更新`, `重启并更新`, `前往下载`, `自动检查并后台准备更新`), pick core update channel (`稳定版` / `Alpha`), check core updates, and set log verbosity.

## Sub-features

- `settings-theme` switches appearance mode via `theme-跟随系统`, `theme-深色`, and `theme-浅色` (with `El::matched("settings-theme-active")` ring flight) under the unified Obsidian Slate / Cool Porcelain dual-mode palette (synced live with the topbar `tb-theme` toggle and menubar flyout), and switches native macOS window translucency via `set-window-material-seg` (`mat-solid` = `纯色` opaque default; `mat-glass` = `通透玻璃` enabling whole-window `SystemMaterial::Glass` / vibrancy fallback with calibrated four-tier obsidian/porcelain glass layers and persisted via `SaveSettings`).
- `settings-subscriptions` manages subscription rows (`sub-add-btn`, `sub-add-form`, `sub-add-error`, `sub-row-*`, `sub-use-*`, `sub-ref-*`, `sub-del-*`) with inline validation when submitting an empty source, renders unified subscription usage (`sub-usage-*` progress bar + bytes, plus `sub-est-*` `估算` badge for local-estimated subscriptions via `AppState::resolve_subscription_usage_view`, matching Overview, Menubar, and Stats), shows `sub-ref-*` (`更新`) on active remote subscriptions and active local-file profiles with a linked external source (`has_local_source: true`, filename-only `source_label` in UI/`settings.json`), while omitting `sub-ref-*` on active unlinked local snapshots (e.g. clipboard URI imports).
- `settings-network` toggles `set-sysproxy` (synchronized within 1 frame with toolbar `tb-sysproxy`, menubar flyout, and native tray via optimistic update), `set-tun` (synchronized with toolbar `tb-tun` and menubar `mb-tun-sw`), `set-lan`, edits `set-port-in` inside `set-port-row` with themed accent caret / `Cmd+A` selection highlight across dark/light themes and non-overlapping inline validation (`set-port-error`, zero `toast-card` occlusion at `960x640`, direct click/retype recovery).
- `settings-dns` manages `set-dns-card` with `set-dns-override` (`DNS 覆写`, default OFF = `Subscription` preserves sanitized subscription DNS & `hosts` and collapses override-only rows; ON = `Override` uses built-in DNS & ignores subscription `hosts`, revealing `dns-mode-fakeip`, `dns-mode-redir`, and `set-dns-upstream` presets starting with `https://223.5.5.5/dns-query` / `https://doh.pub/dns-query`) and `set-ipv6` (`IPv6`, default OFF). Dedicated scenes `settings-dns-override` and `settings-dns-override-light` expose the expanded card directly.
- `settings-tun-and-helper` renders all 5 `TunStatus` states (`Off`, `InstallingHelper`, `Running`, `BlockedByOther`, `HelperVersionMismatch`) on `set-tun-row` (`set-tun`, `set-tun-status-badge`, `set-tun-status-detail`) and toolbar `tb-tun-cluster` (`tb-tun`, `tb-tun-warn-dot`, `tb-tun-busy-dot`), and manages the macOS LaunchDaemon privileged helper on `set-helper-row` (`set-helper-badge`, `set-helper-status`, `set-helper-install`, `set-helper-repair`, `set-helper-uninstall`, `set-helper-busy`).
- `settings-sysproxy-takeover` surfaces `OtherApp` system proxy state proactively (`set-sysproxy-other-badge`, `set-sysproxy-other-status`, `tb-sysproxy-conflict-dot`), rolls optimistic toggles cleanly back to the backend's authoritative `SystemProxyState` on conflict or OS failure, and drives the Chinese takeover confirmation card (`sysproxy-takeover-card`, `sysproxy-takeover-confirm`, `sysproxy-takeover-cancel`, `sysproxy-takeover-close`) for active local proxies, remote proxies, and PAC Auto-Config.
- `settings-app-update` separates `应用（Meowoo）` from `代理内核（meow-rs）`, renders every `AppUpdateStatus` state (`app-update-row`, `app-check-update`, `app-update-busy`, `app-update-progress`, `app-restart-update`, `app-manual-download`, `app-retry-update`, `set-auto-app-update`), and shows the compact sidebar pill (`sb-app-update-pill`) only in `ReadyToRestart` and `ManualDownloadRequired`; clicking the pill opens Settings scrolled so `settings-app-update-section` is centred in view.
- `settings-core-and-logs` switches update channel (`ch-stable`, `ch-alpha`), checks updates (`core-check-update`), reveals/reloads config (`set-reveal-cfg`, `set-reload-cfg`), and sets log level (`set-lv-dbg`..`set-lv-err`).
- `settings-core-channel` clears the previous offer when changing channels and ignores late results from another channel.
- `settings-core-upgrade` renders the core update row (`core-update-row`) with the same row layout as the application update row: `meow-rs` title + version tag, a status subtitle, an inline progress element (`core-upgrade-progress`), and right-aligned actions. `core-check-update` stays permanently visible on the same row as `core-upgrade`; while an upgrade or rollback is in flight both are replaced by `core-upgrade-busy`. Byte progress uses a determinate bar when the release published a size and `core-upgrade-shimmer` when the total is unknown (`total_bytes == 0`) or the stage is not `Downloading`. Dedicated scenes: `settings-core-upgrade-downloading`, `settings-core-upgrade-unknown-size`, `settings-core-upgrade-verifying`, `settings-core-rollback`.

## How to get to it (user POV)

- Click `设置` (`nav-Settings`) in the left sidebar, press `Cmd+,`, or press `Cmd+8`.
- Click the compact sidebar update pill (`sb-app-update-pill`) when an app update is ready or requires manual download.
- Scroll the settings pane to reach Network, DNS, Application Updates, Core Updates, and Logging sections.

## Driving it with verify-meowoo

Preconditions:

- `verify-meowoo.sh doctor` reports `READY`.
- Scratch directory `/tmp/meowoo-verify-$RUN_ID` exists.

- **Capture baseline Settings page.** Run `.agents/skills/verify-meowoo/scripts/verify-meowoo.sh drive --run-id "$RUN_ID" --feature settings --scene settings --label before-settings --chrome`. Assert `page-Settings`, `theme-深色`, `theme-浅色`, `mat-solid`, `mat-glass`, `sub-add-btn`, `set-port-in`, `app-update-row`, `app-check-update`, `set-auto-app-update`, and `ch-stable` are present.
- **Switch window material (`纯色` ↔ `通透玻璃`).** Tap `mat-glass` then `mat-solid` (settling ~0.5s each) to verify `sidebar-material-veil` mounts/unmounts cleanly with zero overlap at `960x640` and `1280x820`, and confirm `WindowMaterial::Glass` persists through `UiCommand::SaveSettings`.
- **Switch to Light theme and Alpha channel.** Write `/tmp/meowoo-verify-$RUN_ID/settings-toggle.json` containing `[{"t": 0.1, "type": "tap", "key": "theme-浅色"}, {"t": 0.3, "type": "tap", "key": "ch-alpha"}, {"t": 0.9, "type": "mark", "name": "end"}]` and run `.agents/skills/verify-meowoo/scripts/verify-meowoo.sh drive --run-id "$RUN_ID" --feature settings --scene settings --label after-light-alpha --script "/tmp/meowoo-verify-$RUN_ID/settings-toggle.json" --at mark:end`. Inspect `after-light-alpha.png` to confirm the light palette settled completely and `Alpha` is selected.
- **Verify DNS override, IPv6 toggle, and collapsed vs expanded DNS card (dark/light, 960x640 & 1280x820).**
  - Write `/tmp/meowoo-verify-$RUN_ID/scroll-dns.json` containing `[{"t": 0.05, "type": "wheel", "x": 640, "y": 400, "dy": -520}, {"t": 0.35, "type": "mark", "name": "end"}]`.
  - Drive `--scene settings`, `--scene settings-light`, `--scene settings-dns-override`, and `--scene settings-dns-override-light` at both `--size 960x640` and `--size 1280x820` with `--script "/tmp/meowoo-verify-$RUN_ID/scroll-dns.json" --at mark:end --chrome`.
  - Assert `set-dns-override` and `set-ipv6` are present in all scenes, `dns-mode-fakeip` / `dns-mode-redir` / `set-dns-upstream` are **absent** in `settings` / `settings-light` (collapsed `Subscription` default) and **present** in `settings-dns-override` / `settings-dns-override-light` (expanded `Override`).
  - Write `/tmp/meowoo-verify-$RUN_ID/toggle-dns-override.json` containing `[{"t": 0.05, "type": "wheel", "x": 640, "y": 400, "dy": -520}, {"t": 0.25, "type": "tap", "key": "set-dns-override"}, {"t": 0.45, "type": "tap", "key": "set-ipv6"}, {"t": 0.80, "type": "mark", "name": "end"}]` and drive `--scene settings` to confirm live expand of `dns-mode-fakeip` / `dns-mode-redir` / `set-dns-upstream` and visually inspect every PNG for zero overlap or clipping.
- **Verify Application Self-Update scenes (dark/light, 960x640 & 1280x820, all states & sidebar pill).**
  - Write `/tmp/meowoo-verify-$RUN_ID/scroll-settings.json` containing `[{"t": 0.05, "type": "wheel", "x": 640, "y": 400, "dy": -720}, {"t": 0.35, "type": "mark", "name": "end"}]` to scroll the Application and Core sections into the viewport.
  - Drive `--scene settings-update-checking`, `--scene settings-update-downloading`, `--scene settings-update-ready` (`1280x820` & `960x640`), `--scene settings-update-ready-light` (`960x640`), `--scene settings-update-manual`, and `--scene settings-update-failed` with `--script "/tmp/meowoo-verify-$RUN_ID/scroll-settings.json" --at mark:end --chrome`.
  - Assert `app-update-busy` in checking/downloading, `app-update-progress` in downloading, `app-restart-update` and `sb-app-update-pill` in ready, `app-manual-download` and `sb-app-update-pill` in manual, and `app-retry-update` (with `sb-app-update-pill` absent) in failed. Visually inspect every PNG to confirm clear separation of `应用（Meowoo）` vs `代理内核（meow-rs）` with zero overlap or clipping.
- **Verify OtherApp conflict & takeover confirmation (dark/light, 960x640 & 1280x820, PAC).**
  - Run `.agents/skills/verify-meowoo/scripts/verify-meowoo.sh drive --run-id "$RUN_ID" --feature settings --scene settings-other-app --label other-app-dark --size 1280x820 --chrome` and `--scene settings-other-app-light --label other-app-light --size 960x640 --chrome`. Assert `set-sysproxy-other-badge`, `set-sysproxy-other-status`, and `tb-sysproxy-conflict-dot` are present.
  - Run `.agents/skills/verify-meowoo/scripts/verify-meowoo.sh drive --run-id "$RUN_ID" --feature settings --scene settings-takeover --label takeover-before --size 960x640 --chrome` and `--scene settings-takeover-light --label takeover-light --size 1280x820 --chrome`, plus `--scene settings-takeover-pac --label takeover-pac --size 1280x820 --chrome`. Assert `sysproxy-takeover-card`, `sysproxy-takeover-confirm`, and `sysproxy-takeover-cancel` are present, and visually inspect the PNGs to confirm clear Chinese copy distinguishing macOS's system proxy target from Meowoo's listening port with zero raw English errors or clipping.
  - Write `/tmp/meowoo-verify-$RUN_ID/settings-takeover-confirm.json` containing `[{"t": 0.1, "type": "tap", "key": "sysproxy-takeover-confirm"}, {"t": 1.2, "type": "mark", "name": "end"}]` and run `.agents/skills/verify-meowoo/scripts/verify-meowoo.sh drive --run-id "$RUN_ID" --feature settings --scene settings-takeover --label takeover-after-confirm --script "/tmp/meowoo-verify-$RUN_ID/settings-takeover-confirm.json" --at mark:end`. Assert `sysproxy-takeover-card` is absent afterwards.
- **Verify optimistic 1-frame system proxy toggle & motion-audit across Toolbar and Settings.**
  - Write `/tmp/meowoo-verify-$RUN_ID/settings-sysproxy-toggle.json` containing `[{"t": 0.05, "type": "tap", "key": "tb-sysproxy"}, {"t": 0.35, "type": "mark", "name": "toggled_off"}, {"t": 0.45, "type": "tap", "key": "set-sysproxy"}, {"t": 0.85, "type": "mark", "name": "toggled_on"}]`.
  - Run `.agents/skills/verify-meowoo/scripts/verify-meowoo.sh drive --run-id "$RUN_ID" --feature settings --scene settings --label sysproxy-off --script "/tmp/meowoo-verify-$RUN_ID/settings-sysproxy-toggle.json" --at mark:toggled_off --chrome` and `--label sysproxy-on --at mark:toggled_on --chrome`. Inspect both PNGs to confirm `tb-sysproxy` and `set-sysproxy` stay visually synchronized immediately on each tap.
  - Run `.agents/skills/verify-meowoo/scripts/verify-meowoo.sh motion-audit --run-id "$RUN_ID" --feature settings --scene settings --script "/tmp/meowoo-verify-$RUN_ID/settings-sysproxy-toggle.json" --frames 60` and confirm `at-rest frames 0` (zero idle redraws).
- **Verify TUN & Privileged Helper scenes (dark/light, 960x640 & 1280x820, all 5 `TunStatus` states).**
  - Write `/tmp/meowoo-verify-$RUN_ID/scroll-network.json` containing `[{"t": 0.05, "type": "wheel", "x": 640, "y": 400, "dy": -240}, {"t": 0.35, "type": "mark", "name": "end"}]` to center the Network / TUN / Privileged Helper rows.
  - Drive `--scene settings-tun-running` (`1280x820` & `960x640`), `--scene settings-tun-running-light` (`960x640`), `--scene settings-tun-installing`, `--scene settings-tun-blocked`, `--scene settings-tun-mismatch` (`1280x820`), and `--scene settings-tun-mismatch-light` (`960x640`) with `--script "/tmp/meowoo-verify-$RUN_ID/scroll-network.json" --at mark:end --chrome`.
  - Assert `set-tun-row`, `set-helper-row`, `tb-tun`, and state-specific controls (`set-helper-uninstall` with no toolbar TUN dot in running; `set-helper-busy` + `tb-tun-busy-dot` in installing; `set-helper-uninstall` + `tb-tun-warn-dot` in blocked; `set-helper-repair` + `set-helper-uninstall` + `tb-tun-warn-dot` in mismatch; `set-tun-status-badge` in all non-Off states). Visually inspect every PNG to confirm zero overlap, truncation, or overflow.
- **Verify `960x640` invalid port inline validation & direct recovery (out-of-range + non-numeric, zero overlap with `set-port-in`).**
  - Write `/tmp/meowoo-verify-$RUN_ID/settings-port-validation.json` containing:
    ```json
    [
      {"t": 0.05, "type": "wheel", "x": 640, "y": 400, "dy": -340},
      {"t": 0.25, "type": "tap", "key": "set-port-in"},
      {"t": 0.30, "type": "key", "name": "a", "cmd": true},
      {"t": 0.35, "type": "type", "text": "80"},
      {"t": 0.65, "type": "key", "name": "Enter"},
      {"t": 0.80, "type": "mark", "name": "err_range"},
      {"t": 0.90, "type": "tap", "key": "set-port-in"},
      {"t": 0.95, "type": "key", "name": "a", "cmd": true},
      {"t": 1.00, "type": "type", "text": "abc"},
      {"t": 1.35, "type": "key", "name": "Enter"},
      {"t": 1.50, "type": "mark", "name": "err_nonnumeric"},
      {"t": 1.60, "type": "tap", "key": "set-port-in"},
      {"t": 1.65, "type": "key", "name": "a", "cmd": true},
      {"t": 1.70, "type": "type", "text": "18080"},
      {"t": 2.20, "type": "key", "name": "Enter"},
      {"t": 2.35, "type": "mark", "name": "recovered"}
    ]
    ```
  - Drive all three marks at `--size 960x640 --chrome` against `--scene settings` (`--label port-err-range --at mark:err_range`, `--label port-err-nonnumeric --at mark:err_nonnumeric`, `--label port-recovered --at mark:recovered`).
  - Assert `set-port-error` and `set-port-in` are present while `toast-card` is absent in both error marks, confirm `set-port-error` and `set-port-in` bounds have zero intersection area in `.tree.json`, and assert `set-port-error` is absent and `set-port-in` shows `18080` at `mark:recovered`. Visually inspect all three PNGs.
- **Verify light-mode `set-port-in` caret & `Cmd+A` selection visibility (`--crop set-port-in`).**
  - Write `/tmp/meowoo-verify-$RUN_ID/settings-light-port-caret.json` scrolling down (`wheel dy: -340`), tapping `set-port-in` (`mark:focused`), then pressing `{"type": "key", "name": "a", "cmd": true}` (`mark:selected`).
  - Drive `--scene settings-light` with `--crop set-port-in` at both `mark:focused` and `mark:selected`, and visually inspect both cropped PNGs to confirm the theme accent caret and translucent accent selection highlight remain clearly visible against white `field_bg`.
- **Verify real isolated settings path, live port, and linked local-file reload.**
  - Run `.agents/skills/verify-meowoo/scripts/verify-meowoo.sh live-e2e --run-id "$RUN_ID"` and inspect `target/verify-proof/$RUN_ID/live-e2e/live-settings.png` and `live-settings.tree.json` to confirm the isolated `MEOWOO_DATA_DIR` config path and real running core status (`内核运行中`) appear in Settings.
  - To prove linked local YAML sync end to end in the same isolated `RUN_ID`, import a temporary external YAML file via `sub-add-btn` -> `sub-name-in` / `sub-url-in` -> `sub-save`, confirm `nav-Proxies` renders V1 nodes and `sub-ref-local-*` appears in Settings, edit the external YAML to V2 and tap `set-reload-cfg` (or `sub-ref-local-*`) to confirm V2 replaces V1, then corrupt or delete the external YAML and tap `set-reload-cfg` to verify the Chinese rollback toast (`本地配置校验失败（已保留旧配置）` / `本地源文件不存在（已保留旧配置）`) while V2 stays active and `内核运行中`.

- **Verify core upgrade row states (dark/light, 960x640 & 1280x820, progress & permanent check button).**
  - Reuse `/tmp/meowoo-verify-$RUN_ID/scroll-settings.json` (`wheel dy: -720`) so the Core section is in view.
  - Drive `--scene settings-core-upgrade-downloading`, `--scene settings-core-upgrade-unknown-size`, `--scene settings-core-upgrade-verifying`, and `--scene settings-core-rollback` with `--script "/tmp/meowoo-verify-$RUN_ID/scroll-settings.json" --at mark:end --chrome`.
  - Assert `core-update-row` and `core-upgrade-progress` in all four; `core-upgrade-shimmer` present in unknown-size/verifying/rollback and **absent** in downloading (determinate bar); `core-upgrade-busy` present and both `core-check-update` / `core-upgrade` absent while busy. Visually inspect every PNG for zero overlap or clipping.
  - Drive `--scene settings` and assert `core-check-update` is present with no `core-upgrade` before a check, then confirm after `CheckCoreUpdate` reports a newer version that `core-check-update` and `core-upgrade` are both present on `core-update-row` and inside the card bounds.
  - Run `cargo test -p meowoo-ui changing_core_channel_hides_old_upgrade_and_ignores_late_results`. It taps `ch-alpha` after a stable offer and verifies that a delayed stable result cannot enable `core-upgrade` or interrupt the new check.

## Gotchas

- Theme transitions crossfade smoothly over ~0.4s; leave at least `0.6s` between clicking `theme-浅色` / `theme-深色` and `mark:end` so screenshots capture the settled palette instead of mid-fade gray.
- Because `应用（Meowoo）` sits directly above `代理内核（meow-rs）` below the DNS section, scroll the Settings pane (`wheel dy: -720`) before capturing cropped or visual screenshots of `app-update-row`, and scroll `dy: -360` for `set-tun-row` / `set-helper-row`.
- Never toggle `set-sysproxy`, `set-tun`, `set-helper-install`, or `set-helper-uninstall` against a live non-isolated user session; dev/headless runs block host `/Library/LaunchDaemons` and `/var/run/meowoo-helper.sock` by default unless explicitly pointed at a temporary `MEOWOO_HELPER_SOCKET`, `MEOWOO_LIVE_HEADLESS=1` automatically isolates host macOS system proxy via `InMemorySystemProxy`, and manual `MEOWOO_DEV=1` / custom `MEOWOO_DATA_DIR` runs can opt into the same system-proxy isolation via `MEOWOO_NO_SYSPROXY=1`.
