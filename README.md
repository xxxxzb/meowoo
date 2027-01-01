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

**[下载最新版 ↗](https://github.com/xxxxzb/meowoo/releases/latest)** · [安装](#下载与安装) · [导入订阅](#导入和选择节点) · [流量预测](#流量统计与用量预测) · [界面预览](#界面预览) · [更新](#应用更新与内核更新) · [性能与内存](#性能与内存) · [构建](#从源码构建)

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/overview-dark.png">
  <img src="docs/screenshots/overview-light.png" alt="概览显示实时流量、链式代理路径、出口和订阅用量" width="100%" />
</picture>

</div>

## 为什么叫 Meowoo

**Meowoo** 源于底层托管的 [meow-rs](https://github.com/meow-rs/meow-rs) 内核，在 `Meow` 后面多拖了一点尾音，念起来就像猫咪轻声应和的一句「喵呜～」。

## 下载与安装

支持 **macOS 13 及以上版本的 Apple Silicon Mac**。Meowoo v0.11.0 已内置 [meow-rs](https://github.com/meow-rs/meow-rs) v0.30.0。

1. 从 [GitHub Releases](https://github.com/xxxxzb/meowoo/releases/latest) 下载文件名以 `macos-arm64.dmg` 或 `macos-arm64.zip` 结尾的安装包。打开磁盘映像或解压 ZIP，将 **Meowoo.app** 拖入「应用程序」。
2. 打开 **设置 → 订阅 → 添加订阅**，粘贴订阅链接或选择本地 Clash / mihomo YAML，预览后选择 **导入并启用**。
3. 在 **代理** 页选择节点。需要让遵循 macOS 代理设置的应用使用它时，打开 **系统代理**。使用 **TUN** 时，首次开启会提示安装特权助手。
4. 在 **概览** 查看接管状态、出口和实时流量。关闭窗口后，内核继续运行，可从菜单栏的猫爪图标切换线路。

主窗口左上角和猫爪菜单首行显示实际监听端口。启动时若端口被占用，Meowoo 会等待原端口释放并自动重试。要使用其他端口，请点击窗口顶部的 **修改端口**。

在 **设置 → 通用 → 登录时打开** 中开启自启动后，Meowoo 会在登录时静默运行。原地升级时，Meowoo 会将已开启且获系统允许的旧版登录项迁移到应用包内。首次迁移可能收到一次「后台项目已添加」提示。新登录项启用后才会移除旧配置。

<details>
<summary>校验下载文件与首次打开</summary>

在下载目录运行以下命令，将结果与同一发布页 `SHA256SUMS.txt` 中对应文件的哈希值逐字核对。下载 ZIP 时请将文件名换成对应的 `.zip`。

```bash
shasum -a 256 Meowoo-0.11.0-macos-arm64.dmg
```

当前应用使用 ad-hoc 签名，尚未经过 Apple 公证。若 macOS 阻止首次打开，请先确认来源和校验值，再到「系统设置 → 隐私与安全性」查看「仍要打开」选项。

</details>

## 导入和选择节点

在 **代理** 空白页或 **设置 → 订阅 → 添加订阅** 粘贴订阅链接、节点分享链接或 YAML，也可以选择或拖入文件。核对预览中的来源和节点数后，选择 **仅导入** 保留当前线路，或 **导入并启用** 切换配置。系统代理和 TUN 开关保持原状。

- **选节点**　在代理页按地区、倍率、收藏或最近使用筛选。菜单栏可以切换订阅、选择常用节点或复制终端代理命令。
- **换链接**　在 **设置 → 订阅 → 编辑** 中填写新来源。只改名时将来源留空。换源成功后，原来的手动用量校准会清除，请核对新套餐的额度和重置日。
- **删除订阅**　在 **更多** 中查看要清理的设置和替代配置。删除会移除钥匙串中的订阅链接，原始本地文件会保留。

**支持的分享链接**

`ss://`、`trojan://`、`vless://`、`vmess://`、`hysteria2://`、`hy2://`、`anytls://`。也支持明文和 Base64 订阅列表。订阅链接保存在 macOS 钥匙串中。

## 规则与 DNS

在 **规则** 页添加、移动或停用规则。修改按订阅保存，源 YAML 保持原样。新加的普通规则默认排在第一条已启用的兜底规则之前。

若导入或刷新后少了几条规则，请先检查订阅中 `rule-providers` 的字段是否冲突。本地规则集的路径应写成 `providers/文件名`，相对于内核工作目录解析。普通模式使用 Meowoo 数据目录下的 `home/providers/`。TUN 特权助手使用独立的 `MeowooHelper/home/providers/`，两处的本地文件不共享。Meowoo 会暂时隐藏依赖这些无效规则集的规则，并移除 DNS 策略中的无效引用。同一策略中的有效成员继续生效。修复订阅并刷新后，保存的规则顺序和停用状态会重新应用。

## 接管状态与网站诊断

概览会区分本地端口、系统代理和 TUN。在 **设置 → 通用** 关闭 **菜单栏显示网速**，即可隐藏猫爪旁的上传和下载速度，应用内仍会显示实时流量。只想让某个应用使用代理时，点击菜单栏的猫爪，选择 **端口 → 复制代理地址**，填入该应用的代理设置。检测出口会经本机代理访问 Cloudflare，结果只代表本次请求。可以在 **设置 → 通用** 关闭自动检测，之后按需手动检测。

网站打不开时，打开 **DNS → 网站诊断**，输入域名并开始诊断。Meowoo 会查询 DNS，并经本机代理向该域名发送 HTTPS HEAD 请求。未能观察到对应连接时，页面会注明规则推测的限制。也可以在连接详情中定位规则、查看日志或创建规则。

分享截图前，在 **设置 → 通用** 中开启 **截图隐私模式**。窗口仅展示运行和流量摘要，退出后恢复原页面。排查错误时，可在 **日志** 页暂停滚动，按级别筛选或搜索时间、模块和正文。展开单条日志，确认脱敏预览后再复制。

## 流量统计与用量预测

有些订阅链接只能用一次，有些五分钟就过期。成功导入后，即使无法再用原链接查询用量，Meowoo 也能继续记录这台 Mac 的代理流量。

**统计 → 分流** 按系统本地日汇总流量。区间排行仅覆盖采样时能识别的连接，较短的连接可能遗漏。域名默认仅实时显示，在域名排行里可主动开启本机历史记录，最多保留 90 天。选择「关闭并清空域名历史」会保留流量总数和其他排行。

在 **统计 → 订阅用量** 查看不同套餐的剩余额度、日预算与预计用完时间，不会改变正在使用的线路。可在预估设置中指定服务商的重置日和固定 UTC 偏移，默认使用 UTC。关窗后仍会检查提醒阈值，系统通知需要单独开启。

- **本计费周期内同步过用量**，Meowoo 会从上次已知用量开始，累加之后的本机代理流量。跨过重置日后，若尚未同步新用量，就按新周期的本机流量和节点倍率估算。
- **订阅没有提供用量**，可以设置套餐总额和每月重置日，按节点倍率估算消耗。
- **多台设备共用套餐**，可用服务商后台的已用量做一次手动校准。校准只在本计费周期内有效。重置后若同步失败，估算会从零开始，只累计新周期的本机代理流量。其他设备之后的消耗不会自动计入本机统计，实际计费以服务商为准。

下图中，200 GB 的套餐到第 18 天已用 164 GB。剩下 12 天，每天可用 **3 GB**。如果维持日均 9.11 GB 的速度，剩余 36 GB 大约 **4 天**就会用完，整个周期预计超出 73.33 GB。

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/stats-dark.png">
  <img src="docs/screenshots/stats-light.png" alt="订阅用量、本地估算、周期趋势和节点倍率" width="100%" />
</picture>

## 界面预览

主页面截图使用 v0.10.5 的演示数据，随 GitHub 深浅主题切换。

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

在 **设置 → 应用与内核** 分别管理两种更新。**稳定版 / Alpha** 只影响内核。

开启 **自动检查并后台准备更新** 后，Meowoo 在启动后及每 12 小时检查应用版本。发现新版时，Meowoo 会验证更新清单 `meowoo-update-manifest.json` 中对应平台的 Ed25519 签名。签名涵盖版本、架构、ZIP 文件名、大小和 SHA-256。下载完成后，应用会核对文件大小和哈希值。准备就绪后会提示重启。

| 操作 | 更新时会发生什么 |
| --- | --- |
| **重启应用** | 新应用接管原内核，保留端口和已有连接。原窗口回到上次的页面，后台运行时不会弹窗。 |
| **升级内核** | 下载、校验和等待授权期间，旧内核继续工作。取消授权可稍后重试。切换时连接可能短暂中断，验证失败会尝试回滚。 |

应用更新后，系统代理和 TUN 开关会显示核实后的状态。如果需要重启内核且原端口被占用，Meowoo 会等待端口释放并重试。也可以在 **设置 → 网络** 手动改端口。

首次从 v0.10.0 或更早版本更新时，旧应用仍可能停止一次内核。

![设置中的应用更新和内核更新入口](docs/screenshots/update-dark.png)

## 性能与内存

在 Apple M1 Pro、macOS 15.6.1 上，将 v0.10.5 与重构前的 [548a371](https://github.com/xxxxzb/meowoo/commit/548a371510eef718fac6f12c0dfa450a324d1537) 交替测量 35 轮。31 项本地操作的吞吐量达到基线的 **2.06～163.85 倍**，其中严格解析提升最小，订阅重名处理提升最大。这些数据只反映指定输入下的本地计算，网络速度取决于线路和服务商。

| 操作 | 吞吐量倍数 |
| --- | ---: |
| 概览汇总当天流量和规则命中 | 10.10× |
| 解析订阅并生成运行配置 | 3.21× |
| 队列已满时合并连接快照 | 3.06× |
| 生成 512 个乱序节点的托盘菜单快照 | 2.31× |

连续打开并关闭窗口 24 次，等待 1 秒后，常驻进程 `meowoo` 的物理内存中位数从 **7.47 MiB 降至 4.53 MiB**。两版各测 6 轮，均关闭托盘和系统代理。内核、窗口与特权助手的内存另计。

查看[全部 31 项结果、覆盖率与复测方法](docs/refactoring-measurements.md)。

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

- 使用 Apple Silicon Mac 和 macOS 13 或更高版本。安装 Xcode、命令行工具和 Rust [stable](rust-toolchain.toml)。检查与打包还需要 `uv` 和 `jq`。
- 仅运行界面演示时可跳过内核。运行完整应用需 `meow` 0.30 或更高版本，可使用下方的校验脚本，或将已有内核放在 `PATH` 中。

### 本地运行

```bash
git clone https://github.com/xxxxzb/meowoo.git
cd meowoo

# 仅预览界面。使用演示数据，不启动守护进程或内核
MEOWOO_DEMO=1 cargo run -p meowoo-window

# 下载并校验仓库指定的内核，构建常驻进程和窗口
MEOWOO_CORE_BINARY="$(./scripts/verified-core.sh)" && export MEOWOO_CORE_BINARY
cargo build -p meowoo -p meowoo-window

# 使用独立的开发目录和端口，禁止改动宿主系统代理
MEOWOO_DEV=1 MEOWOO_NO_SYSPROXY=1 target/debug/meowoo

# 仅在菜单栏启动
MEOWOO_DEV=1 MEOWOO_NO_SYSPROXY=1 target/debug/meowoo --background
```

### 打包 macOS `.app` / `.dmg` / `.zip`

运行 [release-macos.sh](scripts/release-macos.sh) 的 `--prepare` 模式，可在本机准备和校验 DMG、ZIP 及各自的 `.sha256` 文件。产物保存在 `dist/`，不会安装或上传。

```bash
./scripts/release-macos.sh --prepare

# 自定义构建时可使用底层打包脚本。省略 --no-install 会安装应用
./scripts/package-macos.sh --no-install --dmg --zip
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
| `TOKIO_WORKER_THREADS=<n>` | 指定常驻进程的异步工作线程数，默认 4 个。代理流量由独立内核转发。 |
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
│   │   └── /var/run/meowoo-helper.sock (版本化 IPC) ──▶ meowoo-helper (按需 TUN 特权助手)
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
| [`meowoo-window`](crates/meowoo-window) | 按需启动的薄 GPU 窗口二进制，经 `ui.sock` 桥接常驻守护进程，亦承载 Rune 无头场景工具链 | 工作区内直接依赖 `meowoo-ui`、`meowoo-ipc` 和 `meowoo-model`，**禁止**依赖 `tokio` / `meowoo-tray` / 内核托管 crate |
| [`meowoo-ui`](crates/meowoo-ui) | 全部 8 个主页面、Obsidian Slate / Cool Porcelain 深浅双模主题、无头菜单栏预览卡片与 UI 单元及 Rune 无头回归测试 | **唯一**允许依赖 `rune` 的 crate；**禁止**依赖 `meowoo-tray` / `tray-icon` / `objc2` |
| [`meowoo-tray`](crates/meowoo-tray) | 纯原生 macOS `NSStatusItem` 模板图标、统一 `NSMenu`（含动态策略组子菜单）与 `Accessory` AppKit 主循环 | 零 `rune` / `meowoo-ui` 依赖，仅由常驻 `meowoo` 宿主 |
| [`meowoo-ipc`](crates/meowoo-ipc) | `meowoo` 与 `meowoo-window` 之间的版本化 IPC 协议、长度前缀帧编解码、短路径解析与同步客户端 | 纯协议 + std 客户端，零 `rune` / `tokio` / `meowoo-ui` / `meowoo-tray` 依赖 |
| [`meowoo-model`](crates/meowoo-model) | 纯领域类型、宽容 API 模型、流量分流/用量估算引擎与内核监督和应用更新状态机（`CoreMachine`、`AppUpdateMachine`） | 仅依赖 `serde`，零网络 / I/O / 异步 / UI 依赖 |
| [`meowoo-core-manager`](crates/meowoo-core-manager) | 版本化内核存储、配置生成、离线 URI 转换、进程监管与升级下载 | 不依赖 UI |
| [`meowoo-core-client`](crates/meowoo-core-client) | mihomo 兼容 REST 与 WebSocket 客户端（Unix Socket / Loopback TCP） | 不依赖 UI |
| [`meowoo-platform`](crates/meowoo-platform) | macOS 系统代理接管、钥匙串、开机自启、离线 Ed25519 应用自更新、物理内存采样、Finder 与出口 IP 查询 | 平台抽象层 |
| [`meowoo-helper`](crates/meowoo-helper) | TUN 模式特权守护进程，负责归档 SHA-256 校验、配置白名单审查与内核启动 | 独立权限边界 |
| [`meowoo-helper-proto`](crates/meowoo-helper-proto) | `meowoo` 与 `meowoo-helper` 之间的版本化 IPC 协议 | 共享协议定义 |

更多设计规范与页面说明见 [docs/meowoo-design.md](docs/meowoo-design.md)。

---

## 测试与验证

同仓库的代码 PR 由维护者在 Apple Silicon Mac 上执行 `./scripts/ci.sh --push --report`。GitHub 会核对上报结果、提交和合并内容。详见[贡献和发布指南](CONTRIBUTING.md)。

```bash
# 快速检查整个工作区，再按需运行完整本地 CI
cargo check --workspace --all-targets
./scripts/ci.sh

# 穷举验证内核监督和应用更新两个状态机
cargo test -p meowoo-model --test formal_core_machine --test formal_app_update_machine -- --nocapture

# 用相同口径复测生产代码和性能。基准需本机已有基线提交和两版依赖
uv run scripts/production-lines.py
uv run scripts/bench-hot-paths.py --rounds 35 --check

# 构建双二进制，查看全部内置 Rune 无头场景并导出截图
cargo build -p meowoo -p meowoo-window
target/debug/meowoo-window --list-scenes
target/debug/meowoo-window --scene overview-chain --size 1280x1160 --at 0.2 --chrome --snap target/overview-dark.png
target/debug/meowoo-window --scene overview-chain-light --size 1280x1160 --at 0.2 --chrome --snap target/overview-light.png
target/debug/meowoo-window --scene stats-usage-estimate --size 1280x1056 --at 0.2 --chrome --snap target/stats-dark.png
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
