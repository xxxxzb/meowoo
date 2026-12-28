# 生产代码、性能与覆盖率复测

基线为 `548a371510eef718fac6f12c0dfa450a324d1537`。请在同一台 Apple Silicon Mac 上，用相同的 Rust 工具链、锁定依赖和已校验的 meow 内核测量两版。先按[贡献指南](../CONTRIBUTING.md)配置开发环境。基准离线构建，需要本机已有两版依赖和基线提交。测试需要本机回环端口、Unix 套接字、隔离数据目录和临时钥匙串。

## 统计口径

[生产行统计工具](../scripts/production-lines.py)对两版使用相同的 Rust 语法树规则。范围包括每个包的 `src/**/*.rs` 和 `build.rs`，排除 `tests`、`page_regression_tests` 文件及目录、测试函数和仅在测试时编译的模块。示例、工具脚本和测试用例不计入生产代码。

- `physical` 为上述范围的物理行，保留注释和空白。
- `code` 为去掉注释和空白后仍有 Rust 源码的行，含属性、宏定义和独立的括号行。减幅按 `1 − 新版 code / 基线 code` 计算。
- `coverage` 为 LLVM 在上述代码行中记录的命中行数除以可测行数。合并多个测试程序对同一行的命中。分母不包含 LLVM 没有给出行计数的代码。覆盖率须同时查看各包和全仓，行覆盖不代表分支覆盖。

在仓库根目录运行以下命令。首次使用时 `uv` 会解析脚本头中锁定的 Tree-sitter 依赖。覆盖率工具要求 `llvm-profdata`、`llvm-cov` 与 `rustc -vV` 显示的 LLVM 版本匹配。

```bash
set -euo pipefail
base=548a371510eef718fac6f12c0dfa450a324d1537
mkdir -p target
old=$(mktemp -d "$PWD/target/baseline.XXXXXXXX")
git worktree add --detach "$old" "$base"
core=$(./scripts/verified-core.sh)
export PATH="${core%/*}:$PATH"
unset MEOWOO_CORE_BINARY MEOW_CORE_BINARY
uv run scripts/test-production-lines.py
uv run scripts/test-bench-hot-paths.py
uv run scripts/test-bench-resident.py
uv run scripts/production-lines.py "$old" --measure
uv run scripts/production-lines.py --measure --check-against "$old" "$old"/target/coverage/run-*/lines.lcov
```

基线使用独立工作树，确保仓库检查能读到对应版本的跟踪文件。完成下文两版守护进程的构建、保存报告后可用 `git worktree remove "$old"` 清理这棵临时树。只统计行数时运行 `uv run scripts/production-lines.py [源码目录]`。复核已有报告可使用 `--lcov <文件>`，源码必须对应生成报告的版本。`--check-against` 按未舍入的结果检查全仓减幅是否在 25%～30% 内，并分别检查全仓、各包和两版中同一路径文件的生产行覆盖率。删除或改名的文件需要通过所在包和功能测试核对。每次测量独立保存测试日志、原始 profile、合并结果和 LCOV。两版使用同一份统计脚本和 [rustc 包装器](../scripts/coverage-rustc.sh)，仅给工作区包加覆盖率插桩。

## 性能与内存

```bash
uv run scripts/bench-hot-paths.py --rounds 35 --check
uv run scripts/bench-hot-paths.py --rounds 51 --check ordered shuffled
```

[基准脚本](../scripts/bench-hot-paths.py)从 Git 导出原版，复制同一份样例。原版适配器仅替换订阅构建和分维度统计两个调用。两版的排行结果均只保留显示所需维度。脚本先逐字节比对四组输出和三个 YAML 输入，再交替按原版先、新版先的顺序运行。样例通过 `black_box` 保留计算结果。数据准备、预热和计时边界见各示例。

| 示例 | 工作负载 |
| --- | --- |
| [模型](../crates/meowoo-model/examples/hot_paths.rs) | 4,096 条连接的汇总、采样、速率和分维度排行，90 天的 15 分钟账本，计费与校准，4,096 条规则对齐，分组、选路、地区识别及订阅重名处理 |
| [配置](../crates/meowoo-core-manager/examples/profile_paths.rs) | 512 条节点链接，含 512 个节点和 128 个提供者的配置，独立验证节点、严格解析、重复键拒绝和特权配置校验 |
| [IPC](../crates/meowoo-ipc/examples/queue_paths.rs) | 满队列上合并两份各 4,096 条连接的快照 |
| [托盘](../crates/meowoo-tray/examples/tray_paths.rs) | 活跃及空闲图标栅格化，512 节点有序和固定乱序菜单快照 |

每行的 `speedup` 是两版单次操作耗时中位数之比。2 倍吞吐量对应相同工作量耗时减半。报告中的峰值物理内存和峰值 RSS 取自 macOS `time -l`，分别计算各版进程的中位数，含启动和输入准备。负变化表示降低。脚本在独立的 `target/bench-*` 目录保留样例输出、二进制、`samples.jsonl` 与 `summary.tsv`。`--check` 在写出报告后按未舍入数据逐项检查 2 倍吞吐和两项内存均不增加。

