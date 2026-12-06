# Core lifecycle and backend

Core lifecycle and backend supervise a real `meow` proxy core binary in an isolated data directory: generating and validating YAML config (`meow -t`), spawning and health-checking over the Unix control socket, rebinding the mixed port, importing/rejecting/deleting URI profiles, streaming live traffic into the real Rune UI, and shutting down cleanly.

## Sub-features

- `core-config-lifecycle` validates generated config (both standard and `tun:` enabled) with `meow -t`, spawns real `meow`, passes Unix socket health check, and stops cleanly.
- `helper-security-and-hot-tun` launches a real `meowoo-helper` process on an isolated temporary `--socket` / `--root` to verify UID peer-credential enforcement, `VersionMismatch`, low-version/symlink/trojan-archive fail-closed rejection (`untrusted_archive_origin` without executing staged payloads), root-only `0700` `<root>/priv/{ctl.sock,secret}` isolation behind a peer-UID-authenticated allowlisting HTTP/WebSocket API proxy at `<root>/run/api.sock` (`403` on `PUT /configs`, disallowed `PATCH /configs`, `/api/subscriptions`, and `/ui`), strict 15-key top-level YAML allowlist (blocking `geodata`, `geox-url`, `listeners`, `external-*`, `secret`, external SIP003 plugins, `dns.nftset`, non-loopback/privileged `dns.listen`, and escaping provider names/paths), `RollbackCore`, hot-reloading `tun.enable` on/off without changing `meow` PID or dropping `mixed-port`, graceful SIGTERM shutdown, and pure plist/`plutil -lint`/install-uninstall script generation.
- `backend-helper-unified-hosting` proves unified helper takeover on install, hot TUN toggle without restart, safe pre-swap abort of `StartCoreUpgrade` while under helper, unexpected helper-core exit backoff recovery, `VersionMismatch` repair, smooth migration back to user-mode `ManagedCore` on uninstall, and strict `DisabledForIsolation` refusal on dev/headless runs.
- `backend-live-commands` rebinds mixed port, imports a valid URI, rejects a broken URI, deletes a profile, maps unreachable subscription import/retry errors into Chinese summaries with redacted technical diagnostics, and streams traffic.
- `backend-local-profile-source-sync` stores linked external local-file paths in `0600` private sidecars (`profiles/<id>.source`) without leaking paths into `0644` `settings.json`, syncs external edits via both `ReloadConfig` and `RefreshSubscription(id)` with `meow -t` pre-validation and atomic copy updates, preserves the previous copy and live core on broken syntax / `meow -t` failure / permission denied / missing file, and deletes both `.yaml` and `.source` on `DeleteSubscription`.
- `backend-rule-overlay-persistence` persists user rule additions, priority reorders, and disabled toggles per subscription scope (`AppSettings::rule_overlays`), surviving `hot_apply_config` (`SetAllowLan` / `ReloadConfig`), mixed-port rebind, full app restart, subscription switch isolation, and upstream profile refresh without mutating original profile YAML.
- `backend-sysproxy-async` executes `ToggleSystemProxy` and `ForceTakeoverSystemProxy` asynchronously via single-flight intent coalescing (never blocking other UI commands, discarding stale generations on rapid bursts, rolling back UI state on conflict/failure, and parallelizing macOS `networksetup` writes across network services while skipping unchanged state).
- `backend-sysproxy-isolation` resolves `SystemProxyPolicy::DisabledForIsolation` automatically for headless / `MEOWOO_LIVE_HEADLESS=1` runs and explicitly via `MEOWOO_NO_SYSPROXY=1` (for `MEOWOO_DEV=1` or custom `MEOWOO_DATA_DIR`), injecting `InMemorySystemProxy` via `PolicySystemProxy` instead of `MacSystemProxy` so startup inspection, 4s periodic polling, mixed-port rebinding, toggles, and shutdown cleanup (`disable_sysproxy_if_ours`) make zero host `scutil`/`networksetup`/`plutil` calls even when the host system proxy points at the exact same port.
- `backend-dual-memory` samples both client (`meowoo`) and supervised core (`meow`) macOS `phys_footprint` in `meowoo-platform`, resets core memory to `None` when core stops while keeping client memory live, and preserves `peak >= current`.
- `backend-ui-sock-ipc-and-single-instance` serves `ui.sock` (`0600` permissions + same-UID `getpeereid` verification via `peer_cred()`, symlink/non-socket refusal, pre-handshake frame cap, `OpenMainWindow` burst deduplication, `Shutdown` broadcast before self-update handoff) alongside `flock` single-instance locking (`meowoo.lock`) that forwards secondary launches to spawn/focus `meowoo-window`.
- `backend-resident-lightweight-baseline` enforces zero `Metal`/`QuartzCore`/`AVFoundation`/`IOSurface` linkage on `meowoo`, zero lingering `meowoo-window` processes after window close, and resident `meowoo` `phys_footprint` ≤ 20 MB via `verify-meowoo.sh resident-audit`.
- `backend-visibility-hibernation` starts the resident `meowoo` daemon in `Hibernate` (0 WebSocket streams, skipping 2.5s memory sampling and 4s full snapshot ticks while keeping change-only external system-proxy conflict detection and low-frequency traffic accounting active), upgrades to `Full` (all 4 streams + immediate snapshot refresh) when `meowoo-window` connects and sends `UiCommand::SetUiVisibility { main_visible: true, popover_visible: false }`, and automatically downgrades back to `Hibernate` (zeroing transient rates and refreshing the native tray) as soon as the last `meowoo-window` disconnects over `ui.sock`. Inactive/closed receivers are guarded in `tokio::select!` (zero busy-wait), stream profiles reconcile automatically across core restart, mixed-port rebind, helper migration, and log-level change, and sidebar `uptime_secs` calibrates from `CoreStatus::Running { started_at_unix, .. }` against wall clock time.
- `backend-traffic-accounting` runs low-frequency `/connections` (with `/statistics` fallback for short-lived `Rule`-mode connections) proxy-vs-direct split sampling across all visibility states including `StreamProfile::Hibernate` without emitting UI stream events or waking the GPU, accumulates UTC hourly buckets in `MEOWOO_DATA_DIR/traffic_ledger.json` (`0600` atomic write) on a 60s flush cadence and on core stop/teardown, automatically prunes buckets exceeding 90 days, handles `UiCommand::ConfigureSubscriptionUsage` / `CalibrateSubscriptionUsage` with aggregated `BackendEvent::TrafficAccounting` pushes, and maps `Subscription-Userinfo` `expire_unix` to UTC `YYYY-MM-DD` `expire_date` on both add and refresh.
- `backend-clean-shutdown` shuts down the Tokio runtime and supervised core without panicking from non-Tokio threads.
- `full-stack-gui-live-core` starts the real resident `meowoo` daemon (`--background`, `MEOWOO_NO_TRAY=1`, `MEOWOO_NO_SYSPROXY=1`, isolated `MEOWOO_DATA_DIR`, ephemeral `MEOWOO_MIXED_PORT`), waits for `ui.sock`, drives `meowoo-window --socket <ui.sock> --realtime` over live IPC so `BackendEvent`s hydrate the Rune UI (`内核运行中` plus live `ov-mem-client` / `ov-mem-core` readings), shuts down cleanly on `SIGTERM`, and verifies `meow.pid`, `controller.sock`, and `ui.sock` are removed on exit.

