# Core lifecycle and backend

Core lifecycle and backend supervise a real `meow` proxy core in an isolated data directory: generating and validating YAML (`meow -t`), spawning and health-checking over Unix sockets, hosting TUN via privileged `meowoo-helper`, isolating system proxy in dev/headless runs, persisting rule overlays and 90-day traffic ledgers, serving `ui.sock` IPC, hibernating streams when no window is open, and shutting down cleanly.

## Sub-features

- The daemon rejects linked, foreign-owned or group/world-writable data directories. Locks and logs must be singly linked regular files owned by the current user. Both ends of UI IPC verify the peer UID. Core HTTP and WebSocket transports accept only the current UID or root on Unix sockets and loopback on TCP.
- Core release metadata is limited to 8 MiB and checksum files to 4 KiB. The release tag, archive and checksum must agree. Redirects are restricted to HTTPS on designated GitHub hosts. The installed version pointer must be an owned regular file no larger than 64 KiB, with no write access for group or other users.
- `backend-usage-alerts` tracks thresholds per subscription and billing cycle in the resident process. A jump across several thresholds records all of them and reports the highest new one. The resident saves the record before delivery and preserves it when a window sends an older settings snapshot.
- `backend-failure-recovery`: covers missing profiles, deferred proxy restoration, stale writes during shutdown, cancelled downloads, concurrent snapshot polling, upgrade configuration parity, and failed port writes (`cargo test -p meowoo --bin meowoo backend::tests::recovery` and `failed_handoff_allows_window_requests_again`).
- `core-config-and-helper`: `meow -t` validation (standard & TUN), real `meowoo-helper` peer-UID auth, `VersionMismatch` repair, fail-closed archive/YAML allowlist checks, hot TUN reload without restarting `meow`, and clean migration back to user-mode `ManagedCore`.
- `backend-commands-and-persistence`: mixed-port rebind, startup stale own `meow.pid` reaping before port selection vs foreign port conflict fallback (temporary session port without overwriting saved `mixed_port`), URI/subscription import & redacted errors, linked local-file reload with rollback, per-subscription rule overlay persistence, two-phase cold-start TUN recovery with backoff retries on `tun_apply_failed`, and session port/TUN/sysproxy/outbound-mode (`Rule`/`Global`/`Direct`) continuity across restarts and `ApplyAndRestart`.
- `backend-sysproxy-and-isolation`: async single-flight system-proxy toggles and automatic `InMemorySystemProxy` isolation (`MEOWOO_LIVE_HEADLESS=1` / `MEOWOO_NO_SYSPROXY=1`) with zero host `scutil`/`networksetup`/`plutil` calls.
- `backend-ipc-hibernation-and-accounting`: `0600` + `getpeereid` `ui.sock` IPC, `flock` single-instance forwarding, visibility-driven `Hibernate` / `TrafficOnly` / `Full` stream profiles, dual client+core memory sampling, 90-day UTC hourly traffic ledger, and `live-e2e` full-stack verification.

## How to get to it (user POV)

- Open `统计` → `订阅用量`. Compare balances and select a plan to inspect its daily budget. `正在查看` can differ from `使用中` without switching the active subscription. The estimate uses the cycle average and requires local traffic on at least two days to forecast exhaustion. Other devices can change the balance after the last sync.
- In `预估设置`, choose `用量阈值提醒` and the percentages for that plan. With the main window open, a crossing shows an in-app alert. Enable `关窗后发送系统通知` to receive macOS notifications while the main window is closed. Reopening or restarting does not replay a recorded threshold.
- Launch `meowoo` (supervises `meow`, serves `ui.sock`, and spawns `meowoo-window` unless `--background` / `MEOWOO_NO_WINDOW=1`).
- Choose `重启应用` for a staged application update. The resident transfers supervision of the same core, active port, proxy settings and traffic counters. The next automatic update check follows the regular 12-hour schedule. A regular quit still stops the core and restores the system proxy.
- Choose `升级内核` to switch the core independently. Download, preflight checks and the authorization prompt keep the old core live. Canceling the prompt preserves the session and the update offer. The switch may interrupt active connections.
- Edit mixed port, toggle System Proxy or TUN, import/reload/delete profiles, close the window (`Cmd+W`), or quit (`Cmd+Q` / menu bar `退出 Meowoo`).

## Driving it with verify-meowoo

