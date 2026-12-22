# 安全策略 (Security Policy)

## 支持的版本

仅对最新发布的版本及 `main` 分支提供安全修复。

## 安全边界设计

Meowoo 在架构上对敏感数据与高权限操作设置了明确边界：

- **本地内核控制通道**使用 Unix Domain Socket（`controller.sock`）和 `0600` 权限的 Bearer Secret。复用密钥时会校验文件类型、所有者和权限，拒绝链接，并在发现权限异常时轮换密钥。敏感配置、订阅文件、流量台账与本地源文件映射均采用 `0600` 原子写入。
- **订阅链接**存放在 macOS 钥匙串（`app.meowoo`）。下载订阅和查询用量时禁用 `Referer`，拒绝 HTTPS 降级重定向。读取旧凭据失败时停止编辑，保存失败时尝试恢复原凭据并报告恢复错误。
- **双二进制 UI IPC 通道（`ui.sock`）与单实例锁（`meowoo.lock`）**：
  - 常驻守护进程 `meowoo` 与按需窗口进程 `meowoo-window` 通过本地 Unix Domain Socket（`<data_dir>/ui.sock`，路径过长时自动回退至受限于 macOS `sun_path` 长度的短哈希路径）通信。
  - `ui.sock` 绑定后强制收紧为 `0600` 文件权限，并在绑定、连接与清理前拒绝符号链接或非套接字路径。
  - 每次 `accept()` 都通过内核态 `peer_cred()`（macOS 底层为 `getpeereid`）强制校验对端有效 UID 必须等于常驻进程自身 UID，任何跨用户连接均在握手前直接拒绝并断连。
  - 协议采用显式版本握手（`PROTOCOL_VERSION`）、严格长度前缀 JSON 帧与握手前 `64 KiB` 帧大小上限及并发连接数上限（`64`），防止未认证或异常对端触发大内存分配。
  - 单实例锁文件 `meowoo.lock` 以 `0600` + `O_NOFOLLOW` 方式打开并持有独占 `flock`，拒绝符号链接竞态。
- **离线订阅转换**：节点分享链接（`ss://`、`trojan://`、`vless://`、`vmess://`、`hysteria2://`、`hy2://`、`anytls://`）及 Base64 订阅全部在本地离线解析，不会向任何第三方转换服务发送节点凭据。
- **应用自更新离线验签**：应用自更新强制校验内嵌 Ed25519 公钥签名与归档 SHA-256，并在替换 `.app` 包前通过 `ui.sock` 广播 `Shutdown` 安全终止全部活跃 `meowoo-window` 进程，失败时自动回滚旧版本。
- **特权 TUN 守护进程（`meowoo-helper`）**拒绝客户端提交的内核归档，仅使用受信任的已安装内核，并对 `allow-lan` 允许网段与 `listeners` 配置执行白名单约束。密钥变化后，下一次成功应用配置会重新启动内核。
- **全工作区零 `unsafe`**：Workspace 启用 `unsafe_code = "forbid"`。

## 报告安全漏洞

如果你发现了潜在的安全漏洞（尤其是涉及 `meowoo-helper` 提权边界、`ui.sock` / `controller.sock` 本地控制接口鉴权、应用自更新验签、系统代理配置或敏感凭据泄漏的问题），**请不要在公开 Issue 中披露细节**。

请通过以下方式私密反馈：

1. 使用 GitHub 仓库的 **Security → Advisories → Report a vulnerability**（Private Vulnerability Reporting）提交报告。
2. 在报告中尽量提供：受影响版本、复现步骤、潜在影响范围，以及（如有）建议修复方向。

我们会在收到报告后尽快确认并沟通修复时间表，修复发布前请协助保持保密。