## How to get to it (user POV)

- Launch Meowoo normally (`meowoo` starts as the resident `Accessory` daemon, brings up `ui.sock`, supervises `meow` automatically, and spawns sibling `meowoo-window` unless `--background` / `MEOWOO_NO_WINDOW=1` is passed).
- Change the mixed port in Settings, import or delete a subscription/URI, close the window (`Cmd+W` to exit `meowoo-window` only), or quit the entire app (`Cmd+Q` or menu bar `退出 Meowoo`).

## Driving it with verify-meowoo

Preconditions:

- `verify-meowoo.sh doctor` reports `READY`.
- A real `meow` binary (`>= 0.30`) is discoverable by `CoreStore::resolve_binary()` (on `PATH` or installed in the managed directory).

- **Run isolated live-backend and lifecycle suite.** Run `.agents/skills/verify-meowoo/scripts/verify-meowoo.sh live-backend --run-id "$RUN_ID"`. Confirm exit code `0` and inspect `target/verify-proof/$RUN_ID/live-backend/transcript.log` for:
  - `lifecycle_tests::generated_config_validates_spawns_and_health_checks_real_meow ... ok`
  - `lifecycle_tests::generated_tun_config_passes_real_meow_validation ... ok`
  - `lifecycle_tests::rule_overlay_config_validates_spawns_and_replays_disabled_on_real_meow ... ok`
  - `lifecycle_tests::aligns_and_replays_disabled_ipcidr6_geoip_mixed_case_and_logic_rules_with_skipped_line_on_real_meow ... ok`
  - `helper::install::tests::launchd_plist_renders_allow_uid_escapes_xml_and_passes_plutil_lint ... ok`
  - `sysproxy::tests::system_proxy_policy_isolates_headless_and_explicit_env_opt_out ... ok`
  - `sysproxy::tests::in_memory_and_isolated_policy_backend_track_state_without_loopback_probe ... ok`
  - `unix_integration::real_helper_rejects_unauthorized_peer_uid ... ok`
  - `unix_integration::real_helper_enforces_security_boundaries_version_mismatch_hot_tun_reload_and_sigterm ... ok`
  - `unix_integration::real_helper_supervises_real_meow_hot_reloads_and_stops_cleanly ... ok`
  - `backend::tests::live_backend_hibernation_popover_traffic_only_and_reopen_immediate_refresh ... ok`
  - `backend::tests::live_backend_hibernation_traffic_accounting_persists_across_core_and_app_restart_and_prunes_90d ... ok`
  - `backend::tests::live_backend_maps_subscription_expire_unix_on_add_refresh_and_restart ... ok`
  - `backend::tests::live_backend_helper_takeover_hot_tun_toggle_disconnect_recovery_and_uninstall ... ok`
  - `backend::tests::live_backend_helper_version_mismatch_repair_and_isolation_guard ... ok`
  - `backend::tests::live_backend_isolates_rule_overlays_per_subscription_and_preserves_across_switch_and_refresh ... ok`
  - `backend::tests::live_backend_persists_rule_add_reorder_disable_across_hot_apply_port_rebind_and_restart ... ok`
  - `backend::tests::live_backend_rebinds_mixed_port_imports_uri_rejects_broken_and_deletes ... ok`
  - `backend::tests::live_backend_local_profile_reloads_from_source_and_preserves_old_on_failure ... ok`
  - `backend::tests::live_backend_starts_real_meow_streams_traffic_handles_commands_and_quits_cleanly ... ok`
  - `backend::tests::live_backend_sysproxy_isolation_never_invokes_host_os_commands ... ok`
  - Absence of `skipping lifecycle test` or `skipping real meow`.
