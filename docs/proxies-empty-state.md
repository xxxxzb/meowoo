# 代理 · 空状态（补充 [meowoo-design.md](meowoo-design.md)）

原型：[index.html](design/desktop-ui/index.html)，用 `?p=proxies&empty=proxies` 打开（加 `&theme=light` 看浅色）。截图也存在 `design/desktop-ui/shots/` 下。

````carousel
![深色 · 还没有节点](design/desktop-ui/shots/dark-proxies-empty.png)
<!-- slide -->
![浅色 · 还没有节点](design/desktop-ui/shots/light-proxies-empty.png)
<!-- slide -->
![浅色 · 链接格式不对](design/desktop-ui/shots/light-proxies-empty-error.png)
<!-- slide -->
![深色 · 筛选后没有结果](design/desktop-ui/shots/dark-proxies-nomatch.png)
````

**什么时候出现**：`/proxies` 里只有内置的 DIRECT / REJECT / GLOBAL，一般是刚装好、还没添加订阅的时候。

从上到下：
1. **一句话说清现状**：标题「还没有节点」，下面说明节点会出现在这里，以及在那之前所有流量都直接连接。顶栏副标题改成「尚未添加节点 · 流量全部直连」，侧栏「代理」的数量角标隐藏。
2. **唯一的主操作**：订阅链接输入框 + 鸢尾靛主色「添加订阅」按钮，回车也能提交。链接为空或者不是 `http(s)://` 开头时，输入框变成红框，下方一行红字说明原因。提交后按钮显示「正在拉取…」，完成后切换到正常的代理页，并自动测一次速。
3. **其他入口**：「导入配置文件」「从剪贴板粘贴」，用不带底色的按钮，不和主操作抢。
4. **三步提示**：添加订阅 → 自动拉取节点并测速 → 在这里选择出口，第一步点亮。
5. **格式说明**：支持 Clash / mihomo 格式的订阅链接和 YAML 配置文件（meow-rs 的 README 写明兼容 mihomo）。

背景用虚线画出策略组列表和 3×6 节点卡片，位置和有数据时完全一致，提示用户节点会出现在哪里；中间用径向渐变淡出，不干扰文字。

**顺带补的小状态**：已经有节点、但地区筛选或搜索没有匹配结果时，节点区显示一个虚线框，写明当前的筛选条件（如「美国 · 「东京」」），并提供「清除筛选」按钮。

页面表「代理」一行建议补一句：*没有节点时显示添加订阅的空状态*。
