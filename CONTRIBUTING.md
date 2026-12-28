# 贡献指南 (Contributing)

感谢你关注并愿意参与 **Meowoo** 的开发！以下是本地开发、架构约束与提交 PR 的简明说明。

## 贡献许可

向本仓库提交代码、文档或图片前，请确认你有权将贡献按 [MIT + NO CLAUDE License（MITNC-1.0）](LICENSE) 授权。提交贡献即表示你同意在该许可下提供自己的贡献，版权仍归原权利人。

引入第三方材料时，请在 PR 中注明来源和许可证，保留原有版权及许可声明，并确认其条款允许相应的使用和分发。

## 本地开发环境

- **操作系统**：macOS 13.0+（仅支持 Apple Silicon）
- **Rust 工具链**：仓库根目录已配置 [rust-toolchain.toml](rust-toolchain.toml)（`stable` + `rustfmt` + `clippy`），安装 `rustup` 后会自动匹配
- **检查与打包工具** 需安装 Xcode 及其命令行工具、`uv` 和 `jq`。维护者上报结果和发布还需要用 GitHub CLI（`gh`）登录仓库所有者账号。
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
   - 改动 UI 页面或交互：在 `crates/meowoo-ui/src/page_regression_tests/` 补充无头 `Runtime` 回归测试，并使用 `--snap` / `--chrome` 检查渲染截图。
   - 改动核心监督状态机（`crates/meowoo-model/src/core_machine.rs`）：同步更新并运行形式化模型检验 `cargo test -p meowoo-model --test formal_core_machine -- --nocapture`。
   - 改动后台、内核托管、Helper 或平台适配：补充对应的 Rust 单元或集成测试。

## 提交 PR 前的自检

请运行本地全量验证脚本并确认全部通过：

```bash
./scripts/ci.sh
```

脚本先核对固定版本的内核、Shell 语法、发布流程回归测试和代码改动对应的测试，再依次执行以下检查。首次运行时会下载 [verified-core.sh](scripts/verified-core.sh) 中指定的内核归档，以后复用缓存，每次解压前都核对 SHA-256。

1. `cargo fmt --check`
2. `cargo check --workspace --all-targets`
3. `cargo clippy --workspace --all-targets -- -D warnings`
4. `cargo test --workspace`
5. `cargo build -p meowoo -p meowoo-window`
6. 常驻轻量化基线自检（`resident-audit`：无 GPU 框架链接、关窗零残留、`footprint` ≤ 20 MB）、8 个主页面 `960x640` 窗口 chrome 重叠检查与双二进制隔离真内核 `live-e2e` 冒烟测试

本地 CI 和 macOS 打包将成品放在当前工作区的 `target/debug` 或 `target/release`，中间文件按工作区路径存入 `target/worktrees/`。脚本会忽略外部指定的 Cargo 构建目录，避免复用其他工作区中带有旧路径的测试程序。首次切换后需要重新编译一次。

涉及性能和代码规模的改动，可按[生产代码、性能与覆盖率复测](docs/refactoring-measurements.md)在同一台机器上比较两版结果。

## 维护者提交同仓库 PR

只在受信任的 Apple Silicon Mac 上执行已经审阅的代码。同步 `origin/main` 后提交改动，在工作区干净时运行以下命令。

```bash
./scripts/ci.sh --push --report
```

通过全部本地检查后，脚本推送当前 PR 分支，并以仓库所有者身份向相同提交上报 `local-ci`。已推送的提交可用 `./scripts/ci.sh --report` 重新验证。日常自检仍用无参数的 `./scripts/ci.sh`，无需登录或上传。Mac 无需安装常驻 Actions runner。