- **Confirm zero host LaunchDaemon / helper socket side effects.** Verify `/Library/LaunchDaemons/app.meowoo.helper.plist` and `/var/run/meowoo-helper.sock` were not created or modified during verification.
- **Run automated resident lightweight audit.** Run `.agents/skills/verify-meowoo/scripts/verify-meowoo.sh resident-audit --run-id "$RUN_ID"` (and optionally with `--release`). Confirm exit code `0` and inspect `target/verify-proof/$RUN_ID/resident-audit/resident-audit.log` to verify zero `Metal`/`QuartzCore`/`AVFoundation`/`IOSurface` linkage on `meowoo`, `ui.sock` mode `600`, zero lingering `meowoo-window` processes after close, settled `meowoo` `phys_footprint` ≤ 20 MB, and clean teardown of `meow.pid`, `controller.sock`, and `ui.sock`.
- **Run full-stack dual-binary GUI + live `meow` core E2E (with host sysproxy sentinel proof).** Run `.agents/skills/verify-meowoo/scripts/verify-meowoo.sh live-e2e --run-id "$RUN_ID"`. This automatically picks a free port, creates `/tmp/meowoo-verify-$RUN_ID/live-data`, launches the resident `target/debug/meowoo --background` with `MEOWOO_NO_TRAY=1 MEOWOO_NO_SYSPROXY=1 MEOWOO_DATA_DIR=... MEOWOO_MIXED_PORT=...`, waits for `ui.sock`, drives `target/debug/meowoo-window --socket <ui.sock> --realtime`, taps `nav-Settings`, captures `target/verify-proof/$RUN_ID/live-e2e/live-settings.png` and `.tree.json`, asserts `"内核运行中"` is visible in the UI tree, stops `meowoo` cleanly with `SIGTERM`, and verifies `meow.pid`, `controller.sock`, and `ui.sock` are cleanly removed on exit.
- **Verify live Overview dual-memory and honest exit-card readings.** Pass a custom script `[{"t": 2.5, "type": "mark", "name": "end"}]` with `--label live-overview --at mark:end` to `live-e2e`, assert `ov-mem-cell`, `ov-mem-total`, `ov-mem-peak`, `ov-mem-client`, `ov-mem-core`, `ov-exit-card`, `ov-exit-ip`, `ov-exit-location`, and `ov-exit-stability` are present with live non-placeholder client + core memory values, confirm `ov-exit-stability` renders `—` (no fabricated `99.8%` in `live-overview.tree.json` when freshly started with 0 traffic and no delay tests), visually inspect `live-overview.png`, and cross-check memory against macOS `footprint`/`top` when auditing accuracy.
- **Visual proof.** Inspect `target/verify-proof/$RUN_ID/live-e2e/live-settings.png` to confirm the live sidebar shows `内核运行中` and the Settings page shows the isolated config path.

## Gotchas

- `MEOWOO_LIVE_HEADLESS=1` is intentionally refused unless `MEOWOO_DATA_DIR` is explicitly set, and automatically isolates both privileged helper and macOS system proxy (`InMemorySystemProxy`) so automated runs can never touch host OS settings or the user's real profile.
- For manual `MEOWOO_DEV=1` or custom `MEOWOO_DATA_DIR` sessions that also want zero host system proxy reads/writes, pass `MEOWOO_NO_SYSPROXY=1`.
- If `meow` is missing from the machine, `lifecycle_tests::generated_config_validates_spawns_and_health_checks_real_meow` prints `skipping lifecycle test: no meow binary installed` and exits `0`; always report skips honestly.
