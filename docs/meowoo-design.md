# Meowoo · 设计稿

原型：[index.html](design/desktop-ui/index.html)，双击用浏览器打开就能点。数据是模拟的。右上角的 ☀/☾ 按钮或「设置 → 外观」可以切换深浅色。

## 浅色

````carousel
![概览](design/desktop-ui/shots/light-overview.png)
<!-- slide -->
![代理](design/desktop-ui/shots/light-proxies.png)
<!-- slide -->
![连接 + 详情](design/desktop-ui/shots/light-drawer.png)
<!-- slide -->
![规则](design/desktop-ui/shots/light-rules.png)
<!-- slide -->
![DNS](design/desktop-ui/shots/light-dns.png)
<!-- slide -->
![日志](design/desktop-ui/shots/light-logs.png)
<!-- slide -->
![设置](design/desktop-ui/shots/light-settings.png)
````

## 深色

````carousel
![概览](design/desktop-ui/shots/dark-overview.png)
<!-- slide -->
![代理](design/desktop-ui/shots/dark-proxies.png)
<!-- slide -->
![连接 + 详情](design/desktop-ui/shots/dark-drawer.png)
<!-- slide -->
![规则](design/desktop-ui/shots/dark-rules.png)
<!-- slide -->
![DNS](design/desktop-ui/shots/dark-dns.png)
<!-- slide -->
![日志](design/desktop-ui/shots/dark-logs.png)
<!-- slide -->
![设置](design/desktop-ui/shots/dark-settings.png)
````

## 代理 · 空状态

原型：[index.html?p=proxies&empty=proxies](design/desktop-ui/index.html)（加 `&theme=light` 看浅色）

````carousel
![深色 · 还没有节点](design/desktop-ui/shots/dark-proxies-empty.png)
<!-- slide -->
![浅色 · 还没有节点](design/desktop-ui/shots/light-proxies-empty.png)
<!-- slide -->
![浅色 · 链接格式不对](design/desktop-ui/shots/light-proxies-empty-error.png)
<!-- slide -->
![深色 · 筛选后没有结果](design/desktop-ui/shots/dark-proxies-nomatch.png)
````

**什么时候出现**：`/proxies` 里除了内置的 DIRECT / REJECT / GLOBAL 之外什么都没有，一般是刚装好、还没添加订阅的时候。

从上到下：
1. **一句话说清现状**：「还没有节点」，下面写明节点会出现在这里，以及在那之前所有流量都直接连接。顶栏副标题同步改成「尚未添加节点 · 流量全部直连」，侧栏「代理」的数量角标不显示。
2. **唯一的主操作**：订阅链接输入框加鸢尾靛主色「添加订阅」按钮，回车也能提交。链接为空或者不是 `http(s)://` 开头时，输入框变红框，下方一行红字说明原因。提交后按钮显示「正在拉取…」，拉取完成后切换到正常的代理页并自动测一次速。
3. **其他入口**：「导入配置文件」「从剪贴板粘贴」，用不带底色的按钮，不和主操作抢。
4. **三步提示**：添加订阅 → 自动拉取节点并测速 → 在这里选择出口，第一步点亮。
5. **格式说明**：支持 Clash / mihomo 格式的订阅链接和 YAML 配置文件（meow-rs 兼容 mihomo）。

背景是虚线画的策略组列表和 3×6 节点卡片，位置和正常状态完全一致，告诉用户节点会出现在哪里；中间用径向渐变淡出，不干扰文字。

另外补了一个小状态：已经有节点、但地区筛选或搜索没有匹配结果时，节点区显示一个虚线框，写明当前的筛选条件（如「美国 · 「东京」」），并给一个「清除筛选」按钮。

## 菜单栏（生产原生 `NSMenu` 与卡片原型）

> [!NOTE]
> 在当前同 Bundle 双二进制架构下，生产态常驻进程 `meowoo` 使用 **纯原生 macOS `NSMenu`**（由 `crates/meowoo-tray` 托管，零 Rune / Metal 依赖）：点击菜单栏猫耳 `M` 图标（左键或右键）直接展开原生菜单，提供实时状态摘要、系统代理与 TUN 勾选开关、出站模式子菜单、策略组节点切换子菜单、应用更新入口、打开主窗口（按需拉起 `meowoo-window`）与退出 Meowoo。
>
> 下方 [menubar.html](design/desktop-ui/menubar.html)（`?theme=light` 看浅色，`?off=1` 看未接管状态）及 `crates/meowoo-ui/src/menubar.rs` 仅作为无头卡片预览（`meowoo-window --scene menubar*`）与设计参考保留，不会在生产运行时作为独立 Rune 浮窗常驻。

````carousel
![深色 · 接管中](design/desktop-ui/shots/menubar-dark.png)
<!-- slide -->
![浅色 · 接管中](design/desktop-ui/shots/menubar-light.png)
<!-- slide -->
![深色 · 未接管](design/desktop-ui/shots/menubar-dark-off.png)
<!-- slide -->
![浅色 · 未接管](design/desktop-ui/shots/menubar-light-off.png)
````

