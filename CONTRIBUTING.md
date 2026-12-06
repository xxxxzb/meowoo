# 贡献指南 (Contributing)

感谢你关注并愿意参与 **Meowoo** 的开发！以下是本地开发、架构约束与提交 PR 的简明说明。

## 本地开发环境

- **操作系统**：macOS 13.0+（仅支持 Apple Silicon）
- **Rust 工具链**：仓库根目录已配置 [rust-toolchain.toml](rust-toolchain.toml)（`stable` + `rustfmt` + `clippy`），安装 `rustup` 后会自动匹配
- **代理内核**：安装 [meow-rs](https://github.com/meow-rs/meow-rs)（`>= 0.30`），放在 `PATH` 下或通过 `MEOWOO_CORE_BINARY`（兼容 `MEOW_CORE_BINARY`）指定路径

建议使用隔离开发模式运行，避免影响你电脑上正在使用的正式版数据与系统代理（双二进制架构需同时构建 `meowoo` 守护进程与 `meowoo-window` 窗口进程）：

```bash
# 先构建常驻守护进程与按需窗口双二进制
cargo build -p meowoo -p meowoo-window

# 隔离单实例锁、ui.sock、端口与数据目录（启动后自动拉起同目录 meowoo-window）
MEOWOO_DEV=1 MEOWOO_NO_SYSPROXY=1 MEOWOO_DATA_DIR=/tmp/meowoo-dev target/debug/meowoo

# 仅调试界面（使用内置演示数据，不启动常驻守护进程与真实内核）
MEOWOO_DEMO=1 cargo run -p meowoo-window
```

## 架构与代码约束

仓库按双二进制职责拆分为 11 个 crate 并内置静态与动态守门测试，PR 需要全部通过：

1. **依赖边界（[architecture_dag.rs](crates/meowoo/tests/architecture_dag.rs)）**
   - 只有 `meowoo-ui` 允许依赖 `rune`，且不得依赖 `meowoo-tray` / `tray-icon`。
   - 常驻守护进程 `meowoo`、`meowoo-ipc` 与 `meowoo-tray` 零 `rune` / `meowoo-ui` 传递依赖（且 `meowoo` 不链接 `Metal` / `QuartzCore`）。
   - 按需窗口进程 `meowoo-window` 仅宿主 `meowoo-ui` + `meowoo-ipc`，不依赖 `tokio` / `meowoo-tray` / 内核托管 crate。
   - `meowoo-model` 保持纯粹，仅依赖 `serde`（零网络、I/O、异步或 UI 依赖）。
   - 工作区禁止直接依赖 `meow-rs` 内部 crate，统一通过进程与 Control API 解耦。
2. **严格 Lint（[Cargo.toml](Cargo.toml)）**
   - `unsafe_code = "forbid"`、`await_holding_lock = "deny"`、`dbg_macro = "deny"`。
   - Clippy 以 `-D warnings` 作为门禁。
3. **回归测试要求**
   - 改动 UI 页面或交互：在 `crates/meowoo-ui/src/page_regression_tests.rs` 补充无头 `Runtime` 回归测试，并使用 `--snap` / `--chrome` 检查渲染截图。
   - 改动核心监督状态机（`crates/meowoo-model/src/core_machine.rs`）：同步更新并运行形式化模型检验 `cargo test -p meowoo-model --test formal_core_machine -- --nocapture`。
   - 改动后台、内核托管、Helper 或平台适配：补充对应的 Rust 单元或集成测试。

## 提交 PR 前的自检

请运行本地全量验证脚本并确认全部通过：

```bash
./scripts/ci.sh
```

脚本会依次执行：

1. `cargo fmt --check`
2. `cargo check --workspace --all-targets`
3. `cargo clippy --workspace --all-targets -- -D warnings`
4. `cargo test --workspace`
5. `cargo build -p meowoo -p meowoo-window`
6. 常驻轻量化基线自检（`resident-audit`：无 GPU 框架链接、关窗零残留、`footprint` ≤ 20 MB）、8 个主页面 `960x640` 窗口 chrome 重叠检查与双二进制隔离真内核 `live-e2e` 冒烟测试

## 隐私与安全提醒

- 提交 Issue、PR 或日志截图前，请务必脱敏订阅链接、节点密码、Token、真实出口 IP 等敏感信息。
- 如发现安全漏洞，请勿直接提交公开 Issue，请参阅 [SECURITY.md](SECURITY.md)。