避免同时进行编译或其他高负荷任务。小进程的驻留页数会波动。临界结果应保留原批数据，延长交替测量，并对照分配容量、常驻进程和实际窗口的独立结果。微基准不能推断整个应用、网络传输或真实系统代理的速度。

## 守护进程与窗口

沿用上文的基线工作树和内核。只用可信源码构建的本机应用做比较。两版使用各自的构建目录。

```bash
unset MEOWOO_APP_UPDATE_PRIVATE_KEY MEOW_APP_UPDATE_PRIVATE_KEY
export CARGO_PROFILE_RELEASE_DEBUG=1 CARGO_PROFILE_RELEASE_STRIP=false
for checkout in "$old" "$PWD"; do
    (
        cd "$checkout"
        ROOT_DIR="$PWD"
        source scripts/cargo-worktree.sh
        cargo build --offline --locked --release -p meowoo -p meowoo-window --bins
    )
done
uv run scripts/bench-resident.py "$old/target/release" target/release --rounds 6 --windows 24 --check
```

[常驻内存基准](../scripts/bench-resident.py)为每次启动分配独立的主目录、数据目录和本机端口，关闭宿主代理与托盘，使用脚本校验过的真实内核。两版交替先运行。脚本检查套接字权限、内核存活、页面控件树和退出后的文件清理。24 次打开和关闭窗口共轮换八页三遍。只测后台进程，独立内核与窗口进程的内存另计。

脚本用 macOS `proc_pid_rusage` 采样。初次就绪、第 1、12、24 次关窗和最后再等一秒时，分别比较物理占用、RSS 和进程生存期物理峰值的中位数。`--windows 0` 单独测量冷启动及其一秒后的占用。`--check` 会在任一内存中位数增加时返回非零退出码。CPU 时钟计数只作参考。原始数据和汇总表位于 `target/resident-*`。可另按[验证技能](../.agents/skills/verify-meowoo/SKILL.md)运行 `resident-audit` 复核依赖、关窗回收和内存上限。

## 行为与兼容性

- 工作区各包均不发布。内部 Rust 调用有类型变更。四个核心启动或交接成功事件共用 `CoreSession`，用量统计的节点名使用 `Arc<str>`，日期标签使用 `Cow<str>`。代理节点的只读元数据使用 `Box<str>`，保留可选字段的缺省语义。`ResolvedRule` 通过 `raw()` 读取 `id.rule`，合并时每条规则只保留一份文本。IPC 服务可以接收原有的同步发送端或 Tokio 发送端。跨进程仍使用原有的字符串和状态字段。
- 命令和事件要通过 [IPC 往返测试](../crates/meowoo-ipc/tests/protocol_regression.rs)。检查订阅按作用域隔离，旧六表格式可读写，应用升级交接时保留退出恢复数据。
- 订阅与特权配置共用提供者字段检查。安全的大小写别名会规范化。冲突字段、回环探测地址、不合法的本地文件范围和字符串形式的外部插件开关会被拒绝。普通订阅会移除不合规的提供者及失效引用。导入、重载和在线编辑会临时隐藏引用这些规则集的已保存规则，排序以当前可见规则为准。撤销移动时保留之前的其他排序、自定义插入项和暂时缺失的规则及锚点，规则集恢复后重新应用用户编辑和停用状态。规则集不可用时通过 `RuleSource::record_move` 记录可见行的移动。仅在仍有此类移动时，设置和 IPC 中的规则编辑记录才携带可选计数 `filtered_moves`，缺省为零。旧版能读取移动记录，回写时会丢失这个撤销边界。订阅内容更换后会重置该计数，已保存的排序继续生效。订阅替换兜底动作后，仍可调整新兜底规则的位置。带多余空白的非法提供者名称不会遮蔽同名的合法规则集。DNS 上游策略只移除失效成员，缩短后的键与单独设置的策略重名时保留后者。比较时忽略规则集前缀的大小写和成员两侧空白，规则集名称区分大小写。合法的旧 HTTP 缓存路径仍会迁入 `providers/`。
- 守护进程默认使用四个异步工作线程，显式的 `TOKIO_WORKER_THREADS` 设置优先。命令通过异步任务转交，两级队列各自最多容纳 128 项。退出命令在等待第二级队列腾出空间前触发取消。流量转发仍由独立的内核进程处理。控制流每次从 16 KiB 读缓冲开始，WebSocket 帧和消息上限均保持 8 MiB。
- 按[功能验证索引](../.agents/skills/verify-meowoo/features/README.md)运行隔离的真实核心、双进程、常驻内存、页面窗口边界和交互检查。关闭宿主代理写入，使用独立的数据目录。完整检查入口为 `./scripts/ci.sh`。