从上到下按重要程度排：
1. **状态**：一个绿点加一句话说清楚是否在接管流量、当前是什么模式。
2. **出口卡**：现在从哪个节点出去、经过哪几个策略组、延迟多少，下面是实时网速和 40 秒小曲线。未接管时，网速换成一句提示，告诉用户该打开什么。
3. **两个开关块**：系统代理和 TUN，样式参考 macOS 控制中心，打开时图标是鸢尾靛主色。
4. **模式**：规则 / 全局 / 直连。
5. **快速切换**：「节点选择」组里延迟最低的 5 个，点一下就切换；要看更多就点「全部节点」进主窗口。
6. **菜单项**：订阅用量、打开 Meowoo（⌘O）、退出（⌘Q），悬停时整行变成鸢尾靛主色，和系统菜单的交互一致。

菜单栏图标是单色的 M 标志，旁边用两行小字显示上传和下载速度；未接管时图标变暗，速度不显示。

## 设计方向：Obsidian Slate / Cool Porcelain（鸢尾靛 + 海盐青）

| 维度 | 深色（Obsidian Slate） | 浅色（Cool Porcelain） |
|---|---|---|
| 底色 | `#11141c` 窗底、`#0c0e15` 侧栏、`#181c27`–`#151822` 卡片 | `#f5f7fb` 窗底、`#eef0f6` 侧栏、`#ffffff`–`#fcfdfe` 卡片配极淡中性阴影 |
| 强调色 / 直连辅色 | 鸢尾靛 `#5b5fe0` 填充 / `#8d92ff` 线条与高亮（按钮文字纯白 `#ffffff`）；海盐青 `#4ec4b5` 直连辅色 | 鸢尾靛 `#4c4fd4` 填充与高亮（按钮文字纯白 `#ffffff`）；深海盐青 `#168577` 直连辅色 |
| 语义色 | 绿 `#3fca94` / 黄 `#eab454` / 红 `#ef7282` / 蓝 `#64a7fa` | 绿 `#16875d` / 黄 `#b87212` / 红 `#cc3349` / 蓝 `#2563d8` |
| 共同点 | SF Pro + SF Mono，所有数字等宽；清晰字重层级；严格三级文字阶梯（`ink > ink2 > ink3`）；全量 WCAG 2.1 AA 对比度自动化回归检查 | |

每种颜色都是一个主题变量，两套主题共用同一套组件，没有为浅色单独写的组件样式。

## 页面

| 页面 | 主角 | 对应 meow-api |
|---|---|---|
| 概览 | 实时代理/直连堆叠流量图（60 秒 / 5 分钟）+ 速率 + 今日流量、出口信息卡、订阅用量环、今日热门目标与规则命中 | `/traffic` 流、`/statistics`、`/connections`、`/rules` |
| 代理 | 策略组 + 节点卡片（延迟数值 + 信号格），按地区筛选、按延迟排序、测速 | `/proxies`、`/group/{name}/delay` |
| 连接 | 实时表格，点一行看详情（规则、链路、元数据） | `/connections` |
| **统计** | 分流统计（今天 / 7 天 / 30 天 / 90 天堆叠柱状图、占比环形图与多维排行）+ 订阅用量（机场数据 / 本地估算、趋势外推、一键校准与周期阈值提醒） | `/connections`、`/statistics`、本地 90 天流量台账 |
| **规则** | 规则集卡片 + 按顺序排列的规则表：类型、内容、策略、命中次数、最近命中、单条开关、拖动排序 | `/rules`（含 `hit_count`、`disabled`）、`/rules/disable`、`/rules/reorder`、`/rules/append`、`/providers/rules` |
| **DNS** | 解析一个域名（结果、是否 Fake-IP、来源、耗时）；缓存与 Fake-IP 池用量；解析记录表（地址、上游、剩余 TTL） | `/dns/query`、`/dns/results`、`/cache/dns/flush`、`/cache/fakeip/flush` |
| **日志** | 按级别筛选的实时日志，最新的在上面，错误行有淡红底色 | `/logs` 流 |
| 设置 | 外观（深浅模式：跟随系统 / 深色 / 浅色）、订阅、网络、DNS、应用自更新、内核更新、通用 | `/configs`、`/api/subscriptions/{name}` |

> [!NOTE]
> 目前 `/dns/query` 只返回一个 IP，而且会忽略记录类型，所以 DNS 页面没有放 A/AAAA 之类的类型选择。缓存卡片里的「缓存记录」「命中率」「Fake-IP 池用量」三项在 meow-rs 0.30.0 里没有对应接口：位置保留，数值显示「—」，下方有一行提示「当前内核暂未提供这几项数据的接口」。以后内核提供了这个接口，这几项会自动显示出来（原型里用 `?caps=dns` 可以预览有数据时的样子）。