- Run `cargo test -p meowoo --test ipc_runtime` and `cargo test -p meowoo --bin meowoo log_file::` to check that unrelated files and replacement sockets survive startup, rotation and shutdown.
- Run `cargo test -p meowoo-core-manager --lib release::`, `cargo test -p meowoo-core-client --lib transport::` and `cargo test -p meowoo-helper runtime_directory_links` for download limits, endpoint checks and helper storage permissions. Run `cargo test -p meowoo-core-manager core_pointer_accepts` to verify that installer backups still work.
- Run `cargo test -p meowoo --bin meowoo -- usage_alerts` for background delivery, independent cycles, stale settings, restart and save failures. These tests use temporary ledgers and a simulated notification callback. Run `cargo test -p meowoo-model --lib usage_budget` and `cargo test -p meowoo-ui --lib stats_usage` to verify sparse samples, reset boundaries, balances and plan selection.
- Run `cargo test -p meowoo --bin meowoo -- live_backend_update_ live_backend_apply_and_restart helper_upgrade_sync failed_counter_read`. Check that an established HTTP CONNECT tunnel survives removal of the old bundle, that the helper receives no stop or reconfiguration request during handoff, and that a busy port remains selected even past the normal cold-start grace period. The existing listener must keep its settings until the port is free.
- Run `cargo test -p meowoo-model preflight_and_canceled_authorization` and `cargo test -p meowoo --bin meowoo -- helper_upgrade_sync core_upgrade_and_cold_start authorization_completion` to check that progress advances in order, old session data stays visible and an authorization cancellation leaves the same core running. If the old process exits before cancellation, verify recovery and that the first traffic sample from the new process counts in full.
- Verify the new core's reported version, port, outbound mode, log level and TUN state before committing it. Run `cargo test -p meowoo-helper rollback` to exercise the installer backup and legacy version pointer in isolated directories.
- Run `cargo test -p meowoo-platform -- install_script readiness_requires` to simulate failed registration and missing readiness replies. The installer must restore the old files and restart the previous service. The helper tests use temporary sockets and a simulated service manager.

Preconditions: `doctor` reports `READY` and a real `meow` binary (`>= 0.30`) is discoverable by `CoreStore::resolve_binary()` (`V=.agents/skills/verify-meowoo/scripts/verify-meowoo.sh`).

- **Isolated live-backend suite:** run `"$V" live-backend --run-id "$RUN_ID"` (runs `meowoo-core-client` contract, `meowoo-core-manager` lifecycle, `meowoo-platform` helper/sysproxy, `meowoo-helper` integration, `meowoo` live-backend + port-strategy/foreign-holder + `ipc_runtime`, `meowoo-window`, and `meowoo-ui` tests into `target/verify-proof/$RUN_ID/live-backend/transcript.log`). Confirm exit code `0` and zero skipped-test warnings.
- Run `cargo test -p meowoo --bin meowoo live_backend_chain_ -- --nocapture`. The isolated core must reject stale nodes, tunnel both HTTP CONNECT requests through the local listener, preserve the original subscription and restore its front. Restoring the profile cancels an in-flight chain probe. Even for inactive subscriptions, a refresh must keep the previous profile if the original or overridden upstream would disappear.

- **Zero host LaunchDaemon side effects:** confirm `/Library/LaunchDaemons/app.meowoo.helper.plist` and `/var/run/meowoo-helper.sock` were not created or modified.
- **Resident lightweight baseline:** run `"$V" resident-audit --run-id "$RUN_ID"` (add `--release` for release audit) and confirm exit code `0` in `resident-audit/resident-audit.log`.
- Run `cargo test -p meowoo-core-manager secret_file_` for private token reuse, rotation and link rejection. In `live-backend`, the helper should keep the core PID for ordinary reloads and restart the core after token rotation, with the API still usable.
- **Full-stack dual-binary E2E:** run `"$V" live-e2e --run-id "$RUN_ID"` and visually inspect `target/verify-proof/$RUN_ID/live-e2e/live-settings.png` (`内核运行中` + isolated config path).
- **Live Overview memory & honest exit-card check:** run `live-e2e` with `[{"t": 2.5, "type": "mark", "name": "end"}]` and `--label live-overview --at mark:end`; assert `ov-mem-client` / `ov-mem-core` live readings and `ov-exit-stability` showing `—` (no fabricated percentage on fresh idle startup), and inspect `live-overview.png`.

## Gotchas

- System notifications default to off, including for existing settings. Only the threshold percentage appears with the Meowoo title. Delivery depends on macOS notification permissions for the script host and does not retry a saved threshold if the OS suppresses it. Tests, development, headless and isolated data-directory runs suppress the system call. Verify the simulated callback without enabling real notifications.
- `MEOWOO_LIVE_HEADLESS=1` is refused unless `MEOWOO_DATA_DIR` is explicitly set, and automatically isolates both privileged helper and host macOS system proxy; pass `MEOWOO_NO_SYSPROXY=1` on manual `MEOWOO_DEV=1` runs for the same system-proxy isolation.
- If `meow` is missing from the machine, live-core tests print `skipping ...: no meow binary` and exit `0` (`verify-meowoo.sh live-backend` surfaces them as `WARN`); always report skips honestly instead of claiming pass.