- GitHub 在 Linux 上运行跨平台检查。`CI Gate` 对同仓库代码 PR 核对最新状态的上报账号、提交和 Git 文件树。如果合并结果包含本机未测试的变化，请先同步主分支再重新检查。
- 合入 `main` 时，GitHub 会将 squash 提交的文件树与原 PR 测试结果比对。如需直接复验主干，可在该提交运行 `./scripts/ci.sh --report`。上报前已经失败的工作流需在 Actions 中重新运行失败的任务。
- 外部 fork 的代码 PR 使用 GitHub 托管的临时 Mac，不会向维护者电脑派发任务。托管 Mac 无可用容量时，等资源恢复后再重跑。纯 Markdown 等文档变更可跳过编译。

## 发布 macOS ARM64

| 命令 | 效果 |
| --- | --- |
| `./scripts/release-macos.sh --prepare` | 默认模式。在 `dist/` 生成并检查应用、DMG 和 ZIP，不安装、不推送、不上传 |
| `./scripts/release-macos.sh --publish` | 本机复验主干、打包、推送附注标签、上传 GitHub 草稿并请求签名和公开发布。若上次上传中断，自动从原始包继续 |
| `./scripts/release-macos.sh --resume` | 复用同一提交在 `dist/vX.Y.Z/` 保存的原始包，补传草稿缺少的文件并重新请求发布 |

1. 将 `Cargo.toml` 和 `Cargo.lock` 中的版本更新为高于最新稳定版的版本，通过 PR 合入 `main`。同步到主干最新提交，确认工作区干净。单独推送标签不会启动发布。
2. 确认 GitHub Actions 的 `MEOWOO_APP_UPDATE_PUBLIC_KEY` 和 `MEOWOO_APP_UPDATE_PRIVATE_KEY` 已配置，也支持原有的 `MEOW_APP_UPDATE_*` 名称。仓库内的 [app-update.pub](scripts/app-update.pub) 是随应用分发的验签公钥，须和已安装客户端保持一致。签名私钥只交给 GitHub 签名步骤。
3. 在维护者 Mac 运行 `--publish`。应用由本机 `codesign` 签名，默认使用 ad-hoc，可通过 `MEOWOO_CODESIGN_IDENTITY` 和按需设置的 `MEOWOO_CODESIGN_REQUIREMENT` 配置证书和验签要求。流程不包含 Apple 公证。
4. 前往 [Release macOS](https://github.com/xxxxzb/meowoo/actions/workflows/release.yml) 确认运行成功。GitHub 在 Ubuntu 上核对主干、标签、草稿、SHA-256 和 ZIP 中的应用信息，使用 Ed25519 签署更新清单并自验，上传 `SHA256SUMS.txt` 和 `meowoo-update-manifest.json` 后发布。

### 上传中断后怎样恢复

- 每个附件最多尝试 4 次，依次等待 2、4、8 秒。每次重试都会重新查询 GitHub。已上传且 SHA-256 相同的文件会跳过。GitHub 的[附件上传接口](https://docs.github.com/en/rest/releases/assets#upload-a-release-asset)按文件接收内容，中断的单个文件从头重传。
- 保留原工作区的 `dist/vX.Y.Z/`。如果进程退出或重试耗尽，在原工作区再次运行 `./scripts/release-macos.sh --publish` 即可继续。脚本会复验本地提交、包校验值、CI 状态和草稿编号。若 GitHub 已收到签名请求，请在 Actions 中重跑失败任务，或明确使用 `--resume` 重新请求签名。
- 本机与 GitHub 使用同一草稿编号。遇到 `starter` 状态的未完成附件，脚本会等到最后更新时间已过一分钟，再核对附件编号、文件名、上传者、大小和摘要状态。只清理符合条件且状态未变的占位记录。哈希冲突、草稿被替换、标签指向或主干变化时会停止，请先核对原因。

## 隐私与安全提醒

- 提交 Issue、PR 或日志截图前，请务必脱敏订阅链接、节点密码、Token、真实出口 IP 等敏感信息。
- 如发现安全漏洞，请勿直接提交公开 Issue，请参阅 [SECURITY.md](SECURITY.md)。
