<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/hero-dark.png">
  <source media="(prefers-color-scheme: light)" srcset="docs/screenshots/hero-light.png">
  <img alt="Meowoo～ — Native macOS Proxy · Pure Rust" src="docs/screenshots/hero-light.png" width="760" />
</picture>

**Meowoo is a native macOS proxy client written in Rust.**

Even after a subscription link expires, Meowoo can track proxy traffic on your Mac and estimate whether your data will last until the next reset.

[简体中文](README.md) | **English**

![macOS 13+ Apple Silicon](https://img.shields.io/badge/macOS-13.0%2B%20Apple%20Silicon-0c0e15?style=flat-square&logo=apple&logoColor=8d92ff)
![Rust 2024](https://img.shields.io/badge/Rust-Edition%202024-0c0e15?style=flat-square&logo=rust&logoColor=8d92ff)
[![License MITNC-1.0](https://img.shields.io/badge/License-MITNC--1.0-5b5fe0?style=flat-square)](LICENSE)

**[Download ↗](https://github.com/xxxxzb/meowoo/releases/latest)** · [Usage forecasts](#traffic-tracking-and-usage-forecasts) · [Get started](#download-and-install) · [Screenshots](#screenshots) · [Updates](#app-and-core-updates) · [Build](#build-from-source)

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/overview-dark.png">
  <img src="docs/screenshots/overview-light.png" alt="Overview with live traffic, proxy chain, exit node and subscription usage" width="100%" />
</picture>

</div>

## Why the name "Meowoo"?

**Meowoo** comes from the [meow-rs](https://github.com/meow-rs/meow-rs) core underneath, with a gentle extra `"oo"` stretched onto the end—a soft, playful *"meowoo~"*.

## Importing and switching profiles

Paste a subscription URL, node link or YAML into **Proxies** or **Settings → Subscriptions**. You can also choose or drop a file. The preview shows the source and node count. Choose whether to activate the profile now or keep it for later. System proxy takeover requires a separate action. Deleting a subscription shows the affected preferences and fallback profile and keeps your source file intact.

Filter nodes by region, multiplier, favorites or recent use. From the menu bar you can switch profiles, select a favorite node or copy the current proxy address and shell commands.

## Checking your route and troubleshooting a site

**Overview** shows whether Meowoo is listening locally, managing the system proxy or using TUN. The exit check reaches Cloudflare through the local proxy and reports the address for that request. Turn off automatic checks in **Settings → General** for manual checks only.

Open **Overview → Website diagnostics** and type a domain. Meowoo queries DNS and sends an HTTPS HEAD request through the local proxy. The result distinguishes connections observed during the check from rule estimates. From a connection, jump to its matching rule or logs, look up its domain or draft a new rule. New ordinary rules go before the first enabled catch-all rule. You can still move them manually.

Use **截图隐私** on Overview before sharing a screenshot. The window shows a read-only summary until you leave privacy mode. Expand individual log entries to preview the redacted copy.

## Traffic tracking and usage forecasts

Some subscription links work only once. Others expire after five minutes. Once you’ve imported a profile, Meowoo can keep tracking proxy traffic on this Mac even if the original link no longer returns usage data.

Traffic totals follow local calendar days. Historical rankings cover sampled connections and can miss short connections. Domain history is off by default. Opt in from the domain ranking to retain up to 90 days of data on this Mac. Turning it off clears recorded domains and keeps other totals.

**Stats → Subscription usage** (统计 → 订阅用量) shows the remaining allowance, daily budget and forecast for the selected subscription. Viewing another plan leaves the active route unchanged. Set the monthly reset day and fixed UTC offset to match your provider. The default is UTC. Threshold checks continue while the window is closed. System notifications are optional.

- **If you’ve synced usage before**, Meowoo adds subsequent local traffic to the last known total.
- **If your provider supplies no usage data**, set your allowance and monthly reset day. Meowoo can account for different node multipliers.
- **If you share a plan across devices**, calibrate the estimate with the total from your provider’s dashboard. Later traffic from other devices won’t appear automatically. Your provider determines the final bill.

In this example, 164 GB of a 200 GB plan is already gone on day 18, leaving 36 GB. At that pace, projected usage for the 30-day cycle is **273.33 GB**, or **73.33 GB over the limit**.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/stats-dark.png">
  <img src="docs/screenshots/stats-light.png" alt="Local usage estimate, cycle forecast and node multipliers" width="100%" />
</picture>

## Download and install

Meowoo runs on **Apple Silicon Macs with macOS 13 or later**. The app includes the proxy core.

1. Download the file ending in `macos-arm64.dmg` from [GitHub Releases](https://github.com/xxxxzb/meowoo/releases/latest). Open it and drag **Meowoo.app** into Applications.
2. Go to **Settings → Subscriptions → Add subscription** (设置 → 订阅 → 添加订阅). Paste a subscription URL or select a local YAML file. Meowoo parses Clash / mihomo profiles and share links locally.
3. Select a node in **Proxies** (代理) and turn on **System Proxy** in the top right. For TUN mode, install the privileged helper when prompted.
4. Check the exit node and live traffic in **Overview** (概览).

Click the paw icon in the menu bar to switch nodes. When Meowoo handles traffic, live upload and download speeds appear beside the paw. Close the window and [meow-rs](https://github.com/meow-rs/meow-rs) keeps routing traffic.

The release page also offers a ZIP and `SHA256SUMS.txt`. The app is ad-hoc signed and has yet to be notarized by Apple. If macOS blocks the first launch, verify the source and checksum before looking for **Open Anyway** in System Settings → Privacy & Security.

**Supported share links**

`ss://`, `trojan://`, `vless://`, `vmess://`, `hysteria2://`, `hy2://`, `anytls://`. Meowoo can also read plain text and Base64 subscription lists. Subscription URLs are stored in macOS Keychain.

## Screenshots

The eight main views use the built-in demo data in v0.10.1 and follow your GitHub color scheme.

### Proxy chain example

Suppose you want to reach ChatGPT via a node in Hong Kong and an exit in Los Angeles. The Overview screenshot at the top shows this route.

In **Proxies → Proxy chain** (代理 → 链式代理), select an exit and then an upstream node or group from the same subscription. This affects all rules using that exit.

Overview infers the path from the configuration and current selections. Dynamic groups may route traffic differently. Use **链路测速** to test end-to-end latency or **恢复订阅配置** to undo the local override.

<table>
  <tr>
    <td width="50%" valign="top">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/proxies-dark.png">
        <img src="docs/screenshots/proxies-light.png" alt="Proxies · Filter by region, test latency and select a node for a group" width="100%" />
      </picture>
      <br /><b>Proxies</b> · Filter by region, test latency and select a node for a group
    </td>
    <td width="50%" valign="top">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/drawer-dark.png">
        <img src="docs/screenshots/drawer-light.png" alt="Connections · Inspect the process, matching rule and route for a connection" width="100%" />
      </picture>
      <br /><b>Connections</b> · Inspect the process, matching rule and route for a connection
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/rules-dark.png">
        <img src="docs/screenshots/rules-light.png" alt="Rules · Check hit counts, reorder rules or disable a single rule" width="100%" />
      </picture>
      <br /><b>Rules</b> · Check hit counts, reorder rules or disable a single rule
    </td>
    <td width="50%" valign="top">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/dns-dark.png">
        <img src="docs/screenshots/dns-light.png" alt="DNS · Look up a domain, inspect Fake-IP records and check latency" width="100%" />
      </picture>
      <br /><b>DNS</b> · Look up a domain, inspect Fake-IP records and check latency
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/logs-dark.png">
        <img src="docs/screenshots/logs-light.png" alt="Logs · Filter by level or keyword and pause the stream to inspect errors" width="100%" />
      </picture>
      <br /><b>Logs</b> · Filter by level or keyword and pause the stream to inspect errors
    </td>
    <td width="50%" valign="top">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/settings-dark.png">
        <img src="docs/screenshots/settings-light.png" alt="Settings · Manage subscriptions, the proxy port, system proxy and TUN mode" width="100%" />
      </picture>
      <br /><b>Settings</b> · Manage subscriptions, the proxy port, system proxy and TUN mode
    </td>
  </tr>
</table>

## App and core updates

Open **Settings → App and core** (设置 → 应用与内核) and choose what to update.

| Action | What to expect |
| --- | --- |
| **Restart app** (重启应用) | The new app takes over the running core, keeping its port and active connections. An open window returns to the same page. A background session stays in the background. |
| **Upgrade core** (升级内核) | The old core keeps running through download, validation and authorization. You can cancel authorization and retry later. The switch may interrupt connections briefly. If validation fails, Meowoo attempts a rollback. |

After an app update, the System Proxy and TUN switches reflect the confirmed state. If the core needs to restart and the port is busy, Meowoo waits and retries on that port. You can also change it in **Settings → Network**.

When updating from v0.10.0 or earlier, the outgoing app may still stop the core once.

![Separate app and core update controls in Settings](docs/screenshots/update-dark.png)

## Measured memory

Across three isolated runs of the v0.10.1 release on an Apple M1 Pro with macOS 15.6.1, the window process exited each time. Two seconds after closing the window, the resident `meowoo` process had a median physical footprint of **5.14 MiB** (range 4.99–5.17 MiB).

The [resident audit](.agents/skills/verify-meowoo/scripts/verify-meowoo.sh) disables the menu bar icon and system proxy. This measurement covers the resident process alone and excludes the proxy core and privileged helper.

## Keyboard shortcuts

| Shortcut | Action |
| :--- | :--- |
| `⌘1` – `⌘7` | Switch between Overview, Proxies, Connections, Stats, Rules, DNS, and Logs |
| `⌘,` or `⌘8` | Open Settings |
| `⌘F` | Focus the search bar on the current page (Proxies / Connections / Rules / DNS / Logs) |
| `⌘O` | Jump to Overview |
| `Esc` | Dismiss the connection inspector drawer, stats usage modal, or system-proxy takeover prompt |
| `⌘W` | Close the window and keep the menu bar and core running |
| `⌘Q` | Quit Meowoo, stop the core and release the system proxy |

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
│         │ length-prefixed JSON frames (PROTOCOL_VERSION=4)
│         ▼
└── meowoo-window   (on-demand GPU window binary · exits when the window closes)
    └── meowoo-ui   (only crate allowed to depend on rune · 8 pages + unified dark/light theme)
```

The window and resident must use the same IPC version. The window sends only the preference being edited and its target subscription. To save or clear usage preferences, the resident stages the change in the ledger and atomically replaces the settings file. The window waits for a matching receipt. After an interruption, the resident uses the saved settings to decide whether to replay the staged change. Each subscription owns its preferences in memory. The JSON file retains the six legacy maps.

IPC v4 reserves queue space for command results. Under pressure it coalesces high-frequency snapshots and drops excess logs. A window that exhausts the reliable queue disconnects. Reopening it fetches current state without replaying old receipts. Closing the last window releases foreground caches such as connections, logs and DNS results. The resident continues to manage the proxy, account for traffic and update the tray.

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
target/debug/meowoo-window --scene overview-chain --size 1280x1040 --at 1 --chrome --snap target/overview-dark.png
target/debug/meowoo-window --scene overview-chain-light --size 1280x1040 --at 1 --chrome --snap target/overview-light.png
target/debug/meowoo-window --scene settings-update-resumed --size 1280x820 --at 1 --crop settings-app-update-section --snap target/update-dark.png

# Run the standalone resident lightweight audit (zero GPU linkage, 0600 ui.sock, zero window residual, footprint <= 20 MB)
cargo build --release -p meowoo -p meowoo-window
.agents/skills/verify-meowoo/scripts/verify-meowoo.sh resident-audit --release --run-id local-check
```

---

## Contributing and security

- Contributions are welcome. Read [CONTRIBUTING.md](CONTRIBUTING.md) for local setup, architecture constraints, and PR checklists.
- To report a security issue privately, follow [SECURITY.md](SECURITY.md).

---

## License

The current Meowoo source uses the [MIT + NO CLAUDE License (MITNC-1.0)](LICENSE). Eligible users may use, modify, distribute and sell the work. Section 2 excludes Anthropic and the other parties it defines. Redistributions must retain the copyright and permission notices and carry forward the Section 2 restrictions.

This is a source-available license. Its exclusions conflict with section 5 of the [Open Source Definition](https://opensource.org/osd). [v0.10.1](https://github.com/xxxxzb/meowoo/blob/v0.10.1/LICENSE) and earlier releases retain their original licenses. The bundled meow-rs core and other third-party components remain under their own licenses.
