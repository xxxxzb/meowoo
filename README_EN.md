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

**[Download ↗](https://github.com/xxxxzb/meowoo/releases/latest)** · [Install](#download-and-install) · [Import profiles](#importing-and-switching-profiles) · [Usage forecasts](#traffic-tracking-and-usage-forecasts) · [Screenshots](#screenshots) · [Updates](#app-and-core-updates) · [Performance](#performance-and-memory) · [Build](#build-from-source)

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/overview-dark.png">
  <img src="docs/screenshots/overview-light.png" alt="Overview with live traffic, proxy chain, exit node and subscription usage" width="100%" />
</picture>

</div>

## Why the name "Meowoo"?

**Meowoo** comes from the [meow-rs](https://github.com/meow-rs/meow-rs) core underneath, with a gentle extra `"oo"` stretched onto the end—a soft, playful *"meowoo~"*.

## Download and install

Meowoo runs on **Apple Silicon Macs with macOS 13 or later**. Version 0.11.0 includes [meow-rs](https://github.com/meow-rs/meow-rs) v0.30.0.

1. Download the file ending in `macos-arm64.dmg` or `macos-arm64.zip` from [GitHub Releases](https://github.com/xxxxzb/meowoo/releases/latest). Open the disk image or unzip the archive, then drag **Meowoo.app** into Applications.
2. Open **Settings → Subscriptions → Add subscription** (设置 → 订阅 → 添加订阅). Paste a subscription URL or choose a local Clash / mihomo YAML file. Check the preview and select **Import and activate** (导入并启用).
3. Pick a node in **Proxies** (代理). Turn on **System Proxy** for apps that follow macOS proxy settings. Enabling **TUN** for the first time prompts you to install the privileged helper.
4. Check the route, exit address and live traffic in **Overview** (概览). The core keeps running when you close the window. Use the paw icon in the menu bar to switch routes.

The upper-left corner of the main window and the first line of the paw menu show the listening port. If that port is busy at startup, Meowoo waits and retries the same port. To choose another port, click **Change port** (修改端口) at the top of the window.

Enable **Settings → General → Open at Login** (设置 → 通用 → 登录时打开) to start Meowoo quietly in the menu bar. An in-place upgrade migrates an enabled, approved legacy login item to the bundled agent. macOS may show a notification during migration. Meowoo removes the old configuration only after the new agent is enabled.

<details>
<summary>Verify your download and open the app for the first time</summary>

Run this command in your download directory and compare the result with the matching entry in `SHA256SUMS.txt` on the same release page. For a ZIP download, substitute the `.zip` filename.

```bash
shasum -a 256 Meowoo-0.11.0-macos-arm64.dmg
```

The app is ad-hoc signed and has yet to be notarized by Apple. If macOS blocks the first launch, verify the source and checksum before looking for **Open Anyway** in System Settings → Privacy & Security.

</details>

## Importing and switching profiles

Paste a subscription URL, node link or YAML into the empty **Proxies** page or **Settings → Subscriptions → Add subscription**. You can also choose or drop a file. Check the source and node count in the preview. **Import only** (仅导入) keeps the current route. **Import and activate** (导入并启用) switches profiles. Both leave the System Proxy and TUN switches unchanged.

- **Choose a node** by region, multiplier, favorites or recent use. The menu bar lets you switch profiles, select a favorite node or copy shell commands for the proxy.
- **Change the source** under **Settings → Subscriptions → Edit**. Leave the source blank to rename the profile. Changing the source clears the previous manual usage calibration. Check the new plan’s allowance and reset day.
- **Delete a subscription** from **More**. Review the affected preferences and fallback profile first. Deleting a subscription removes its URL from Keychain and leaves your original local file intact.

**Supported share links**

`ss://`, `trojan://`, `vless://`, `vmess://`, `hysteria2://`, `hy2://`, `anytls://`. Meowoo can also read plain text and Base64 subscription lists. Subscription URLs are stored in macOS Keychain.

## Rules and DNS

Use **Rules** to add, move or disable rules. Meowoo saves edits per subscription and leaves the source YAML intact. New ordinary rules go before the first enabled catch-all rule.

If rules disappear after an import or refresh, check for conflicting fields in `rule-providers`. Use paths like `providers/file.yaml` for local rule sets. The core resolves these paths relative to its working directory. In standard mode this puts the files under `home/providers/` in Meowoo’s data directory. The privileged TUN helper uses a separate `MeowooHelper/home/providers/` directory. The two modes do not share local files. Meowoo suspends rules that depend on rejected providers and removes invalid references from DNS policies. Valid members of a shared policy stay active. Fix the profile and refresh it to restore saved priorities and disabled states.

## Checking your route and troubleshooting a site

**Overview** shows whether Meowoo is listening locally, managing the system proxy or using TUN. To hide upload and download speeds next to the paw, turn off **Show speed in menu bar** (菜单栏显示网速) in **Settings → General**. Live traffic remains visible in the app. To use the proxy in one app, open the paw menu and choose **Port → Copy proxy address** (端口 → 复制代理地址). Paste the address into that app’s proxy settings. The exit check reaches Cloudflare through the local proxy and reports the address for that request. Turn off automatic checks in **Settings → General** for manual checks only.

Open **DNS → Website diagnostics** (网站诊断) and type a domain. Meowoo queries DNS and sends an HTTPS HEAD request through the local proxy. The result distinguishes connections observed during the check from rule estimates. From a connection, jump to its matching rule or logs, look up its domain or draft a new rule.

Before sharing a screenshot, enable **Screenshot privacy mode** (截图隐私模式) in **Settings → General** (设置 → 通用). The window shows a read-only summary until you leave privacy mode. In **Logs**, pause the stream and filter by level or search by time, module or message. Expand an entry to preview the redacted text before copying it.

## Traffic tracking and usage forecasts

Some subscription links work only once. Others expire after five minutes. Once you’ve imported a profile, Meowoo can keep tracking proxy traffic on this Mac even if the original link no longer returns usage data.

Traffic totals follow local calendar days. Historical rankings cover sampled connections and can miss short connections. Domain history is off by default. Opt in from the domain ranking to retain up to 90 days of data on this Mac. Turning it off clears recorded domains and keeps other totals.

**Stats → Subscription usage** (统计 → 订阅用量) shows the remaining allowance, daily budget and forecast for the selected subscription. Viewing another plan leaves the active route unchanged. Set the monthly reset day and fixed UTC offset to match your provider. The default is UTC. Threshold checks continue while the window is closed. System notifications are optional.

- **If you’ve synced usage during this billing cycle**, Meowoo adds subsequent local proxy traffic to the last known total. After a reset, it estimates usage from local traffic and node multipliers for the new cycle until the next sync.
- **If your provider supplies no usage data**, set your allowance and monthly reset day. Meowoo can account for different node multipliers.
- **If you share a plan across devices**, calibrate the estimate with the total from your provider’s dashboard. Calibration lasts until the next billing reset. If sync fails after the reset, the estimate starts at zero and counts only this Mac’s proxy traffic in the new cycle. Later traffic from other devices won’t appear automatically. Your provider determines the final bill.

In the example below, the Mac has used 164 GB of a 200 GB allowance by day 18. The remaining 36 GB gives you **3 GB per day** for the next 12 days. At the current average of 9.11 GB per day, you’d run out in about **4 days** and exceed the monthly allowance by 73.33 GB.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/stats-dark.png">
  <img src="docs/screenshots/stats-light.png" alt="Local usage estimate, cycle forecast and node multipliers" width="100%" />
</picture>

## Screenshots

The eight main views use the built-in demo data in v0.10.5 and follow your GitHub color scheme.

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

Manage each update separately in **Settings → App and core** (设置 → 应用与内核). **Stable / Alpha** applies only to the core.

With **自动检查并后台准备更新** enabled, Meowoo checks for app updates after launch and every 12 hours. It verifies the Ed25519 signature for your platform in `meowoo-update-manifest.json`. The signature covers the version, architecture, ZIP filename, size and SHA-256 digest. Meowoo checks the size and digest after downloading the ZIP. You’ll see a restart prompt when the update is ready.

| Action | What to expect |
| --- | --- |
| **Restart app** (重启应用) | The new app takes over the running core, keeping its port and active connections. An open window returns to the same page. A background session stays in the background. |
| **Upgrade core** (升级内核) | The old core keeps running through download, validation and authorization. You can cancel authorization and retry later. The switch may interrupt connections briefly. If validation fails, Meowoo attempts a rollback. |

After an app update, the System Proxy and TUN switches reflect the confirmed state. If the core needs to restart and the port is busy, Meowoo waits and retries on that port. You can also change it in **Settings → Network**.

When updating from v0.10.0 or earlier, the outgoing app may still stop the core once.

![Separate app and core update controls in Settings](docs/screenshots/update-dark.png)

## Performance and memory

We alternated v0.10.5 with the pre-refactor [548a371](https://github.com/xxxxzb/meowoo/commit/548a371510eef718fac6f12c0dfa450a324d1537) for 35 rounds on an Apple M1 Pro running macOS 15.6.1. Throughput across 31 local operations ranged from **2.06× to 163.85×** the baseline. Strict parsing saw the smallest gain and handling duplicate subscription names saw the largest. These measurements cover local computation with fixed inputs. Network speed depends on the route and provider.

| Operation | Throughput vs. baseline |
| --- | ---: |
| Aggregate today’s traffic and rule hits for Overview | 10.10× |
| Parse a subscription and build the runtime configuration | 3.21× |
| Merge connection snapshots when the queue is full | 3.06× |
| Build a tray menu snapshot for 512 shuffled nodes | 2.31× |

One second after the 24th window close, the median physical footprint of the resident `meowoo` process fell from **7.47 MiB to 4.53 MiB** across six runs per build. The tests disabled the tray and system proxy and excluded the core, window and privileged helper processes.

See [all 31 results, coverage and reproduction steps](docs/refactoring-measurements.md).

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

- Use an Apple Silicon Mac with macOS 13 or later. Install Xcode, its command line tools and Rust [stable](rust-toolchain.toml). Checks and packaging also require `uv` and `jq`.
- The UI demo runs without a core. For the full app, use the verification script below or put `meow` 0.30 or later on `PATH`.

### Run locally

```bash
git clone https://github.com/xxxxzb/meowoo.git
cd meowoo

# Preview the UI with demo data, without starting the daemon or core
MEOWOO_DEMO=1 cargo run -p meowoo-window

# Download and verify the pinned core, then build the daemon and window
MEOWOO_CORE_BINARY="$(./scripts/verified-core.sh)" && export MEOWOO_CORE_BINARY
cargo build -p meowoo -p meowoo-window

# Use the development data directory and port with host proxy changes disabled
MEOWOO_DEV=1 MEOWOO_NO_SYSPROXY=1 target/debug/meowoo

# Start in the menu bar only
MEOWOO_DEV=1 MEOWOO_NO_SYSPROXY=1 target/debug/meowoo --background
```

### Package macOS `.app`, `.dmg`, and `.zip`

Use [release-macos.sh](scripts/release-macos.sh) with `--prepare` to build and verify a DMG, a ZIP and their `.sha256` files in `dist/`. This step runs locally without installing or uploading the app.

```bash
./scripts/release-macos.sh --prepare

# For custom builds, the lower-level script installs the app unless you pass --no-install
./scripts/package-macos.sh --no-install --dmg --zip
./scripts/package-macos.sh --help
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
| `TOKIO_WORKER_THREADS=<n>` | Set the daemon’s async worker count (default 4). The separate core handles proxy traffic. |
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
│   │   └── /var/run/meowoo-helper.sock (versioned IPC) ──▶ meowoo-helper (privileged TUN daemon)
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
| [`meowoo-window`](crates/meowoo-window) | Thin on-demand GPU window binary bridging `meowoo-ui` over `ui.sock` and hosting Rune headless verification | Direct workspace dependencies are `meowoo-ui`, `meowoo-ipc` and `meowoo-model`. No dependencies on `tokio`, `meowoo-tray`, or core crates |
| [`meowoo-ui`](crates/meowoo-ui) | All 8 pages, Obsidian Slate / Cool Porcelain dual-mode theme, headless menubar preview card, and UI unit & headless Rune regression tests | **Only** crate allowed to depend on `rune`; must not depend on `meowoo-tray` / `tray-icon` / `objc2` |
| [`meowoo-tray`](crates/meowoo-tray) | Pure native macOS `NSStatusItem` template icon, unified `NSMenu` (with dynamic proxy-group submenus), and `Accessory` AppKit loop | Zero `rune` / `meowoo-ui` deps; hosted strictly by resident `meowoo` |
| [`meowoo-ipc`](crates/meowoo-ipc) | Versioned `ui.sock` protocol, length-prefixed JSON framing, macOS `sun_path` short-hash resolver, and sync client | Pure protocol + std client (zero `rune`, `tokio`, `meowoo-ui`, or `meowoo-tray` deps) |
| [`meowoo-model`](crates/meowoo-model) | Pure domain types, lenient API schemas, traffic split/usage engine, and the `CoreMachine` and `AppUpdateMachine` state machines | Depends only on `serde` (no I/O, async, or UI) |
| [`meowoo-core-manager`](crates/meowoo-core-manager) | Versioned core storage, config generation, offline URI conversion, process supervisor, and release client | UI-independent |
| [`meowoo-core-client`](crates/meowoo-core-client) | mihomo-compatible REST and WebSocket client over Unix socket or loopback TCP | UI-independent |
| [`meowoo-platform`](crates/meowoo-platform) | Safe macOS system proxy, Keychain, login item, offline Ed25519 app updater, physical memory sampling, Finder reveal, and exit IP lookup | Platform abstraction |
| [`meowoo-helper`](crates/meowoo-helper) | Privileged TUN daemon with archive SHA-256 checks and LAN CIDR allowlist | Isolated privilege boundary |
| [`meowoo-helper-proto`](crates/meowoo-helper-proto) | Versioned IPC protocol between `meowoo` and `meowoo-helper` | Shared protocol types |

See [docs/meowoo-design.md](docs/meowoo-design.md) for the UI design tokens and layout notes.

---

## Testing and verification

For same-repository code PRs, the owner runs `./scripts/ci.sh --push --report` on a trusted Apple Silicon Mac. GitHub checks the result against the commit and merge tree. See the [contribution and release guide](CONTRIBUTING.md).

```bash
# Check all workspace targets, then run full local CI as needed
cargo check --workspace --all-targets
./scripts/ci.sh

# Exhaustively check the core supervisor and app update state machines
cargo test -p meowoo-model --test formal_core_machine --test formal_app_update_machine -- --nocapture

# Measure production code and hot paths. The benchmark needs the baseline commit and cached dependencies
uv run scripts/production-lines.py
uv run scripts/bench-hot-paths.py --rounds 35 --check

# Build both binaries, inspect built-in Rune headless scenes, and render an offscreen snapshot
cargo build -p meowoo -p meowoo-window
target/debug/meowoo-window --list-scenes
target/debug/meowoo-window --scene overview-chain --size 1280x1160 --at 0.2 --chrome --snap target/overview-dark.png
target/debug/meowoo-window --scene overview-chain-light --size 1280x1160 --at 0.2 --chrome --snap target/overview-light.png
target/debug/meowoo-window --scene stats-usage-estimate --size 1280x1056 --at 0.2 --chrome --snap target/stats-dark.png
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
