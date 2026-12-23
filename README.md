<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/hero-dark.png">
  <source media="(prefers-color-scheme: light)" srcset="docs/screenshots/hero-light.png">
  <img alt="Meowoo～ — Native macOS Proxy · Pure Rust" src="docs/screenshots/hero-light.png" width="760" />
</picture>

**一只安静待在 macOS 菜单栏里的纯 Rust 原生代理小猫，轻巧托管 [meow-rs](https://github.com/meow-rs/meow-rs) 内核。**

**简体中文** | [English](README_EN.md)

![macOS 13+ Apple Silicon](https://img.shields.io/badge/macOS-13.0%2B%20Apple%20Silicon-0c0e15?style=flat-square&logo=apple&logoColor=8d92ff)
![Rust 2024](https://img.shields.io/badge/Rust-Edition%202024-0c0e15?style=flat-square&logo=rust&logoColor=8d92ff)
![UI Rune](https://img.shields.io/badge/UI-Rune%20(GPU)-0c0e15?style=flat-square&labelColor=0c0e15&color=5b5fe0)
![Theme Obsidian Slate & Cool Porcelain](https://img.shields.io/badge/Theme-Obsidian%20Slate%20%2F%20Cool%20Porcelain-0c0e15?style=flat-square&labelColor=0c0e15&color=5b5fe0)
![License MIT](https://img.shields.io/badge/License-MIT-0c0e15?style=flat-square&color=5b5fe0)

[界面预览](#界面预览) · [为什么选 Meowoo](#为什么选-meowoo) · [实测内存占用](#实测内存占用) · [下载与安装](#下载与安装) · [从源码构建](#从源码构建) · [架构设计](#架构设计) · [参与贡献](#参与贡献与安全)

<br />

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/overview-dark.png">
  <source media="(prefers-color-scheme: light)" srcset="docs/screenshots/overview-light.png">
  <img alt="Meowoo 概览" src="docs/screenshots/overview-dark.png" width="100%" />
</picture>

</div>

---

## 为什么叫 Meowoo

**Meowoo** 源于底层托管的 [meow-rs](https://github.com/meow-rs/meow-rs) 内核，在 `Meow` 后面多拖了一点尾音，念起来就像猫咪轻声应和的一句「喵呜～」。

我们不想把它叫成冷冰冰的 `Meow Desktop`——希望它更像一只安静窝在菜单栏角落的小猫：平时几乎不占内存、不打扰你；点一下猫耳 `M` 图标，切节点、看流量又随时在线。

---

## 界面预览

### 统一深浅双模主题

Meowoo 采用统一的深浅双模配色体系：深色模式为 **Obsidian Slate**（黑曜石板岩），浅色模式为 **Cool Porcelain**（冷瓷白），以 **鸢尾靛（Iris Indigo）** 为主强调色、**海盐青** 为直连辅色。界面跟随 macOS 系统外观自动切换，所有关键文本、三级文字阶梯与按钮对比度都经过 WCAG 2.1 AA 自动化回归测试把关。

<table>
  <tr>
    <td align="center" width="50%">
      <img src="docs/screenshots/overview-dark.png" alt="概览 - Obsidian Slate 深色" />
      <br /><sub><b>Obsidian Slate · 概览（深色）</b></sub>
    </td>
    <td align="center" width="50%">
      <img src="docs/screenshots/overview-light.png" alt="概览 - Cool Porcelain 浅色" />
      <br /><sub><b>Cool Porcelain · 概览（浅色）</b></sub>
    </td>
  </tr>
</table>

### 在概览中查看链式代理

![概览中从本机经香港和洛杉矶到达目标的配置路径](docs/screenshots/chain-dark.png)

![展开路径，查看节点、协议和前置策略组](docs/screenshots/chain-light.png)

在 **代理 → 链式代理** 里先选出口，再选同一订阅的前置节点或策略组。应用后，所有使用该出口的规则都会受影响。选择 **恢复订阅配置** 可以撤销本地设置，原始订阅文件保持不变。

也可以直接导入 YAML。概览会识别 `proxies` 中的 `dialer-proxy` 和内核返回的 `relay` 组。路径按配置和策略组当前选择推算。目标与连接数来自使用该出口的连接，动态分组的实际中转可能不同。**链路测速** 测量整条路径到测速地址的延迟。

### 原生 macOS 菜单栏（纯原生 `NSMenu`）

常驻守护进程 `meowoo` 以 `Accessory` 模式安静驻留在 macOS 菜单栏（`NSStatusItem`：接管流量时显示单色猫耳 `M` 图标与两行实时上下行速率，未接管时图标变暗隐藏速率），**零 Rune / Metal / GPU 依赖**。左键或右键点击图标都会直接弹出统一的纯原生 macOS `NSMenu`，无需打开主窗口即可：

- 查看当前运行状态与出口摘要；
- 一键勾选/取消 **系统代理** 与 **TUN 模式**；
- 在 **出站模式** 子菜单中切换 `规则 (Rule)` / `全局 (Global)` / `直连 (Direct)`；
- 在 **策略组** 动态子菜单中直接切换各策略组节点；
- 触发应用更新、按需打开主窗口（`打开 Meowoo`）或彻底退出（`退出 Meowoo`）。

> [!NOTE]
> `crates/meowoo-ui/src/menubar.rs` 与仓库中的 `menubar-dark.png` / `menubar-light.png` 仅作为无头卡片预览（`meowoo-window --scene menubar*`）与设计参考保留；生产运行时不常驻任何独立的 Rune 菜单栏浮窗，以将后台常驻内存压至最低。

### 全部功能页面（8 大主页面）

主窗口按需以独立的 `meowoo-window` 进程运行，包含 **概览、代理、连接、统计、规则、DNS、日志、设置** 8 个主页面（`⌘1`–`⌘8` 快速切换）：

<table>
  <tr>
    <td align="center" width="50%">
      <img src="docs/screenshots/proxies-dark.png" alt="代理节点与策略组" />
      <br /><sub><b>代理</b> · 策略组、地区筛选、延迟信号格、按延迟排序与测速</sub>
    </td>
    <td align="center" width="50%">
      <img src="docs/screenshots/drawer-dark.png" alt="实时连接与详情抽屉" />
      <br /><sub><b>连接</b> · 实时连接表与侧滑详情抽屉（规则、链路、Fake-IP、进程路径）</sub>
    </td>
  </tr>
  <tr>
    <td align="center" width="50%">
      <img src="docs/screenshots/rules-dark.png" alt="规则与规则集" />
      <br /><sub><b>规则</b> · 规则集更新、按策略筛选、命中统计、单条开关与排序</sub>
    </td>
    <td align="center" width="50%">
      <img src="docs/screenshots/dns-dark.png" alt="DNS 诊断与记录" />
      <br /><sub><b>DNS</b> · 实时域名解析、Fake-IP 标记、缓存清空与解析记录表</sub>
    </td>
  </tr>
  <tr>
    <td align="center" width="50%">
      <img src="docs/screenshots/logs-dark.png" alt="实时分级日志" />
      <br /><sub><b>日志</b> · 按级别筛选、关键词检索、暂停日志流与打开日志目录</sub>
    </td>
    <td align="center" width="50%">
      <img src="docs/screenshots/settings-dark.png" alt="系统与内核设置" />
      <br /><sub><b>设置</b> · 深浅外观切换、订阅管理、端口、局域网共享、DNS 与内核更新</sub>
    </td>
  </tr>
</table>

---

## 为什么选 Meowoo

- **同 Bundle 双二进制架构，关窗即 100% 释放 GPU 内存**：`Meowoo.app/Contents/MacOS/` 内将常驻守护进程 `meowoo` 与按需 GPU 主窗口 `meowoo-window` 彻底拆分。常驻 `meowoo` 仅承载内核监管、纯原生 `NSMenu` 托盘与本地 `ui.sock` IPC（**零 `rune` / `Metal` / `QuartzCore` 链接**）；主窗口由 [Rune UI](https://github.com/anomalyco/rune)（Metal / `wgpu`）直接绘制、静止零重绘，按下 `⌘W` 关闭窗口时 `meowoo-window` 进程直接退出，全部显存与渲染缓冲由系统彻底回收，而后台代理与菜单栏不受任何影响。
- **稳稳看护你的 `meow` 内核**：托管 [meow-rs](https://github.com/meow-rs/meow-rs)（`>= 0.30`）代理内核，通过本地 Unix Domain Socket（`controller.sock`）和 `0600` 权限 Bearer Secret 通信。每次启动与升级前都会用 `meow -v` 和 `meow -t` 做校验，崩溃退避重试与升级失败回滚由经过穷举 BFS 检验的状态机驱动。
- **订阅与分享链接全部本地离线解析**：兼容 Clash / mihomo YAML 订阅和本地文件，也内置了离线链接转换器，支持 `ss://`、`trojan://`、`vless://`、`vmess://`、`hysteria2://`、`hy2://`、`anytls://` 明文和 Base64 订阅，节点凭据只在你自己的 Mac 上解析，不经过第三方转换服务。
- **克制、清晰的权限与安全边界**：
  - 配置、订阅文件、流量台账、本地源文件映射与控制密钥采用 `0600` 权限原子写入，订阅链接存放在 macOS 钥匙串（`app.meowoo`）。
  - 双二进制 IPC 套接字 `ui.sock` 强制 `0600` 权限并通过内核态 `getpeereid`（`peer_cred()`）校验同 UID，拒绝符号链接与跨用户连接；单实例锁 `meowoo.lock` 使用 `0600` + `O_NOFOLLOW` + `flock`。
  - 系统代理按网络服务接管和还原；遇到其他代理应用占用或 PAC 时会先向你确认，退出时只清理自己写入的配置。
  - TUN 模式交给独立特权守护进程 `meowoo-helper`，通过版本化 IPC 通信，只接受通过 SHA-256 校验与 `-v`/`-t` 验证的官方发布归档，并限制局域网允许网段。
- **全工作区零 `unsafe`**：Workspace 强制启用 `unsafe_code = "forbid"`、`await_holding_lock = "deny"` 和 `dbg_macro = "deny"`，并由依赖 DAG 测试守住 11 个 crate 的模块边界。

---

## 实测内存占用

相比动辄占用 200 MB 到 400 MB 以上的 Electron / WebView 客户端，切换至同 Bundle 双二进制架构后，常驻 `meowoo`（含原生 macOS `NSMenu` 托盘，零 `Metal` / `QuartzCore` 链接）与 `meow` 内核在 `--background` 菜单栏常驻模式下合计仅约 **16.8 MiB** 物理内存；按需打开 `1280×820` Retina GPU 主窗口（`meowoo-window`）时三进程合计约 **117.1 MiB**；关闭主窗口仅留菜单栏后，`meowoo-window` 立即退出归零（`0 B`），客户端物理内存回落 **89.0%**（常驻 `meowoo` 与 `meow` 内核合计约 **19.6 MiB**）。

以下为本仓库 `0.5.0` Release 构建在真机隔离环境下的实测数据（5 轮交替冷启动，依次测量后台常驻、前台打开主窗口、关闭主窗口后归零与按需重开，取中位数与最小到最大区间）：

| 使用形态 | 常驻 `meowoo` `phys_footprint` | 按需 `meowoo-window` `phys_footprint` | `meow` 内核 `phys_footprint` | 全部进程合计 `phys_footprint` | 全部进程合计 `ps -o rss=` |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **常驻菜单栏后台**（`--background`，原生 `NSMenu`，无窗口） | **10.7 MiB**（10.4 至 10.8 MiB） | **0 B**（未启动） | **6.2 MiB**（5.9 至 6.6 MiB） | **16.8 MiB**（16.4 至 17.3 MiB） | **46.4 MiB**（46.0 至 46.9 MiB） |
| **关闭主窗口仅留菜单栏**（`meowoo-window` 退出归零） | **12.1 MiB**（11.8 至 12.2 MiB） | **0 B**（进程已退出） | **7.5 MiB**（7.4 至 7.7 MiB） | **19.6 MiB**（19.4 至 19.8 MiB） | **52.7 MiB**（52.5 至 52.7 MiB） |
| **打开主窗口**（前台 `1280×820` Retina GPU 窗口） | **12.2 MiB**（11.9 至 12.2 MiB） | **97.4 MiB**（94.8 至 101.9 MiB） | **7.5 MiB**（7.3 至 7.7 MiB） | **117.1 MiB**（114.4 至 121.4 MiB） | **139.6 MiB**（138.1 至 142.7 MiB） |

测量环境、复现命令与剖面拆解：

- **测试设备**：Apple M1 Pro（10 核，16 GB 统一内存），macOS 15.6.1（24G90）。
- **测试版本**：`cargo build --release -p meowoo -p meowoo-window`（`0.5.0`）搭配 `meow`（`Meow Meta 0.30.0`）；`otool -L target/release/meowoo` 确认零 `Metal` / `QuartzCore` / `AVFoundation` / `IOSurface` 框架链接。
- **复现命令**（每次在独立短路径 `MEOWOO_DATA_DIR` 与空闲本地端口 `MEOWOO_MIXED_PORT` 下冷启动，`MEOWOO_NO_SYSPROXY=1` 避免改动宿主机系统代理）：
  ```bash
  # 先编译双二进制 Release 版本
  cargo build --release -p meowoo -p meowoo-window

  # 1. 常驻菜单栏后台模式（仅启动 meowoo 守护进程 + 原生 NSMenu + meow 内核）
  MEOWOO_DEV=1 MEOWOO_NO_SYSPROXY=1 MEOWOO_DATA_DIR=/tmp/mw-bg MEOWOO_MIXED_PORT=17901 \
    MEOWOO_CORE_BINARY="$(which meow)" target/release/meowoo --background

  # 2. 前台主窗口模式（自动拉起同目录 meowoo-window；测打开态后按 Cmd+W 关闭窗口，静置 3 秒测关窗归零态）
  MEOWOO_DEV=1 MEOWOO_NO_SYSPROXY=1 MEOWOO_DATA_DIR=/tmp/mw-fg MEOWOO_MIXED_PORT=17902 \
    MEOWOO_CORE_BINARY="$(which meow)" target/release/meowoo

  # 3. 一键运行常驻轻量化基线自动化自检（校验零 GPU 链接、0600 ui.sock、关窗零残留与 footprint <= 20 MB）
  .agents/skills/verify-meowoo/scripts/verify-meowoo.sh resident-audit --run-id bench --release
  ```
- **采样方法与冷启动耗时**：每轮交替冷启动后台与前台实例，等待 `ui.sock` 就绪且 `controller.sock` 通过 `0600` Bearer 密钥响应 `GET /version` 返回 `200 OK`（冷启动就绪中位数：后台常驻 **33.4 ms** [`29.0`–`44.0 ms`]，前台启动含拉起 `meowoo-window` **48.1 ms** [`44.9`–`52.2 ms`]），稳定静置 3 秒后复验接口并采集全部存活 PID 的 macOS `proc_pid_rusage`（`RUsageInfoV4::ri_phys_footprint`，与「活动监视器」内存列及概览页显示同源）、`ps -o rss=` 与 `footprint -p`。关闭 `meowoo-window` 后确认进程零残留并静置 3 秒采样，随后以 `meowoo-window --socket <ui.sock> --first-pixels` 测量按需重开主窗口至首帧 GPU 像素就绪耗时（端到端中位数 **164.1 ms** [`140.2`–`212.1 ms`]，其中 GPU 初始化约 `9.9 ms`、首帧渲染约 `11.0 ms`）。
- **进程级 GPU 归零与内存拆解**：
  - 打开主窗口时，全部 `2560×1640` Retina 渲染缓冲与 Metal 图形资源均严格隔离在 `meowoo-window` 子进程内（`IOSurface` `48 MB`、`IOAccelerator (graphics)` `19 MB`、`Owned physical footprint (unmapped)` `6.4 MB`、`MALLOC_*` 约 `21 MB`）。
  - 关闭主窗口后，`meowoo-window` 直接 `exit(0)`，操作系统 100% 回收全部 GPU 表面、Metal 上下文与字体排版内存；常驻 `meowoo` 进程不含任何 GPU 栈（`IOSurface 0 B`，主体为约 `6.8 MB` `MALLOC_*` 与系统数据段），连续 5 次二次启动拉起并关闭窗口后常驻占用平稳在 `13.5` 至 `14.7 MiB`，每次均无任何 `meowoo-window` 残留。
- **后台静默 CPU 与唤醒**：最后窗口断连后，常驻 `meowoo` 自动将后台遥测流降级回 `Hibernate`（断开全部 4 条 WebSocket 流并清零瞬时速率，仅保留变化触发的外部系统代理检测与低频分流记账）。8 秒静默采样测得 `--background` 仅消耗 CPU **1.29 ms**（**0.02%**）、`pkg_idle_wkups` **0.00 次/秒**；关窗后仅留菜单栏仅消耗 CPU **1.04 ms**（**0.01%**）、`pkg_idle_wkups` **0.00 次/秒**。
- **使用说明**：以上为空置默认配置下的基线占用；加载大型规则集、高频 DNS 缓存或大量并发连接时，`meow` 内核内存会随之正常增长。`ps -o rss=` 高于 `phys_footprint` 是因为 macOS `rss` 会计入多进程共享的只读系统框架（如 AppKit / CoreFoundation）。

---

## 下载与安装

前往 [GitHub Releases](https://github.com/xxxxzb/meowoo/releases) 下载安装包（仅支持 Apple Silicon，已内置 `arm64` 架构的 `meow` 内核与 `SHA256SUMS.txt` 校验文件）：

- **Apple Silicon（M1 及更新机型）**：`Meowoo-<version>-macos-arm64.dmg`（或 `.zip`）

打开 `.dmg`，把 **Meowoo.app** 拖进 `Applications` 即可开始使用。

> [!NOTE]
> 目前发布包采用 ad-hoc 签名（暂未接入 Apple Developer ID 公证），首次打开可能被 macOS Gatekeeper 拦截，可任选以下方式放行：
> 1. **系统设置（推荐）**：双击尝试打开后，前往 **系统设置 → 隐私与安全性**，滑到底部「安全性」栏点击 **仍要打开**。
> 2. **终端命令**（如果系统直接提示「已损坏，无法打开」且设置里没有出现「仍要打开」）：
>    ```bash
>    xattr -dr com.apple.quarantine /Applications/Meowoo.app
>    ```

---

### 应用更新与内核更新

在「设置 → 应用与内核」里可以分别检查和安装两类更新。

- **重启应用**会保留正在运行的代理内核、连接和端口。新应用会接管原内核，确认系统代理和 TUN 的状态后再显示开关。原来只在菜单栏运行，更新后仍留在后台。原来开着窗口，更新后会回到之前的页面。
- **升级内核**时，下载和校验期间可以继续使用代理，运行时长和流量照常显示。如果 macOS 请求管理员授权，取消后仍使用原内核，稍后可以直接重试。切换内核时连接可能短暂中断，应用保持打开。新内核验证失败时会尝试恢复旧版。

如果更新后需要重新启动内核，而原端口仍被占用，Meowoo 会等端口释放后自动恢复。也可以在「设置 → 网络」手动指定其他端口。

## 快捷键

| 快捷键 | 功能 |
| :--- | :--- |
| `⌘1` – `⌘7` | 切换至 概览 / 代理 / 连接 / 统计 / 规则 / DNS / 日志 |
| `⌘,` / `⌘8` | 打开设置 |
| `⌘F` | 聚焦当前页面搜索框（代理 / 连接 / 规则 / DNS / 日志） |
| `⌘O` | 回到概览 |
| `Esc` | 关闭连接详情抽屉 / 统计用量配置弹窗 / 系统代理接管提示 |
| `⌘W` | 关闭主窗口（`meowoo-window` 退出释放 100% GPU 内存，常驻 `meowoo` 与内核继续在菜单栏运行） |
| `⌘Q` | 通过 `ui.sock` 通知常驻守护进程彻底退出 Meowoo，并清理内核进程与系统代理 |

---

## 从源码构建

### 前置条件

- **操作系统**：macOS 13.0+（仅支持 Apple Silicon / M 系列芯片）
- **工具链**：Rust `stable`（仓库已配置 [rust-toolchain.toml](rust-toolchain.toml)，`rustup` 会自动匹配）与 Xcode Command Line Tools
- **代理内核**：已安装 `meow`（`>= 0.30`，来自 [meow-rs](https://github.com/meow-rs/meow-rs)），位于 `PATH` 下，或通过 `MEOWOO_CORE_BINARY`（兼容 `MEOW_CORE_BINARY`）指定路径

### 本地运行

```bash
git clone https://github.com/xxxxzb/meowoo.git
cd meowoo

# 先构建同目录双二进制（常驻守护进程 meowoo + 按需窗口进程 meowoo-window）
cargo build -p meowoo -p meowoo-window

# 推荐：开发隔离模式（独立单实例锁、ui.sock、开发端口与数据目录，不影响已安装的正式版）
MEOWOO_DEV=1 MEOWOO_NO_SYSPROXY=1 MEOWOO_DATA_DIR=/tmp/meowoo-dev target/debug/meowoo

# 纯界面演示模式（加载内置演示数据，不启动常驻守护进程与内核，也不修改系统代理）
MEOWOO_DEMO=1 cargo run -p meowoo-window

# 仅在菜单栏静默启动（Accessory 常驻模式，不拉起 meowoo-window 与 Dock 图标）
MEOWOO_DEV=1 MEOWOO_NO_SYSPROXY=1 MEOWOO_DATA_DIR=/tmp/meowoo-dev target/debug/meowoo --background
```

### 打包 macOS `.app` / `.dmg` / `.zip`

使用 [scripts/package-macos.sh](scripts/package-macos.sh) 可以一键编译 `meowoo` 与 `meowoo-window` Release 双二进制、渲染 `AppIcon.icns`、内置 `meow` 内核并完成签名与校验：

```bash
# 构建 dist/Meowoo.app 并安装到 /Applications/Meowoo.app
./scripts/package-macos.sh

# 仅构建 dist/Meowoo.app，并生成带 SHA-256 校验的 .dmg 与 .zip
./scripts/package-macos.sh --no-install --dmg --zip

# 指定内核二进制路径并在打包后直接启动
./scripts/package-macos.sh --core /path/to/meow --open

# 查看全部参数
./scripts/package-macos.sh --help
```

### 常用环境变量

| 环境变量 | 说明 |
| :--- | :--- |
| `MEOWOO_DEV=1` | 启用开发隔离（独立数据目录 `Meowoo-Dev`、开发端口 `Port::DEV_MIXED`，并隔离宿主机开机自启、应用自更新与特权助手） |
| `MEOWOO_DEMO=1` | 供 `meowoo-window` 使用内置演示数据独立运行界面，不连接常驻守护进程也不启动真实 `meow` 内核 |
| `MEOWOO_CORE_BINARY=<path>` | 显式指定 `meow` 内核二进制路径（未设置或为空时自动回退读取 `MEOW_CORE_BINARY`） |
| `MEOWOO_DATA_DIR=<dir>` | 覆盖应用数据目录（默认 `~/Library/Application Support/Meowoo`，存放 `config.yaml`、`controller.sock`、`ui.sock`、`meowoo.lock`、`meow.pid`、`settings.json`、`traffic_ledger.json` 与 `profiles/`） |
| `MEOWOO_MIXED_PORT=<port>` | 覆盖默认混合代理端口（HTTP 与 SOCKS5 共用，需 `>= 1024`） |
| `MEOWOO_NO_SYSPROXY=1` | 显式禁用宿主机 macOS 系统代理读写（改用无副作用的内存实现，推荐用于 `MEOWOO_DEV=1` 或自定义 `MEOWOO_DATA_DIR` 隔离运行） |
| `MEOWOO_NO_WINDOW=1` | 等同 `--background`，启动常驻 `meowoo` 时不自动拉起初始 `meowoo-window` |
| `MEOWOO_NO_TRAY=1` | 禁用原生 `NSStatusItem` 托盘注册（用于无头自动化测试，避免污染宿主机菜单栏） |
| `MEOWOO_WINDOW_BIN=<path>` | 显式覆盖常驻 `meowoo` 拉起 `meowoo-window` 时的二进制路径（默认查找同目录 `meowoo-window`） |
| `MEOWOO_CODESIGN_IDENTITY=<id>` | 打包脚本使用的 macOS `codesign` 证书标识（默认 `-`，ad-hoc 签名） |

---

## 架构设计

Meowoo 采用 **同 Bundle 双二进制架构**（`Meowoo.app/Contents/MacOS/meowoo` + `Meowoo.app/Contents/MacOS/meowoo-window`）：

```text
Meowoo.app/Contents/MacOS/
├── meowoo          (常驻 Accessory 守护进程 · 零 rune / Metal / QuartzCore 链接)
│   ├── meowoo-tray (纯原生 macOS NSStatusItem + 统一 NSMenu)
│   ├── meowoo-core-manager / meowoo-core-client / meowoo-platform
│   │   ├── controller.sock (0600 Bearer Secret) ──▶ meow 代理内核
│   │   └── helper.sock (版本化 IPC)            ──▶ meowoo-helper (按需 TUN 特权助手)
│   └── ui.sock (0600 + getpeereid 同 UID 校验 + flock 单实例锁 meowoo.lock)
│         ▲
│         │ 长度前缀 JSON 帧 (PROTOCOL_VERSION=1)
│         ▼
└── meowoo-window   (按需 GPU 渲染窗口进程 · 关窗即 exit(0) 100% 释放内存)
    └── meowoo-ui   (唯一允许依赖 rune 的 crate · 8 大主页面 + 统一深浅双模主题)
```

仓库按职责拆分为 **11 个独立 Rust crate**，由 [architecture_dag.rs](crates/meowoo/tests/architecture_dag.rs) 在测试期静态守护依赖边界：

| Crate | 职责 | 边界约束 |
| :--- | :--- | :--- |
| [`meowoo`](crates/meowoo) | 常驻 `Accessory` 守护进程、Tokio 后台 Actor、`ui.sock` IPC 服务端与 `flock` 单实例锁 | **禁止**直接或传递依赖 `rune` / `meowoo-ui`，零 GPU 框架链接 |
| [`meowoo-window`](crates/meowoo-window) | 按需启动的薄 GPU 窗口二进制，经 `ui.sock` 桥接常驻守护进程，亦承载 Rune 无头场景工具链 | 仅依赖 `meowoo-ui` + `meowoo-ipc`，**禁止**依赖 `tokio` / `meowoo-tray` / 内核托管 crate |
| [`meowoo-ui`](crates/meowoo-ui) | 全部 8 个主页面、Obsidian Slate / Cool Porcelain 深浅双模主题、无头菜单栏预览卡片与 UI 单元及 Rune 无头回归测试 | **唯一**允许依赖 `rune` 的 crate；**禁止**依赖 `meowoo-tray` / `tray-icon` / `objc2` |
| [`meowoo-tray`](crates/meowoo-tray) | 纯原生 macOS `NSStatusItem` 模板图标、统一 `NSMenu`（含动态策略组子菜单）与 `Accessory` AppKit 主循环 | 零 `rune` / `meowoo-ui` 依赖，仅由常驻 `meowoo` 宿主 |
| [`meowoo-ipc`](crates/meowoo-ipc) | `meowoo` 与 `meowoo-window` 之间的版本化 IPC 协议、长度前缀帧编解码、短路径解析与同步客户端 | 纯协议 + std 客户端，零 `rune` / `tokio` / `meowoo-ui` / `meowoo-tray` 依赖 |
| [`meowoo-model`](crates/meowoo-model) | 纯领域类型、宽容 API 模型、流量分流/用量估算引擎与内核监督状态机（`CoreMachine`） | 仅依赖 `serde`，零网络 / I/O / 异步 / UI 依赖 |
| [`meowoo-core-manager`](crates/meowoo-core-manager) | 版本化内核存储、配置生成、离线 URI 转换、进程监管与升级下载 | 不依赖 UI |
| [`meowoo-core-client`](crates/meowoo-core-client) | mihomo 兼容 REST 与 WebSocket 客户端（Unix Socket / Loopback TCP） | 不依赖 UI |
| [`meowoo-platform`](crates/meowoo-platform) | macOS 系统代理接管、钥匙串、开机自启、离线 Ed25519 应用自更新、物理内存采样、Finder 与出口 IP 查询 | 平台抽象层 |
| [`meowoo-helper`](crates/meowoo-helper) | TUN 模式特权守护进程，负责归档 SHA-256 校验、配置白名单审查与内核启动 | 独立权限边界 |
| [`meowoo-helper-proto`](crates/meowoo-helper-proto) | `meowoo` 与 `meowoo-helper` 之间的版本化 IPC 协议 | 共享协议定义 |

更多设计规范与页面说明见 [docs/meowoo-design.md](docs/meowoo-design.md)。

---

## 测试与验证

同仓库的代码 PR 由维护者在 Apple Silicon Mac 上执行 `./scripts/ci.sh --push --report`，GitHub 检查测试结果与合并内容。运行 `./scripts/release-macos.sh --prepare` 可在本机生成并校验 DMG 和 ZIP，不安装也不上传。详见[贡献和发布指南](CONTRIBUTING.md)。

```bash
# 运行完整本地检查（fmt + check + clippy -D warnings + 全工作区测试 + 常驻轻量化自检 + 8 页 960x640 布局检查 + 双二进制隔离真内核 live-e2e）
./scripts/ci.sh

# 运行内核监督状态机的穷举 BFS 形式化模型检验
cargo test -p meowoo-model --test formal_core_machine -- --nocapture

# 构建双二进制，查看全部内置 Rune 无头场景并导出截图
cargo build -p meowoo -p meowoo-window
target/debug/meowoo-window --list-scenes
target/debug/meowoo-window --scene overview --size 1280x820 --chrome --snap /tmp/overview.png

# 单独运行常驻轻量化基线自动化自检（校验零 GPU 链接、0600 ui.sock、关窗零残留与常驻 footprint <= 20 MB）
.agents/skills/verify-meowoo/scripts/verify-meowoo.sh resident-audit --run-id local-check
```

---

## 参与贡献与安全

- 欢迎提交 Issue 与 Pull Request，开发环境与提交前检查请参阅 [CONTRIBUTING.md](CONTRIBUTING.md)。
- 安全边界说明与漏洞私密报告方式请参阅 [SECURITY.md](SECURITY.md)。

---

## 开源许可

本项目采用 **MIT License** 开源，详见 [LICENSE](LICENSE)。
