<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/hero-dark.png">
  <source media="(prefers-color-scheme: light)" srcset="docs/screenshots/hero-light.png">
  <img alt="Meowoo～ — Native macOS Proxy · Pure Rust" src="docs/screenshots/hero-light.png" width="760" />
</picture>

**A quiet, pure-Rust native macOS proxy companion that supervises the [meow-rs](https://github.com/meow-rs/meow-rs) core from your menu bar.**

[简体中文](README.md) | **English**

![macOS 13+ Apple Silicon](https://img.shields.io/badge/macOS-13.0%2B%20Apple%20Silicon-0c0e15?style=flat-square&logo=apple&logoColor=8d92ff)
![Rust 2024](https://img.shields.io/badge/Rust-Edition%202024-0c0e15?style=flat-square&logo=rust&logoColor=8d92ff)
![UI Rune](https://img.shields.io/badge/UI-Rune%20(GPU)-0c0e15?style=flat-square&labelColor=0c0e15&color=5b5fe0)
![Theme Obsidian Slate & Cool Porcelain](https://img.shields.io/badge/Theme-Obsidian%20Slate%20%2F%20Cool%20Porcelain-0c0e15?style=flat-square&labelColor=0c0e15&color=5b5fe0)
![License MIT](https://img.shields.io/badge/License-MIT-0c0e15?style=flat-square&color=5b5fe0)

[Screenshots](#screenshots) · [Why Meowoo](#why-meowoo) · [Measured memory](#measured-memory) · [Download and install](#download-and-install) · [Build from source](#build-from-source) · [Architecture](#architecture) · [Contributing](#contributing-and-security)

<br />

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/overview-dark.png">
  <source media="(prefers-color-scheme: light)" srcset="docs/screenshots/overview-light.png">
  <img alt="Meowoo Overview" src="docs/screenshots/overview-dark.png" width="100%" />
</picture>

</div>

---

## Why the name "Meowoo"?

**Meowoo** comes from the [meow-rs](https://github.com/meow-rs/meow-rs) core underneath, with a gentle extra `"oo"` stretched onto the end—a soft, playful *"meowoo~"* instead of a utilitarian *"Meow Desktop."*

That's also how it's meant to feel on your Mac: like a quiet cat curled up in the menu bar, sipping almost no memory until you tap the cat-ear `M` icon to check traffic or switch nodes.

---

## Screenshots

### Unified dark and light themes

Meowoo uses a unified dual-mode palette: **Obsidian Slate** in dark mode and **Cool Porcelain** in light mode, paired with **Iris Indigo** as the primary accent and **Sea-Salt Teal** for direct-traffic indicators. The window follows your macOS appearance setting automatically, and automated WCAG 2.1 AA contrast and typographic hierarchy tests verify readability across cards, sidebars, inputs, and buttons in both modes.

<table>
  <tr>
    <td align="center" width="50%">
      <img src="docs/screenshots/overview-dark.png" alt="Overview - Obsidian Slate Dark" />
      <br /><sub><b>Obsidian Slate · Overview (Dark)</b></sub>
    </td>
    <td align="center" width="50%">
      <img src="docs/screenshots/overview-light.png" alt="Overview - Cool Porcelain Light" />
      <br /><sub><b>Cool Porcelain · Overview (Light)</b></sub>
    </td>
  </tr>
</table>

### See proxy chains in Overview

![Configured route from this Mac through Hong Kong and Los Angeles to a destination](docs/screenshots/chain-dark.png)

![Expanded path with protocols and the upstream policy group](docs/screenshots/chain-light.png)

In **Proxies → Proxy chain**, pick an exit, then an upstream node or group from the same subscription. The change applies to every rule that uses the exit. Restore the subscription configuration to remove the local override. The source file stays intact.

Overview also recognizes `dialer-proxy` on inline YAML proxies and `relay` groups reported by the core. It builds the path from the configuration and current group selections. Destinations and counts come from connections using the exit. Dynamic groups can choose a different upstream for each connection. The delay test measures the full route to the test URL.

### Native macOS menu bar (pure native `NSMenu`)

The resident `meowoo` daemon stays tucked into your macOS menu bar as an `Accessory` AppKit process (`NSStatusItem`: monochrome cat-ear `M` icon with stacked two-line live up/down speed when active; dimmed `M` without rates when off) with **zero Rune / Metal / GPU linkage**. Left-clicking or right-clicking the icon opens the unified native macOS `NSMenu` directly so you can:

- Check live status and active exit summary at a glance;
- Toggle **System Proxy** and **TUN Mode** with native checkmarks;
- Switch outbound mode (`Rule` / `Global` / `Direct`) from the **Outbound Mode** submenu;
- Pick nodes directly from the dynamic **Proxy Groups** submenu;
- Trigger app updates, spawn/focus the main window (**Open Meowoo**), or quit cleanly (**Quit Meowoo**).

> [!NOTE]
> `crates/meowoo-ui/src/menubar.rs` and the `menubar-dark.png` / `menubar-light.png` assets are kept strictly for headless scene previews (`meowoo-window --scene menubar*`) and design reference; production runtime never hosts a resident Rune popover window, keeping background footprint minimal.

### All views (8 main pages)

The main desktop window runs on demand in the sibling `meowoo-window` process across **Overview, Proxies, Connections, Stats, Rules, DNS, Logs, and Settings** (`⌘1`–`⌘8`):

<table>
  <tr>
    <td align="center" width="50%">
      <img src="docs/screenshots/proxies-dark.png" alt="Proxies and Groups" />
      <br /><sub><b>Proxies</b> · Policy groups, region filters, latency bars, sorting, and delay tests</sub>
    </td>
    <td align="center" width="50%">
      <img src="docs/screenshots/drawer-dark.png" alt="Connections and Inspector Drawer" />
      <br /><sub><b>Connections</b> · Live table and slide-out inspector (rule, chain, Fake-IP, process path)</sub>
    </td>
  </tr>
  <tr>
    <td align="center" width="50%">
      <img src="docs/screenshots/rules-dark.png" alt="Rules and Rule Providers" />
      <br /><sub><b>Rules</b> · Rule-provider refresh cards, target chips, hit counts, per-rule toggle, and reorder</sub>
    </td>
    <td align="center" width="50%">
      <img src="docs/screenshots/dns-dark.png" alt="DNS Lookup and Records" />
      <br /><sub><b>DNS</b> · Live lookup, Fake-IP badge, DNS and Fake-IP cache flush, and recent records</sub>
    </td>
  </tr>
  <tr>
    <td align="center" width="50%">
      <img src="docs/screenshots/logs-dark.png" alt="Live Logs" />
      <br /><sub><b>Logs</b> · Severity filter pills, search, stream pause, and reveal log folder</sub>
    </td>
    <td align="center" width="50%">
      <img src="docs/screenshots/settings-dark.png" alt="Settings" />
      <br /><sub><b>Settings</b> · Dark/light appearance, subscriptions, mixed port, LAN sharing, DNS, and core updates</sub>
    </td>
  </tr>
</table>

---

## Why Meowoo

- **Same-bundle dual-binary architecture with 100% GPU memory reclamation on window close.** Inside `Meowoo.app/Contents/MacOS/`, the resident `meowoo` daemon and the on-demand `meowoo-window` UI process are strictly separated. Resident `meowoo` owns core supervision, the pure native `NSMenu` status item, and local `ui.sock` IPC with **zero `rune` / `Metal` / `QuartzCore` linkage**. The main window renders directly with [Rune UI](https://github.com/anomalyco/rune) over Metal (`wgpu`) with zero idle redraws; closing the window (`⌘W`) exits `meowoo-window` cleanly so macOS reclaims 100% of GPU and UI memory while the proxy core and menu bar keep running uninterrupted.
- **Calm, supervised `meow` core lifecycle.** Meowoo supervises [meow-rs](https://github.com/meow-rs/meow-rs) (`>= 0.30`) over a local Unix domain socket (`controller.sock`) authenticated with a `0600` Bearer secret. Before starting or upgrading, Meowoo checks the binary and generated config with `meow -v` and `meow -t`. Bounded crash backoff and upgrade rollback are backed by an exhaustive BFS formal state-machine test.
- **Offline subscription and URI parsing.** Meowoo loads Clash and mihomo YAML profiles as well as plaintext and Base64 share links (`ss://`, `trojan://`, `vless://`, `vmess://`, `hysteria2://`, `hy2://`, `anytls://`) locally on your Mac. Your node credentials never go to an external converter.
- **Clear security boundaries.**
  - Generated configs, profiles, traffic ledgers, linked local-source sidecars, and control secrets are atomically written with `0600` permissions, and subscription URLs live in the macOS Keychain under `app.meowoo`.
  - The dual-binary IPC socket (`ui.sock`) enforces `0600` permissions, symlink/non-socket refusal, and kernel `getpeereid` (`peer_cred()`) same-UID authentication on every connection; single-instance locking (`meowoo.lock`) uses `0600` + `O_NOFOLLOW` + `flock`.
  - macOS system proxy takeover tracks Meowoo's own settings per network service, asks before replacing another active proxy or PAC configuration, and restores cleanly on exit.
  - TUN mode runs through the privileged `meowoo-helper` daemon over versioned IPC. The helper rejects raw binary paths, verifies SHA-256 and `-v` / `-t` on official release archives, and restricts `allow-lan` CIDRs to private ranges.
- **Zero `unsafe` code across the workspace.** Workspace lints enforce `unsafe_code = "forbid"`, `await_holding_lock = "deny"`, and `dbg_macro = "deny"`, paired with a crate dependency DAG test across all 11 workspace crates.

---

## Measured memory

Electron and WebView proxy clients often use 200 to 400 MB or more of RAM before traffic flows. With the same-bundle dual-binary architecture, resident `meowoo` (hosting the native `NSMenu` tray with zero `Metal` / `QuartzCore` linkage) plus `meow` core uses only **16.8 MiB** combined physical footprint in `--background` mode. Opening the full `1280x820` Retina GPU window (`meowoo-window`) brings the 3-process total to **117.1 MiB**. Closing the main window exits `meowoo-window` completely (`0 B`), cutting client physical footprint by **89.0%** and returning the resident pair (`meowoo` + `meow`) to **19.6 MiB** combined.

Measurements from 5 interleaved isolated rounds using the `0.5.0` release binaries (median and min to max range):

| Mode | Resident `meowoo` `phys_footprint` | On-demand `meowoo-window` `phys_footprint` | `meow` core `phys_footprint` | Combined `phys_footprint` | Combined `ps -o rss=` |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **Menu bar background** (`--background`, native `NSMenu`, no window) | **10.7 MiB** (10.4 to 10.8 MiB) | **0 B** (not running) | **6.2 MiB** (5.9 to 6.6 MiB) | **16.8 MiB** (16.4 to 17.3 MiB) | **46.4 MiB** (46.0 to 46.9 MiB) |
| **Main window closed** (menu bar only, `meowoo-window` exited) | **12.1 MiB** (11.8 to 12.2 MiB) | **0 B** (exited) | **7.5 MiB** (7.4 to 7.7 MiB) | **19.6 MiB** (19.4 to 19.8 MiB) | **52.7 MiB** (52.5 to 52.7 MiB) |
| **Main window open** (`1280x820` Retina GPU window) | **12.2 MiB** (11.9 to 12.2 MiB) | **97.4 MiB** (94.8 to 101.9 MiB) | **7.5 MiB** (7.3 to 7.7 MiB) | **117.1 MiB** (114.4 to 121.4 MiB) | **139.6 MiB** (138.1 to 142.7 MiB) |

Environment, commands, and breakdown:

- **Machine.** Apple M1 Pro (10-core CPU, 16 GB unified memory), macOS 15.6.1 (24G90).
- **Binaries.** `cargo build --release -p meowoo -p meowoo-window` (`0.5.0`) supervising `meow` (`Meow Meta 0.30.0`); `otool -L target/release/meowoo` confirms zero `Metal`, `QuartzCore`, `AVFoundation`, or `IOSurface` linkage.
- **Reproducible commands** (each run uses a fresh short `MEOWOO_DATA_DIR`, an unused `MEOWOO_MIXED_PORT`, and `MEOWOO_NO_SYSPROXY=1` so host system proxy settings remain untouched):
  ```bash
  # Build both release binaries
  cargo build --release -p meowoo -p meowoo-window

  # 1. Menu bar background mode (resident meowoo + native NSMenu + meow core only)
  MEOWOO_DEV=1 MEOWOO_NO_SYSPROXY=1 MEOWOO_DATA_DIR=/tmp/mw-bg MEOWOO_MIXED_PORT=17901 \
    MEOWOO_CORE_BINARY="$(which meow)" target/release/meowoo --background

  # 2. Foreground main window mode (auto-spawns sibling meowoo-window; sample open state, then close window and settle 3s)
  MEOWOO_DEV=1 MEOWOO_NO_SYSPROXY=1 MEOWOO_DATA_DIR=/tmp/mw-fg MEOWOO_MIXED_PORT=17902 \
    MEOWOO_CORE_BINARY="$(which meow)" target/release/meowoo

  # 3. Automated resident lightweight baseline check (zero GPU linkage, 0600 ui.sock, zero window residual, footprint <= 20 MB)
  .agents/skills/verify-meowoo/scripts/verify-meowoo.sh resident-audit --run-id bench --release
  ```
- **Procedure and cold-start latency.** Each round alternated `--background` and foreground launches, waited for `ui.sock` to bind and `controller.sock` to answer `GET /version` with HTTP `200 OK` (median ready time **33.4 ms** [`29.0`–`44.0 ms`] in `--background` and **48.1 ms** [`44.9`–`52.2 ms`] in foreground including spawning `meowoo-window`), settled 3 seconds, re-checked `GET /version`, and sampled all live PIDs with macOS `proc_pid_rusage` (`RUsageInfoV4::ri_phys_footprint`, matching Activity Monitor and Meowoo's Overview page), `ps -o rss=`, and `footprint -p`. Closing `meowoo-window` settled 3 seconds with zero lingering window processes, followed by measuring on-demand reopen latency via `meowoo-window --socket <ui.sock> --first-pixels` (median end-to-end **164.1 ms** [`140.2`–`212.1 ms`], with ~`9.9 ms` GPU init and ~`11.0 ms` first frame).
- **Process-level GPU reclamation and memory breakdown.**
  - While the main window is open, all `2560x1640` Retina surfaces and Metal allocations stay isolated inside `meowoo-window` (`IOSurface` `48 MB`, `IOAccelerator (graphics)` `19 MB`, `Owned physical footprint (unmapped)` `6.4 MB`, and ~`21 MB` `MALLOC_*`).
  - Closing the window exits `meowoo-window` (`exit(0)`), returning 100% of GPU surfaces, Metal contexts, and text-layout allocations to macOS immediately. Resident `meowoo` links no GPU stack (`IOSurface` `0 B`, ~`6.8 MB` `MALLOC_*` plus system data segments). Across 5 consecutive single-instance open/close cycles, closed resident `meowoo` footprint stayed steady at `13.5` to `14.7 MiB` with zero lingering `meowoo-window` processes.
- **Silent idle CPU and wakeups.** Once the last `meowoo-window` disconnects, resident `meowoo` downgrades immediately to `Hibernate` (closing all 4 WebSocket streams and zeroing live rates while keeping change-only system proxy checks and low-frequency split accounting). Over an 8-second idle window, `--background` used **1.29 ms** CPU (**0.02%**) and **0.00** `pkg_idle_wkups/s`; after closing the main window, resident `meowoo` used **1.04 ms** CPU (**0.01%**) and **0.00** `pkg_idle_wkups/s`.
- **Scope note.** These figures measure the idle default bootstrap profile. Large rule sets, heavy DNS caches, and high concurrency increase `meow` core memory during active browsing. `ps -o rss=` exceeds `phys_footprint` because macOS RSS counts shared read-only system frameworks (such as AppKit and CoreFoundation), whereas `phys_footprint` tracks private dirty pages and GPU surfaces.

---

## Download and install

Prebuilt Apple Silicon macOS packages (with the `arm64` `meow` core binary bundled and `SHA256SUMS.txt`) are published on [GitHub Releases](https://github.com/xxxxzb/meowoo/releases):

- **Apple Silicon (M1 or later):** `Meowoo-<version>-macos-arm64.dmg` (or `.zip`)

Open the `.dmg` and drag **Meowoo.app** into `Applications`.

> [!NOTE]
> Release bundles are currently ad-hoc signed rather than notarized with an Apple Developer ID, so macOS Gatekeeper may block the first launch. You can allow Meowoo in either way:
> 1. **System Settings (recommended):** try opening **Meowoo.app** once, then open **System Settings -> Privacy & Security**, scroll to **Security**, and click **Open Anyway**.
> 2. **Terminal** (if macOS reports *"is damaged and can't be opened"* and **Open Anyway** does not appear):
>    ```bash
>    xattr -dr com.apple.quarantine /Applications/Meowoo.app
>    ```

---

## Keyboard shortcuts

| Shortcut | Action |
| :--- | :--- |
| `⌘1` – `⌘7` | Switch between Overview, Proxies, Connections, Stats, Rules, DNS, and Logs |
| `⌘,` or `⌘8` | Open Settings |
| `⌘F` | Focus the search bar on the current page (Proxies / Connections / Rules / DNS / Logs) |
| `⌘O` | Jump to Overview |
| `Esc` | Dismiss the connection inspector drawer, stats usage modal, or system-proxy takeover prompt |
| `⌘W` | Close the main window (`meowoo-window` exits to reclaim 100% of GPU memory while resident `meowoo` and `meow` keep running in the menu bar) |
| `⌘Q` | Forward `UiCommand::Quit` over `ui.sock` to quit Meowoo cleanly and tear down the supervised core and system proxy |

---

## Build from source

### Prerequisites

- **OS:** macOS 13.0+ (Apple Silicon only)
- **Toolchain:** Rust `stable` (pinned via [rust-toolchain.toml](rust-toolchain.toml)) and Xcode Command Line Tools
- **Proxy core:** `meow` (`>= 0.30` from [meow-rs](https://github.com/meow-rs/meow-rs)) on `PATH` or pointed to by `MEOWOO_CORE_BINARY` (falls back to `MEOW_CORE_BINARY` if unset or empty)

### Run locally

```bash
git clone https://github.com/xxxxzb/meowoo.git
cd meowoo

# Build both sibling binaries first (resident meowoo daemon + on-demand meowoo-window)
cargo build -p meowoo -p meowoo-window

# Recommended: isolated dev mode (separate single-instance lock, ui.sock, port, and data dir)
MEOWOO_DEV=1 MEOWOO_NO_SYSPROXY=1 MEOWOO_DATA_DIR=/tmp/meowoo-dev target/debug/meowoo

# Demo UI mode (built-in fixture data in meowoo-window, no resident daemon or core spawned)
MEOWOO_DEMO=1 cargo run -p meowoo-window

# Launch silently in the menu bar (Accessory daemon only, no meowoo-window or Dock icon)
MEOWOO_DEV=1 MEOWOO_NO_SYSPROXY=1 MEOWOO_DATA_DIR=/tmp/meowoo-dev target/debug/meowoo --background
```

### Package macOS `.app`, `.dmg`, and `.zip`

Run [scripts/package-macos.sh](scripts/package-macos.sh) to compile both `meowoo` and `meowoo-window` release binaries, render `AppIcon.icns`, bundle `meow`, ad-hoc sign, and verify the bundle:

```bash
# Build dist/Meowoo.app and install to /Applications/Meowoo.app
./scripts/package-macos.sh

# Build dist/Meowoo.app plus .dmg, .zip, and .sha256 checksums without installing
./scripts/package-macos.sh --no-install --dmg --zip

# Bundle a specific meow binary and launch immediately
./scripts/package-macos.sh --core /path/to/meow --open
```

### Environment variables

| Variable | Description |
| :--- | :--- |
| `MEOWOO_DEV=1` | Isolated dev profile (`Meowoo-Dev` data dir, dev port `Port::DEV_MIXED`, and isolated login-item / app-update / helper policies) |
| `MEOWOO_DEMO=1` | Render built-in demo state in `meowoo-window` without connecting to a resident daemon or starting a live `meow` core |
| `MEOWOO_CORE_BINARY=<path>` | Explicit path to the `meow` core binary (falls back to `MEOW_CORE_BINARY` when unset or empty) |
| `MEOWOO_DATA_DIR=<dir>` | Override the application data directory (default `~/Library/Application Support/Meowoo`, storing `config.yaml`, `controller.sock`, `ui.sock`, `meowoo.lock`, `meow.pid`, `settings.json`, `traffic_ledger.json`, and `profiles/`) |
| `MEOWOO_MIXED_PORT=<port>` | Override the HTTP and SOCKS5 mixed port (`>= 1024`) |
| `MEOWOO_NO_SYSPROXY=1` | Explicitly disable host macOS system proxy reads/writes by injecting a side-effect-free in-memory backend (recommended with `MEOWOO_DEV=1` or custom `MEOWOO_DATA_DIR`) |
| `MEOWOO_NO_WINDOW=1` | Equivalent to `--background`; keeps resident `meowoo` from auto-spawning `meowoo-window` on startup |
| `MEOWOO_NO_TRAY=1` | Skip registering the native `NSStatusItem` (for headless automated runs so the host menu bar stays untouched) |
| `MEOWOO_WINDOW_BIN=<path>` | Override the `meowoo-window` binary path spawned by resident `meowoo` (defaults to sibling `meowoo-window`) |
| `MEOWOO_CODESIGN_IDENTITY=<id>` | Signing identity for `scripts/package-macos.sh` (default `-`, ad-hoc) |

---

## Architecture

Meowoo uses a **same-bundle dual-binary architecture** (`Meowoo.app/Contents/MacOS/meowoo` + `Meowoo.app/Contents/MacOS/meowoo-window`):

```text
Meowoo.app/Contents/MacOS/
├── meowoo          (resident Accessory daemon · zero rune / Metal / QuartzCore linkage)
│   ├── meowoo-tray (pure native macOS NSStatusItem + unified NSMenu)
│   ├── meowoo-core-manager / meowoo-core-client / meowoo-platform
│   │   ├── controller.sock (0600 Bearer secret) ──▶ meow proxy core
│   │   └── helper.sock (versioned IPC)          ──▶ meowoo-helper (privileged TUN daemon)
│   └── ui.sock (0600 + getpeereid same-UID check + flock single-instance meowoo.lock)
│         ▲
│         │ length-prefixed JSON frames (PROTOCOL_VERSION=1)
│         ▼
└── meowoo-window   (on-demand GPU window binary · exits 0 on close, 100% memory reclaimed)
    └── meowoo-ui   (only crate allowed to depend on rune · 8 pages + unified dark/light theme)
```

The workspace is split into **11 crates** with dependency boundaries enforced by [architecture_dag.rs](crates/meowoo/tests/architecture_dag.rs):

| Crate | Responsibility | Boundary rule |
| :--- | :--- | :--- |
| [`meowoo`](crates/meowoo) | Resident `Accessory` daemon, Tokio backend actor, `ui.sock` IPC server, and `flock` single-instance lock | Zero direct or transitive `rune` / `meowoo-ui` deps; zero GPU framework linkage |
| [`meowoo-window`](crates/meowoo-window) | Thin on-demand GPU window binary bridging `meowoo-ui` over `ui.sock` and hosting Rune headless verification | Depends on `meowoo-ui` + `meowoo-ipc`; must not depend on `tokio`, `meowoo-tray`, or core crates |
| [`meowoo-ui`](crates/meowoo-ui) | All 8 pages, Obsidian Slate / Cool Porcelain dual-mode theme, headless menubar preview card, and UI unit & headless Rune regression tests | **Only** crate allowed to depend on `rune`; must not depend on `meowoo-tray` / `tray-icon` / `objc2` |
| [`meowoo-tray`](crates/meowoo-tray) | Pure native macOS `NSStatusItem` template icon, unified `NSMenu` (with dynamic proxy-group submenus), and `Accessory` AppKit loop | Zero `rune` / `meowoo-ui` deps; hosted strictly by resident `meowoo` |
| [`meowoo-ipc`](crates/meowoo-ipc) | Versioned `ui.sock` protocol, length-prefixed JSON framing, macOS `sun_path` short-hash resolver, and sync client | Pure protocol + std client (zero `rune`, `tokio`, `meowoo-ui`, or `meowoo-tray` deps) |
| [`meowoo-model`](crates/meowoo-model) | Pure domain types, lenient API schemas, traffic split/usage engine, and `CoreMachine` supervisor state machine | Depends only on `serde` (no I/O, async, or UI) |
| [`meowoo-core-manager`](crates/meowoo-core-manager) | Versioned core storage, config generation, offline URI conversion, process supervisor, and release client | UI-independent |
| [`meowoo-core-client`](crates/meowoo-core-client) | mihomo-compatible REST and WebSocket client over Unix socket or loopback TCP | UI-independent |
| [`meowoo-platform`](crates/meowoo-platform) | Safe macOS system proxy, Keychain, login item, offline Ed25519 app updater, physical memory sampling, Finder reveal, and exit IP lookup | Platform abstraction |
| [`meowoo-helper`](crates/meowoo-helper) | Privileged TUN daemon with archive SHA-256 checks and LAN CIDR allowlist | Isolated privilege boundary |
| [`meowoo-helper-proto`](crates/meowoo-helper-proto) | Versioned IPC protocol between `meowoo` and `meowoo-helper` | Shared protocol types |

See [docs/meowoo-design.md](docs/meowoo-design.md) for the UI design tokens and layout notes.

---

## Testing and verification

For same-repository code PRs, the owner runs `./scripts/ci.sh --push --report` on a trusted Apple Silicon Mac. GitHub verifies the result against the merge tree. Run `./scripts/release-macos.sh --prepare` to build and verify a DMG and ZIP locally without installing or uploading them. See the [contribution and release guide](CONTRIBUTING.md).

```bash
# Full local CI (fmt, check, clippy -D warnings, workspace tests, resident-audit, 8-page 960x640 chrome audit, dual-binary live-e2e)
./scripts/ci.sh

# Exhaustive BFS formal model check of the core supervisor state machine
cargo test -p meowoo-model --test formal_core_machine -- --nocapture

# Build both binaries, inspect built-in Rune headless scenes, and render an offscreen snapshot
cargo build -p meowoo -p meowoo-window
target/debug/meowoo-window --list-scenes
target/debug/meowoo-window --scene overview --size 1280x820 --chrome --snap /tmp/overview.png

# Run the standalone resident lightweight audit (zero GPU linkage, 0600 ui.sock, zero window residual, footprint <= 20 MB)
.agents/skills/verify-meowoo/scripts/verify-meowoo.sh resident-audit --run-id local-check
```

---

## Contributing and security

- Contributions are welcome. Read [CONTRIBUTING.md](CONTRIBUTING.md) for local setup, architecture constraints, and PR checklists.
- To report a security issue privately, follow [SECURITY.md](SECURITY.md).

---

## License

Licensed under the **MIT License**. See [LICENSE](LICENSE) for details.
