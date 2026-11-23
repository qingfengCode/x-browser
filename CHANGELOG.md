# 更新记录

## 未发布

- **MCP 会话频繁报 "Session not found"**：rmcp 的 `LocalSessionManager` 默认 5 分钟无 JSON-RPC 消息即关闭会话（挂着的 SSE 长连接不算活动），会话被移除后客户端后续调用全部收到 404 "Not Found: Session not found"，且不自动重连的客户端（如 ZCode）无法自愈——AI 操作间隙、两次提问之间超过 5 分钟空闲即触发。关闭空闲超时（`session_config.keep_alive = None`）：会话只在客户端显式关闭（DELETE）或服务重启时终结；异常退出的客户端留下的少量会话在本地单用户场景可忽略
- **MCP 2026-07-28 客户端拒载工具列表**：rmcp 3.1 宏生成的 `tools/list` 响应不带 `ttlMs`/`cacheScope` 缓存提示，而 2026-07-28 规范（SEP-2549）把它们列为 MUST —— 按 2026-07-28 连接的严格客户端（TS SDK Zod 校验）整表拒载（"Invalid result for tools/list: ttlMs expected number, cacheScope expected \"public\"|\"private\""）。在 `BrowserMcp` 手写 `list_tools` 覆盖宏生成版本（宏检测到已有方法即跳过生成）：协商版本 ≥ 2026-07-28 时补 `ttlMs: 0`（不缓存——暴露过滤按连接快照变化）+ `cacheScope: "public"`（工具列表对所有调用方一致），旧版本客户端响应保持原样；新增回归测试锁定版本门槛
- **移动版 / 桌面版页面切换**：地址栏手机按钮 + 标签右键菜单可把当前标签切换为移动版页面（iPhone Safari User-Agent + 390×844 手机宽度 letterbox 视口，切换后自动刷新），再点切回桌面版（恢复真实桌面 UA + 全宽内容区）。WebView2 的 UA 是运行时可改设置（`ICoreWebView2Settings2`），在原 webview 上原地切换，不重建标签页、历史不丢；桌面 UA 首次切换时从主 webview 捕获缓存，避免硬编码过期
- **页面缩放**：每个标签页独立缩放（25%–500%，Chrome 式 17 级档位），三个入口共享同一档位表——地址栏 `[−][100%][+]` 步进控件（点击百分比复位、非 100% 时高亮）、chrome 内 `Ctrl + =/-/0` 快捷键、页面获得焦点时由注入桥捕获的 `Ctrl + =/-/0` 与 `Ctrl+滚轮`（含触控板捏合）手势。缩放系数记入标签台账（`TabInfo.zoom`），WebView2 在同 webview 导航间自动保持；MCP / Agent / 脚本的 `set_zoom` 同步走新路径，范围放宽至 0.25–5.0

## v0.1.17（2026-10-21）

### 第九轮 · MCP 工具 schema 兼容性修复

- **严格客户端无法载入工具列表**：MCP 参数中的 `serde_json::Value`（`element_id`、`extract_*` 的 `fields`、`set_dialog_response` 的 `value`）被 schemars 编译为布尔 schema `true`，符合 JSON Schema 规范但被 Claude Code / Anthropic API 等严格客户端整表拒载（"True is not of type 'object'"）。改为带类型的新参数类型（`ElementId` = integer|string、`DialogValue` = boolean|string、`FieldSpec` 结构），反序列化保持同样宽松（模型发数字或字符串 id 均可），生成的 schema 为具体 `anyOf` 且全部内联（无 `$ref`/`$defs`），9 个受影响工具（click/double_click/hover/focus/fill/select_option/extract_all/extract_structured/set_dialog_response）全部修复；新增回归测试锁定"任何工具 schema 不得含布尔子 schema"

### 第八轮 · 远程控制工具预设

- **远程控制 MCP 工具预设**：设置 → 远程控制 → 暴露的工具新增「操作预设」（自动 / 截图 / 代码 / curl / 仿人 / MCP / 增强），一键按智能体的操作方法勾选暴露范围；手动微调后自动显示「自定义」。预设按各模式的实际工具集映射，MCP 未暴露的工具（curl、真实鼠标、工作区源码等）在提示中注明

### 第七轮 · 窗口联动

- **AI 助手窗口跟随主窗口**：侧栏在 Windows 上改为主窗口的 owned window（所有者窗口），浏览器最小化时系统自动隐藏助手、还原时自动带出，不再依赖事件时序；隐藏（关闭）状态下最小化/还原浏览器不会让助手意外重现；单独最小化助手会连同浏览器一起最小化，避免这个无任务栏入口的窗口丢失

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
