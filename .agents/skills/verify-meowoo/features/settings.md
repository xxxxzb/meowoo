# Settings

Settings let a user configure appearance and window material, manage subscriptions, toggle system proxy/TUN/LAN/login-item, edit mixed port, toggle DNS override and IPv6, manage Meowoo app self-updates and `meow-rs` core updates, and set log level.

## Sub-features

- `settings-theme`: appearance (`theme-跟随系统`, `theme-深色`, `theme-浅色`) and window material (`mat-solid`, `mat-glass`).
- `settings-subscriptions`: subscription CRUD (`sub-add-btn`, `sub-add-form`, `sub-add-error`, `sub-row-*`, `sub-use-*`, `sub-ref-*`, `sub-edit-*`, `sub-edit-form`, `sub-edit-name-in`, `sub-edit-url-in`, `sub-edit-save`, `sub-edit-cancel`, `sub-edit-error`, `sub-del-*`) with usage bars (`sub-usage-*`, `sub-est-*`); `sub-ref-*` appears for remote and linked local-file profiles and is omitted for unlinked snapshots.
- `settings-network`: `set-sysproxy` (optimistic 1-frame sync with `tb-sysproxy`), `set-sysproxy-bypass-row` (`set-sysproxy-bypass-count`, `set-sysproxy-bypass-summary` noting default `/etc/hosts` precedence, `set-sysproxy-bypass-edit`, inline `set-sysproxy-bypass-form` with `set-sysproxy-bypass-in`, `set-sysproxy-bypass-error`, `set-sysproxy-bypass-reset`, `set-sysproxy-bypass-cancel`, `set-sysproxy-bypass-save`), `set-tun`, `set-lan`, and `set-port-in` with non-overlapping inline validation (`set-port-error`, no `toast-card` occlusion at `960x640`).
- `settings-dns`: `set-dns-override` (default OFF preserves subscription DNS & `hosts`; ON reveals `dns-mode-fakeip`, `dns-mode-redir`, `set-dns-upstream`) and `set-ipv6` (default OFF).
- `settings-tun-and-helper`: `set-tun-row` (`set-tun`, `set-tun-status-badge`, `set-tun-status-detail`) and `set-helper-row` (`set-helper-install`, `set-helper-repair`, `set-helper-uninstall`, `set-helper-busy`) across all 5 `TunStatus` states.
- `settings-sysproxy-takeover`: surfaces `OtherApp` conflicts (`set-sysproxy-other-badge`, `set-sysproxy-other-status`, `tb-sysproxy-conflict-dot`) and drives the Chinese takeover modal (`sysproxy-takeover-card`, `sysproxy-takeover-confirm`, `sysproxy-takeover-cancel`) for local/remote/PAC proxies.
- `settings-app-update`: unified `应用与内核` card (`set-app-update-card`, `settings-app-update-section`, no separate `set-core-card`) housing `app-update-row` (`app-check-update`, `app-update-busy`, `app-update-progress`, `app-update-shimmer` for unknown-size downloads, `app-restart-update`, `app-manual-download`, `app-retry-update`, `set-auto-app-update`) and sidebar pill `sb-app-update-pill` (shown only in `ReadyToRestart` / `ManualDownloadRequired`, scrolling directly to `app-update-row`).
- `settings-core-and-logs`: `meow-rs` core update row (`core-update-row`) inside `set-app-update-card` reusing app-update status styles (`当前已是最新正式版` / `当前已是最新 Alpha 版` in `good_ink` for `Supported` & `UnverifiedHigher`, amber `未验证版本` title pill when `UnverifiedHigher` and no `发现` / `正在回滚` pill is shown, `当前已是最新版本 · 低于最低支持版本` in `bad_ink` for `BelowMinimum`, `正在检查 meow-rs 新版本…` / `发现新版本 <ver>` without bogus `v` on non-SemVer tags like `Prerelease-Alpha`, `正在回滚` in `warn_ink`), channel (`ch-stable`, `ch-alpha`, clearing prior offer & ignoring late results on channel switch), checking shimmer/busy tag (`core-upgrade-progress` + `core-upgrade-shimmer` + `core-check-busy`), permanent `core-check-update` alongside `core-upgrade` / `core-upgrade-busy`, config reveal/reload (`set-reveal-cfg`, `set-reload-cfg`), and log levels (`set-lv-dbg`..`set-lv-err`).

