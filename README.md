<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/hero-dark.png">
  <source media="(prefers-color-scheme: light)" srcset="docs/screenshots/hero-light.png">
  <img alt="Meowoo～ — Native macOS Proxy · Pure Rust" src="docs/screenshots/hero-light.png" width="760" />
</picture>

**Meowoo 是一款用 Rust 编写的 macOS 原生代理客户端。**

订阅链接过期后，Meowoo 仍能在本机统计代理流量，帮你判断剩余流量能不能撑到下次重置。

**简体中文** | [English](README_EN.md)

![macOS 13+ Apple Silicon](https://img.shields.io/badge/macOS-13.0%2B%20Apple%20Silicon-0c0e15?style=flat-square&logo=apple&logoColor=8d92ff)
![Rust 2024](https://img.shields.io/badge/Rust-Edition%202024-0c0e15?style=flat-square&logo=rust&logoColor=8d92ff)
[![License MITNC-1.0](https://img.shields.io/badge/License-MITNC--1.0-5b5fe0?style=flat-square)](LICENSE)

**[下载最新版 ↗](https://github.com/xxxxzb/meowoo/releases/latest)** · [流量预测](#流量统计与用量预测) · [安装与配置](#下载与安装) · [界面预览](#界面预览) · [更新说明](#应用更新与内核更新) · [从源码构建](#从源码构建)

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/overview-dark.png">
  <img src="docs/screenshots/overview-light.png" alt="概览显示实时流量、链式代理路径、出口和订阅用量" width="100%" />
</picture>

</div>

## 为什么叫 Meowoo

**Meowoo** 源于底层托管的 [meow-rs](https://github.com/meow-rs/meow-rs) 内核，在 `Meow` 后面多拖了一点尾音，念起来就像猫咪轻声应和的一句「喵呜～」。

## 导入和选择节点

可在 **代理** 空白页或 **设置 → 订阅** 粘贴订阅链接、节点分享链接或 YAML，也可以选择或拖入文件。先核对预览中的来源和节点数，再决定仅导入还是立即切换。导入和启用系统代理是两个独立操作。删除订阅前会列出清理范围和替代配置，保留原始文件。

在代理页可以按地区、倍率、常用和最近使用筛选。菜单栏可以直接切换订阅、回到常用节点，并复制当前代理地址或终端命令。

## 接管状态与网站诊断

概览会区分本地端口、系统代理和 TUN。只想让某个应用使用代理时，可以复制实际监听地址，填入那个应用的代理设置。检测出口会经本机代理访问 Cloudflare，结果只代表本次请求。可以在 **设置 → 通用** 关闭自动检测，之后按需手动检测。

网站打不开时，打开 **概览 → 网站诊断**，输入域名并开始诊断。Meowoo 会查询 DNS，并经本机代理向该域名发送 HTTPS HEAD 请求。未能观察到对应连接时，页面会注明规则推测的限制。也可以在连接详情中定位规则、查看日志或创建规则。新增普通规则会排在第一条已启用的兜底规则之前，原有顺序可手动调整。

分享截图前，点击概览里的 **截图隐私**。窗口仅展示运行和流量摘要，退出后恢复原页面。复制单条日志前可先展开，检查脱敏预览。

## 流量统计与用量预测

有些订阅链接只能用一次，有些五分钟就过期。成功导入后，即使无法再用原链接查询用量，Meowoo 也能继续记录这台 Mac 的代理流量。

**统计 → 分流** 按系统本地日汇总流量。区间排行仅覆盖采样时能识别的连接，较短的连接可能遗漏。域名默认仅实时显示，在域名排行里可主动开启本机历史记录，最多保留 90 天。选择「关闭并清空域名历史」会保留流量总数和其他排行。

在 **统计 → 订阅用量** 查看不同套餐的剩余额度、日预算与预计用完时间，不会改变正在使用的线路。可在预估设置中指定服务商的重置日和固定 UTC 偏移，默认使用 UTC。关窗后仍会检查提醒阈值，系统通知需要单独开启。

- **之前同步过用量**，Meowoo 会在上次已知用量的基础上，累加之后的本机代理流量。
- **订阅没有提供用量**，可以设置套餐总额和每月重置日，按节点倍率估算消耗。
- **多台设备共用套餐**，可用服务商后台的已用量做一次手动校准。其他设备之后的消耗不会自动计入本机统计，实际计费以服务商为准。

下图是一个 200 GB 套餐的演示。第 18 天已用 164 GB，还剩 36 GB。照这个速度，30 天预计会用掉 **273.33 GB**，超出套餐 **73.33 GB**。

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/stats-dark.png">
  <img src="docs/screenshots/stats-light.png" alt="订阅用量、本地估算、周期趋势和节点倍率" width="100%" />
</picture>

## 下载与安装

支持 **macOS 13 及以上版本的 Apple Silicon Mac**。安装包已包含代理内核。

1. 从 [GitHub Releases](https://github.com/xxxxzb/meowoo/releases/latest) 下载以 `macos-arm64.dmg` 结尾的文件，打开后将 **Meowoo.app** 拖入「应用程序」。
2. 打开 **设置 → 订阅 → 添加订阅**，粘贴订阅链接或导入本地 YAML。Meowoo 在本机解析 Clash / mihomo 配置和分享链接。
3. 在 **代理** 页选择节点，打开右上角的 **系统代理**。需要 TUN 模式时，按提示安装特权助手。
4. 在 **概览** 查看出口和实时流量。

点击菜单栏里的猫爪图标就能切换节点。代理接管流量时，猫爪旁会显示实时上传和下载速度。关掉窗口，[meow-rs](https://github.com/meow-rs/meow-rs) 内核继续运行。

发布页另提供 ZIP 和 `SHA256SUMS.txt`。当前版本采用 ad-hoc 签名，尚未经过 Apple 公证。若首次打开受阻，请先核对来源和校验值，再到「系统设置 → 隐私与安全性」查看「仍要打开」选项。

**支持的分享链接**

`ss://`、`trojan://`、`vless://`、`vmess://`、`hysteria2://`、`hy2://`、`anytls://`。也支持明文和 Base64 订阅列表。订阅链接保存在 macOS 钥匙串中。

## 界面预览

主页面截图使用 v0.10.1 的演示数据，随 GitHub 深浅主题切换。

### 链式代理示例

假设你希望访问 ChatGPT 时先经过香港节点，再从洛杉矶节点出站。上方的概览图展示了这条路径。

在 **代理 → 链式代理** 中先选出口，再从同一订阅选择前置节点或策略组。设置会影响所有使用该出口的规则，选择 **恢复订阅配置** 可撤销。

**概览** 根据配置和当前节点推算路径，动态策略组的实际中转可能不同。点 **链路测速** 可测整条路径的延迟。

<table>
  <tr>
    <td width="50%" valign="top">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/proxies-dark.png">
        <img src="docs/screenshots/proxies-light.png" alt="代理 · 按地区筛选节点，测速后切换组内节点" width="100%" />
      </picture>
      <br /><b>代理</b> · 按地区筛选节点，测速后切换组内节点
    </td>
    <td width="50%" valign="top">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/drawer-dark.png">
        <img src="docs/screenshots/drawer-light.png" alt="连接 · 查看发起连接的进程、命中规则和代理路径" width="100%" />
      </picture>
      <br /><b>连接</b> · 查看发起连接的进程、命中规则和代理路径
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/rules-dark.png">
        <img src="docs/screenshots/rules-light.png" alt="规则 · 查看命中次数，调整规则顺序或停用单条规则" width="100%" />
      </picture>
      <br /><b>规则</b> · 查看命中次数，调整规则顺序或停用单条规则
    </td>
    <td width="50%" valign="top">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/dns-dark.png">
        <img src="docs/screenshots/dns-light.png" alt="DNS · 查询域名，检查 Fake-IP 记录和解析耗时" width="100%" />
      </picture>
      <br /><b>DNS</b> · 查询域名，检查 Fake-IP 记录和解析耗时
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/logs-dark.png">
        <img src="docs/screenshots/logs-light.png" alt="日志 · 按级别和关键词筛选，暂停滚动排查问题" width="100%" />
      </picture>
      <br /><b>日志</b> · 按级别和关键词筛选，暂停滚动排查问题
    </td>
    <td width="50%" valign="top">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/settings-dark.png">
        <img src="docs/screenshots/settings-light.png" alt="设置 · 管理订阅、代理端口、系统代理和 TUN 模式" width="100%" />
      </picture>
      <br /><b>设置</b> · 管理订阅、代理端口、系统代理和 TUN 模式
    </td>
  </tr>
</table>

## 应用更新与内核更新

打开 **设置 → 应用与内核**，选择要更新的项目。

| 操作 | 更新时会发生什么 |
| --- | --- |
| **重启应用** | 新应用接管原内核，保留端口和已有连接。原窗口回到上次的页面，后台运行时不会弹窗。 |
| **升级内核** | 下载、校验和等待授权期间，旧内核继续工作。取消授权可稍后重试。切换时连接可能短暂中断，验证失败会尝试回滚。 |

应用更新后，系统代理和 TUN 开关会显示核实后的状态。如果需要重启内核且原端口被占用，Meowoo 会等待端口释放并重试。也可以在 **设置 → 网络** 手动改端口。

首次从 v0.10.0 或更早版本更新时，旧应用仍可能停止一次内核。

![设置中的应用更新和内核更新入口](docs/screenshots/update-dark.png)

## 实测内存占用

在 Apple M1 Pro、macOS 15.6.1 上，用 v0.10.1 发布包运行三次隔离测试。每次关窗两秒后，窗口进程均已退出，常驻进程 `meowoo` 的物理内存占用中位数为 **5.14 MiB**，范围为 4.99–5.17 MiB。

测试关闭了菜单栏图标和系统代理，单独测量常驻进程，未计入代理内核和特权助手。可用仓库的 [resident-audit](.agents/skills/verify-meowoo/scripts/verify-meowoo.sh) 复测。

## 快捷键

| 快捷键 | 功能 |
| :--- | :--- |
| `⌘1` – `⌘7` | 切换至 概览 / 代理 / 连接 / 统计 / 规则 / DNS / 日志 |
| `⌘,` / `⌘8` | 打开设置 |
| `⌘F` | 聚焦当前页面搜索框（代理 / 连接 / 规则 / DNS / 日志） |
| `⌘O` | 回到概览 |
| `Esc` | 关闭连接详情抽屉 / 统计用量配置弹窗 / 系统代理接管提示 |
| `⌘W` | 关闭窗口，菜单栏和代理内核继续运行 |
| `⌘Q` | 退出应用，停止内核并清理应用接管的系统代理 |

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
│         │ 长度前缀 JSON 帧 (PROTOCOL_VERSION=4)
│         ▼
└── meowoo-window   (按需 GPU 渲染窗口进程 · 关闭窗口后退出)
    └── meowoo-ui   (唯一允许依赖 rune 的 crate · 8 大主页面 + 统一深浅双模主题)
```

窗口和常驻进程需要使用同一版 IPC 协议。窗口只发送本次编辑的偏好和目标订阅。保存或清除用量设置时，常驻进程先把待提交的变更写入账本，再原子替换设置文件。窗口收到对应请求的回执后才确认成功。若进程中途退出，重启时以设置文件为准恢复账本。每个订阅的偏好在内存中集中管理，磁盘仍保留原有六张表的 JSON 格式。

IPC v4 为命令回执预留队列空间。队列拥堵时合并高频快照、丢弃超额日志。若窗口一直停止消费，可靠事件也排满了队列，连接会显式断开。重新打开窗口会获取最新状态，不会重放旧回执。最后一个窗口关闭后，常驻进程释放连接、日志、DNS 等前台缓存，继续接管代理、计量流量和更新托盘。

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
target/debug/meowoo-window --scene overview-chain --size 1280x1040 --at 1 --chrome --snap target/overview-dark.png
target/debug/meowoo-window --scene overview-chain-light --size 1280x1040 --at 1 --chrome --snap target/overview-light.png
target/debug/meowoo-window --scene settings-update-resumed --size 1280x820 --at 1 --crop settings-app-update-section --snap target/update-dark.png

# 单独运行常驻轻量化基线自动化自检（校验零 GPU 链接、0600 ui.sock、关窗零残留与常驻 footprint <= 20 MB）
cargo build --release -p meowoo -p meowoo-window
.agents/skills/verify-meowoo/scripts/verify-meowoo.sh resident-audit --release --run-id local-check
```

---

## 参与贡献与安全

- 欢迎提交 Issue 与 Pull Request，开发环境与提交前检查请参阅 [CONTRIBUTING.md](CONTRIBUTING.md)。
- 安全边界说明与漏洞私密报告方式请参阅 [SECURITY.md](SECURITY.md)。

---

## 许可证

Meowoo 当前源码采用 [MIT + NO CLAUDE License（MITNC-1.0）](LICENSE)。符合许可条件的个人和组织可以使用、修改、分发和商用。第 2 条排除 Anthropic 及条款中定义的相关方。再分发时请保留版权和许可声明，并遵守第 2 条的限制。

这是一份源码可用许可，不符合 [OSI 开源定义](https://opensource.org/osd) 第 5 条。已发布的 [v0.10.1](https://github.com/xxxxzb/meowoo/blob/v0.10.1/LICENSE) 及更早版本仍适用各自发布时的许可。随应用分发的 meow-rs 内核和其他第三方组件遵循各自的许可证。
