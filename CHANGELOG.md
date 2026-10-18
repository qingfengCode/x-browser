# 更新记录

## 未发布

### 第六轮 · 交互体验提升

- **动作可视化**：Agent 执行 click / fill / select / drag / 等动作前，目标元素实时高亮（绿色描边 + 编号徽章，滚动后自动跟随）；危险确认等待期间持续高亮
- **危险确认增强**：确认弹窗新增「原因」行（命中的危险关键词 / 全局确认策略）
- **页面变化感知**：注入桥常驻轻量 MutationObserver，`get_page_state` 返回自上次读取以来的 DOM 变化摘要（`added/removed/attr/urlChanged/titleChanged`），Agent 每轮判断「点击是否生效」
- **全局运行状态**：所有 Agent 入口发 `xbr://agent-status` / `xbr://agent-done`，标签栏显示「⚡ AI 运行中」徽章 + ⏹ 终止按钮（新增全局 `stores/agent.ts`）

### 第五轮 · 可观测性与交互补全（对标 Playwright MCP）

- **自动化捕获模式**（引用计数开关，仅 Agent/MCP 会话期间启用，人工浏览零影响）：console 捕获（LRU 200）、network 捕获（fetch/XHR + PerformanceObserver，LRU 300）、alert/confirm/prompt 对话框拦截 + `set_dialog_response` 自动应答；`get_page_state` 附 `viewport` / `consoleErrors` / `failedRequests`
- **语义可访问性**：`get_aria_snapshot` ARIA 语义树（可操作节点带元素 id）；`check_accessibility` axe 子集启发式
- **交互补全**：`double_click` / `focus_element`、`select_option` 支持可见文本匹配、`wait_for_selector` 四状态、`go_back/go_forward`、`set_zoom`、`resize_viewport`（letterbox 居中，截图与坐标保持 1:1）
- **同源 iframe 支持**：状态读取 / 点击 / 填充 / 滚动递归进入同源 iframe（元素带 frame 路径、坐标叠加偏移）
- **真实 OS 键盘**：`type_text` / `key_press`（中文走剪贴板粘贴）

### 第四轮 · 操作准确性完善

- **稳定 id**：元素 id 按「内容签名 + DOM 路径 + 位置容差」配对复用，滚动 / 懒加载不再让 id 重排；移除 `data-xb-id` 残留属性
- **坐标修正**：`pageRectOf` 累加嵌套滚动容器偏移（modal / 聊天窗内不再点偏）；元素新增 `vx/vy` 视口坐标
- **截图叠加编号标注**：截图时在元素上绘制绿色编号框（与 get_state 的 id 对应），视觉模型不再靠脑内对齐坐标；dpr 修正，高 DPI 严格对齐
- **动作验证闭环**：点击后 300ms 探测 URL 变化 / 元素移除 / 焦点转移；动作报 not found 时自动刷新元素列表附在结果里；点击前 `elementFromPoint` 遮挡检测 + disabled 复查
- **字段补全**：元素新增 `disabled` / `readOnly` / `placeholder` / `ariaExpanded`

### 第三轮 · AI 操作浏览器完善

- **正确性**：仿人模式真实鼠标坐标换算补上 webview 偏移；截图与元素坐标对齐；Shadow DOM 元素可操作（`idMap` 持 Element 引用）；React 受控表单可填写（原生 value setter + 完整事件序列）；并行 tool call 全部执行；中文输入按批剪贴板粘贴
- **可靠性**：上下文自动压缩（长任务丢最旧页面快照）；元素列表去重 + 上限 80；`check(expression)` 页面内真实断言；危险确认扩展到 URL + 支付 / 下单 / 结账 / 付款等关键词
- **新工具**：`upload_file`（≤20MB 真实上传）、`drag` / `mouse_drag`、`close_tab`、`scroll_element`、`wait_for_url`、键盘组合键、`hover` 补 pointer 事件序列；MCP 工具 16 → 24

### 第二轮 · 体验优化

- 侧边栏重构为「主模式切换（对话/自动）+ 场景选择（通用/测试/安全/爬虫/分析）」
- 取消的任务不再误记为已完成；停止按钮加「正在停止…」反馈
- 地址栏精简：移除重复 ⚙ / 主页按钮；搜索框 placeholder 随搜索引擎变化
- 标签栏：横向滚动、pinned 标签缩窄、关闭按钮命中区加大
- 设置页：添加配置自动生成 id；模板按场景过滤
- 起始页移除重复书签区；rerun 竞态修复

### 第一轮 · 全面体验优化（24 项）

- **P0**：后退/前进恢复可用；标签 loading 20 秒超时兜底；导航标题显示域名而非完整 URL
- **P1**：地址栏精简、收藏状态实时同步、快捷键补全（Alt+←/→、Ctrl+D/H、Esc）、首启模型引导、起始页重构、场景面板提示优化
- **P2/P3**：错误友好化（`friendlyError` 中文引导）、流式滚动节流、zoom per-tab、CrawlerPanel 校验、FindBar Shift+Enter、模板名截断、弹窗 Esc 统一关闭

### 功能增强（第 N 轮）

- Agent 中途停止（协作式取消令牌）
- 任务步骤回放：历史结果完整回放每一步动作 / 思考 / 结果 + 截图
- 弹窗 / `target=_blank` → 应用内新标签页（外部协议走系统）
- F12 开发者工具；页面缩放（0.25–3.0，每标签独立）
- 标签右键菜单 + 固定（固定标签排前、隐藏关闭钮）；常驻书签栏
- **多模态**：Agent 截图以 base64 回传模型；侧边栏支持选图 / Ctrl+V 粘贴图片；元素坐标带视口位置做 grounding；消息序列化自动适配 OpenAI / Anthropic 双格式；每模型「多模态」开关（关闭后截图工具移除）
- **自动化任务增强**：任务模板（本地持久化）、历史一键重跑、工具集扩充（hover / get_attrs / extract_structured / switch_tab / new_tab / evaluate / wait）、MCP 委托 Agent（`run_agent_task`）
- 截图存 PNG 经 Tauri asset 协议前端内联显示；起始页 `is_newtab` 标记规避 WebView2 `about:newtab` 重定向问题；未配置模型友好引导；设置页「测试连接」；搜索引擎模板可配置；前后端字段统一 camelCase