## How to get to it (user POV)

- Click `设置` (`nav-Settings`), press `Cmd+,` / `Cmd+8`, or click `sb-app-update-pill` when visible.
- Scroll down for Network/TUN, DNS, Application & Core Updates, and Logging.

## Driving it with verify-meowoo

Preconditions: `doctor` reports `READY` and `/tmp/meowoo-verify-$RUN_ID` exists (`V=.agents/skills/verify-meowoo/scripts/verify-meowoo.sh`).

- **Baseline, theme, material & channel:**
  - Drive `--scene settings --chrome`; assert `page-Settings`, `theme-深色`, `theme-浅色`, `mat-solid`, `mat-glass`, `sub-add-btn`, `sub-edit-nebula`, `set-port-in`, `set-app-update-card`, `app-update-row`, `app-check-update`, `set-auto-app-update`, `core-update-row`, `ch-stable` (and `set-core-card` absent).
  - Tap `sub-edit-nebula`, confirm `sub-edit-form`, `sub-edit-name-in`, `sub-edit-url-in`, `sub-edit-save`, `sub-edit-cancel` appear cleanly without clipping at `960x640` or `1280x820`, edit `sub-edit-name-in`, tap `sub-edit-save`, and confirm the row updates and closes `sub-edit-form`.
  - Tap `theme-浅色` (`t=0.1`) + `ch-alpha` (`t=0.3`), `mark:end` (`t=0.9`) to confirm settled light palette and Alpha selection; tap `mat-glass` -> `mat-solid` (0.5s settle each) to confirm `sidebar-material-veil` mounts/unmounts cleanly.
- **DNS override & IPv6 (scroll `wheel dy: -520`):** drive `--scene settings`, `--scene settings-light`, `--scene settings-dns-override`, `--scene settings-dns-override-light` at `960x640` and `1280x820` with `--chrome`. Assert `set-dns-override` / `set-ipv6` present everywhere; `dns-mode-fakeip` / `dns-mode-redir` / `set-dns-upstream` absent in default and present in override (and revealed live when tapping `set-dns-override`).
- **TUN & helper states (scroll `wheel dy: -240`):** drive `--scene settings-tun-running`, `--scene settings-tun-running-light`, `--scene settings-tun-installing`, `--scene settings-tun-blocked`, `--scene settings-tun-mismatch`, `--scene settings-tun-mismatch-light` at `960x640` / `1280x820` with `--chrome`; assert expected row controls (`set-helper-uninstall` / `set-helper-busy` / `set-helper-repair`) and toolbar dots (`tb-tun-busy-dot` / `tb-tun-warn-dot`).
- **System proxy conflict, takeover & optimistic sync:**
  - Drive `--scene settings-other-app`, `--scene settings-other-app-light`, `--scene settings-takeover`, `--scene settings-takeover-light`, `--scene settings-takeover-pac` at `960x640` / `1280x820` with `--chrome`; tap `sysproxy-takeover-confirm` (`mark:end` at `t=1.2`) and assert `sysproxy-takeover-card` disappears.
  - Tap `tb-sysproxy` then `set-sysproxy` on `--scene settings` and run `motion-audit --frames 60` to confirm 1-frame visual sync and zero idle draws.
- **System proxy bypass editor (scroll `wheel dy: -240`):**
  - Drive `--scene settings-sysproxy-bypass`, `--scene settings-sysproxy-bypass-light` at `960x640` and `1280x820` with `--chrome`; assert `set-sysproxy-bypass-row`, `set-sysproxy-bypass-summary`, `set-sysproxy-bypass-form`, `set-sysproxy-bypass-in`, `set-sysproxy-bypass-reset`, `set-sysproxy-bypass-cancel`, `set-sysproxy-bypass-save` render cleanly without clipping or overlap.
  - On `--scene settings`, click `set-sysproxy-bypass-edit`, enter an invalid flag (`-setwebproxy`) or macOS reserved keyword (`Empty`) and click `set-sysproxy-bypass-save` to confirm `set-sysproxy-bypass-error` appears inline; enter valid entries (`127.0.0.1, corp.local`) and click `set-sysproxy-bypass-save` to confirm `set-sysproxy-bypass-form` closes and `set-sysproxy-bypass-count` updates to `2 项`; re-open and click `set-sysproxy-bypass-reset` to confirm one-click restore to `9 项`.
- **Invalid port validation & light caret (scroll `wheel dy: -340`):**
  - At `--size 960x640 --chrome` on `--scene settings`, enter `80` + `Enter`, `abc` + `Enter`, then `18080` + `Enter` in `set-port-in`; assert `set-port-error` present without overlapping `set-port-in` and `toast-card` absent on errors, then `set-port-error` absent after recovery.
  - On `--scene settings-light`, tap `set-port-in` and `Cmd+A`, capturing `--crop set-port-in` at both marks to verify caret/selection contrast.
- **App self-update & core check/upgrade rows (scroll `wheel dy: -720`):**
  - Drive `--scene settings-update-checking`, `--scene settings-update-downloading`, `--scene settings-update-ready`, `--scene settings-update-ready-light`, `--scene settings-update-manual`, `--scene settings-update-failed` at `960x640` / `1280x820` with `--chrome`; verify `app-update-busy` / `app-update-progress` / `app-restart-update` / `app-manual-download` / `app-retry-update` and `sb-app-update-pill` visibility inside `set-app-update-card`.
  - Drive `--scene settings-core-checking` (`1280x820` & `960x640`), `--scene settings-core-alpha-uptodate`, `--scene settings-core-alpha-uptodate-light`, `--scene settings-core-upgrade-downloading`, `--scene settings-core-upgrade-unknown-size`, `--scene settings-core-upgrade-verifying`, `--scene settings-core-rollback` with `--chrome`; verify `set-core-card` is absent, `core-check-busy` + `core-upgrade-shimmer` appear in `checking`, `settings-core-alpha-uptodate*` shows `v0.31.3-alpha+d0ab7e4`, amber `未验证版本` pill, and green `当前已是最新 Alpha 版` without overflow at `960x640`, `core-upgrade-shimmer` is absent in `downloading` (determinate bar) and present in the other three, while `core-upgrade-busy` replaces `core-check-update` / `core-upgrade`.
- **Live isolated settings & linked local-file reload:** run `live-e2e` to inspect `live-settings.png` (`内核运行中` + isolated config path); for local-source sync, import a temp YAML, edit it to V2 and tap `set-reload-cfg`, then break/delete it and confirm rollback toast preserves V2.
- Run `cargo test -p meowoo --bin meowoo live_backend_edit_remote_` with an installed core. An unreadable Keychain entry must stop the edit before writing. If saving fails, check that the old URL is restored or a newly created entry is removed. A failed rollback must show a recovery error.

## Gotchas

- Theme crossfade takes ~0.4s; leave at least `0.6s` after tapping `theme-浅色` / `theme-深色` before `mark:end`.
- Scroll offsets in `1280x820` Settings: `wheel dy: -240` to `-360` for Network/TUN/Helper/port, `-520` for DNS, `-720` for `应用与内核` (`set-app-update-card`).
- Never toggle `set-sysproxy`, `set-tun`, `set-helper-install`, or `set-helper-uninstall` against a non-isolated live user session; use `MEOWOO_NO_SYSPROXY=1` and isolated `MEOWOO_DATA_DIR` (dev/headless runs block host `/Library/LaunchDaemons` and `/var/run/meowoo-helper.sock` by default).
