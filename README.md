# x-browser

基于 Tauri 2 + Vue 3 的 **AI 浏览器**：多标签页浏览任意网页 + 侧边栏 AI 助手 + AI 自动化操作网页。

## ✨ 功能

- **多标签页浏览器**：单窗口多 Webview 架构，可加载任意网站（包括 `X-Frame-Options: DENY` 的 Google/GitHub 等，不依赖 iframe）。
- **新建标签页起始页**：搜索框 + 常用网站快捷入口。
- **AI 助手侧边栏**：读取当前页面正文，支持总结 / 问答 / 翻译，**流式逐字输出**。
- **AI 自动化浏览（Agent）**：用自然语言描述任务，AI 自主点击、填表、滚动、跳转、提取内容来完成。基于 ReAct 循环 + DOM 元素编号标注。**危险动作（删除/支付/转账等）弹窗人工确认**。
- **🧪 AI 测试**：自然语言描述用例，Agent 驱动页面执行并逐条断言（PASS/FAIL），自动截图取证，生成测试报告。
- **🛡 AI 安全**：只读扫描页面（表单 CSRF/敏感信息泄露/http 链接/混合内容/可疑外部资源），按 高/中/低 分级输出安全报告 + 证据截图。
- **🕷 AI 爬虫**：智能模式（AI 推断选择器并翻页）或精确模式（指定 URL+CSS 选择器+字段映射，批量并发抓取），结果可导出 **CSV/JSON**。
- **📊 AI 数据分析**：自动抽取页面表格/数据 → LLM 清洗分析 → 输出关键统计、趋势、Top 关注项和洞察。
- **结构化抽取**：CSS 选择器抽取、表格→JSON、链接列表、`waitForSelector`/`waitForLoad` 等待原语，支持 SPA/懒加载。
- **页面截图**：Windows 用 `PrintWindow`（PW_RENDERFULLCONTENT）像素级捕获当前页（测试视觉回归/安全取证）。
- **历史结果**：4 个场景的运行结果自动持久化，可查看/删除（侧边栏 📁）。
- **可配置多模型**：支持 OpenAI / 智谱 GLM / Ollama（OpenAI 兼容格式）和 Anthropic Claude。API Key 仅保存在本地。
- **历史记录 / 书签**：本地持久化，可搜索。
- **页内搜索（Ctrl+F）**：高亮匹配项并逐个跳转。
- **键盘快捷键**：Ctrl+T 新建、Ctrl+W 关闭、Ctrl+L 聚焦地址栏、F5/Ctrl+R 刷新、Ctrl+Tab 切换标签、Ctrl+1-9 跳转、Ctrl+F 搜索。
- **智能地址栏**：自动识别网址 / 搜索词。
- **自定义暗色标题栏**：无边框深色窗口（原生标题栏关闭），标题栏含「关于」按钮（可检查 / 下载 / 安装更新）+ 最小化 / 最大化 / 关闭；拖拽标题栏移动窗口，双击切换最大化。

## 🔧 体验完善

- **截图存 PNG**：经 Tauri asset 协议（`convertFileSrc`）在前端内联显示，用于测试取证 / 历史结果缩略图。
- **起始页可靠显示**：用 `is_newtab` 标记 + 加载 `about:blank`，新标签页的 webview 移至屏外，让起始页覆盖层正确露出（规避 WebView2 把 `about:newtab` 重定向成错误页的问题）；地址栏新标签页显示为空。
- **未配置模型引导**：场景面板在没配置 AI 模型时给出友好引导并一键跳转设置，而非报错。
- **设置页连接测试**：每个 provider 可「🔌 测试连接」，验证 Base URL / API Key / 模型是否有效（支持未保存的表单值）。
- **搜索引擎可配置**：设置中可自定义地址栏搜索引擎模板（`{}` 或 `%s` 占位符），留空用 Bing。
- **配置字段修正**：`ProviderConfig`/`Settings`/`TabInfo` 统一 `camelCase` 序列化，修复前后端字段不一致的潜伏问题。

## 🚀 功能增强（第 N 轮）

- **Agent 中途停止**：运行中的场景任务可随时「⏹ 停止」（协作式取消令牌，循环边界 + LLM await 后检查），跑飞的爬虫/测试不再只能关程序。
- **任务步骤回放**：历史结果（JobsView）展开后完整回放每一步的动作 / 参数 / 思考 / 结果（PASS/FAIL 着色）+ 截图，不再只看 summary。
- **弹窗/新窗口 → 应用内标签**：`window.open` / `target=_blank` 现在在应用内开新标签页（而非裸窗口）；外部协议（mailto 等）走系统。
- **开发者工具**：F12 / Ctrl+Shift+I 切换当前页 DevTools（debug 构建）。
- **页面缩放**：Ctrl+加号 / 减号 / 0（0.25–3.0，每标签独立）。
- **标签右键菜单 + 固定**：右键标签可固定 / 取消固定（固定标签排前、隐藏关闭钮）、重新加载、复制链接、关闭、关闭其它标签。
- **常驻书签栏**：地址栏下方常驻书签栏，点击导航、右键删除/新标签打开，收藏后实时刷新。

## 🖼️ 多模态（视觉模型）

让 AI 能「看」图片，支持 OpenAI Vision / Claude / GLM-4V 等视觉模型：

- **Agent 看截图**：测试/安全/数据分析场景调用 `screenshot` 工具后，截图以 base64 image 回传给模型（不再只存文件）——AI 可视觉验证 UI 渲染、读图表、做视觉回归判断。
- **侧边栏发图**：问答模式支持 📎 附件选图 / **直接粘贴图片**（Ctrl+V），让 AI 分析任意截图、商品图、图表。图片以 data URI 经 `Content::Parts` 多模态消息发送。
- **页面元素坐标**：`getState()` 现在每个可交互元素带 `x/y/width/height`（视口+滚动坐标），配合截图让视觉模型做 grounding（知道元素在画面哪个位置）。
- **Message 多模态**：`content` 改为 `Text | Parts` 枚举——纯文本仍序列化为字符串（兼容旧模型），含图时序列化为 `[{type:text},{type:image_url}]`（OpenAI）/ image block（Anthropic），自动适配双格式。

> **模型多模态开关**：⚙ 设置 → 模型 中每个模型都有「多模态（支持图片输入）」开关。关闭后智能体的**「截图 / 仿人」操作方法不可用**（下拉中置灰、后端兜底拦截，`screenshot` 工具也会从工具集移除，图片永远不会进上下文）；开启后恢复。文本模型（如 deepseek、glm-4-plus）应关闭，视觉模型（如 `gpt-4o` / `glm-4v`）应开启。旧配置未保存过该字段时默认视为开启，避免既有截图流程失效。

## 🔌 MCP Server（外部 AI 工具控制浏览器）

本浏览器内置 **MCP Server**，把浏览器控制能力暴露给外部 AI 工具（Claude Desktop / Cursor 等），让它们通过标准协议控制浏览器。

**可用 MCP 工具**（39 个）：

| 工具 | 说明 |
|---|---|
| `navigate` | 导航到 URL/搜索词 |
| `get_page_state` | 获取页面状态（元素列表 + 坐标 + 正文） |
| `click_element` | 按 id 点击元素 |
| `fill_element` | 填充输入框 |
| `scroll` | 滚动页面 |
| `extract_text` | 提取页面正文 |
| `extract_table` | 提取表格→JSON |
| `extract_links` | 提取所有链接 |
| `extract_all` | 提取页面全部结构化数据 |
| `extract_structured` | 按字段映射提取单条记录 |
| `find_in_page` | 页内搜索 |
| `wait_for_selector` | 等待元素达到指定状态（attached/visible/hidden/detached，SPA/懒加载） |
| `wait_for_load` | 等待页面加载完成 |
| `wait` | 暂停指定毫秒 |
| `select_option` | 选择下拉框选项（按 value 或可见文本 label） |
| `press_key` | 模拟按键（支持组合键） |
| `hover_element` | 悬停元素（展开菜单） |
| `double_click` | 双击元素 |
| `focus_element` | 聚焦元素（不点击） |
| `screenshot` | 截图→base64 PNG（多模态，AI 可看图） |
| `list_tabs` | 列出所有标签页（id/title/url） |
| `new_tab` | 新建标签页 |
| `switch_tab` | 切换标签页 |
| `close_tab` | 关闭标签页 |
| `go_back` / `go_forward` | 浏览器历史后退 / 前进 |
| `set_zoom` | 设置页面缩放（0.25–3.0） |
| `resize_viewport` | 模拟视口尺寸（响应式测试，letterbox 居中，截图同步裁剪） |
| `get_console_messages` | 读取页面 console 输出（可按 level 过滤） |
| `get_network_requests` | 读取页面网络请求记录（可按 URL/状态过滤） |
| `get_aria_snapshot` | ARIA 语义树快照（role/name，Playwright 风格） |
| `check_accessibility` | axe 风格无障碍检查（alt/label/重复 id 等） |
| `get_dialogs` | 读取拦截到的 alert/confirm/prompt 对话框 |
| `set_dialog_response` | 预设 confirm/prompt 自动应答 |
| `set_automation` | 开关自动化捕获模式（console/network/对话框，引用计数） |
| `type_text` / `key_press` | 真实 OS 键盘输入（物理按键 / 组合键，含中文剪贴板粘贴） |
| `evaluate` | 执行任意 JS（escape hatch） |
| `run_agent_task` | 委托内置 Agent 跑自主任务（含场景预设、危险确认、多模态截图） |

### 配置 Claude Desktop

在「设置 → MCP 服务」中启用服务端后，浏览器会自动生成访问 Token 和客户端配置（URL + Authorization 请求头），点击「复制配置」即可。粘贴到 Claude Desktop 的配置文件 (`claude_desktop_config.json`)：

```json
{
  "mcpServers": {
    "x-browser": {
      "url": "http://127.0.0.1:16699/mcp",
      "headers": {
        "Authorization": "Bearer <自动生成的 Token>"
      }
    }
  }
}
```

Cursor 同理（支持 `url` 形式的 HTTP MCP server）。

> MCP Server **默认关闭**，需在「设置 → MCP 服务」中手动启用。监听地址可配置（默认 `127.0.0.1`，仅本机；改 `0.0.0.0` 可局域网访问，凭自动生成的 Token 认证），默认端口 `16699`。基于 Streamable HTTP transport（MCP 2025+ 规范）。

## 🤖 自动化任务增强

- **通用自动化面板**：侧边栏「自动」tab，自然语言描述任意任务，Agent 自主完成（导航/点击/填写/抽取/截图/多标签操作/任意 JS）。
- **任务模板**：常用任务可保存为模板，一键复用（持久化到本地）。
- **历史重跑**：JobsView 每个 Job 加「↻ 重跑」按钮，一键重新执行历史任务。
- **工具集大幅扩充**（7 个新工具）：
  - `hover`：悬停（菜单展开/tooltip）
  - `get_attrs`：读元素任意属性
  - `extract_structured`：单条记录结构化抽取
  - `switch_tab` / `new_tab`：多标签操作
  - `evaluate`：任意 JS 执行（escape hatch）
  - `wait`：显式等待（SPA 动画/AJAX）
- **场景配置修正**：Crawler 加 `get_state`（修复 prompt 与白名单矛盾）；Generic 补全 `screenshot/wait/hover/extract_all` 等关键工具；Analytics 加 `navigate/get_state`。
- **MCP 委托 Agent**：MCP Server 新增 `run_agent_task` 工具，Claude Desktop 可委托内置 Agent 跑自主任务（含场景预设、危险确认、多模态截图）。

## 🎯 AI 操作浏览器完善（第三轮）

系统性修复 Agent 操作浏览器的正确性 / 可靠性问题并补齐功能：

**正确性修复**：
- **仿人模式点击点准**：真实鼠标坐标换算补上 webview 在窗口内的偏移（侧边栏 + 地址栏），不再系统性点偏
- **截图与元素坐标对齐**：截图裁剪到 webview 区域，截图像素 ↔ 元素坐标一一对应（视觉 grounding 不漂移）
- **Shadow DOM 元素可操作**：元素编号改为 `idMap` 直接持有 Element 引用，`querySelector` 够不到的 shadow 内部元素也能点击/填充
- **React 受控表单可填写**：`fill` 改用原生 value setter + 完整事件序列，不再被 React 重渲染回滚
- **并行工具调用全部执行**：模型一次返回多个 tool call 时逐个执行（此前只跑第一个，其余静默丢弃）
- **中文输入提速**：连续 CJK 字符按批剪贴板粘贴一次（此前逐字 Ctrl+V，几十字要卡十几秒）

**可靠性**：
- **上下文自动压缩**：长任务消息超限时从最旧页面快照开始丢弃并提示可重新读取（`get_state`/`screenshot` 兜底），不再爆上下文
- **元素列表去重 + 上限**：按内容+坐标去重、视口优先、上限 80 个；祖先 `visibility:hidden` 容器内的元素不再误报
- **元素状态字段**：`value` / `checked` / `selected`，模型能判断表单当前状态
- **测试断言真实执行**：新工具 `check(expression)` 在页面内真实求值 JS 并返回 `{passed, value}`，测试场景断言不再形同虚设
- **危险动作确认扩展**：点击确认匹配扩大到链接 URL + `buy/purchase/checkout/subscribe/购买/下单/结账/付款` 等关键词；`navigate` 目标命中危险词也走人工确认

**新功能**：
- `upload_file`：真实上传文件（≤20MB，base64 → File → DataTransfer）
- `drag`（合成 DnD）/ `mouse_drag`（仿人真实拖拽）
- `close_tab`：Agent 可关标签页（自动重绑定活动标签）
- `scroll_element`：滚动页面内滚动容器（modal/聊天窗）
- `wait_for_url`：等待 URL 变化；`navigate` 改为等 `waitForLoad` + 稳定时间
- 键盘组合键：`press_key("ctrl+shift+i")`（仿人真实按键 + 合成模式双支持，补 `keyCode/which`）
- `hover` 补 pointer 事件序列（JS 悬停菜单可触发）
- `list_tabs` 输出 `id | title | url`
- **MCP 工具 16 → 24**：`new_tab` / `switch_tab` / `close_tab` / `evaluate` / `extract_all` / `extract_structured` / `wait_for_load` / `wait`

## 🎯 操作准确性完善（第四轮）

系统性提升 AI 操作浏览器的**定位准确性与验证闭环**：

**元素定位机制**：
- **稳定 id（不再漂移）**：元素 id 按「内容签名 + DOM 路径 + 位置容差」与上一轮配对复用——滚动、懒加载、小重渲染不再让所有 id 重排；`byId` 移除 querySelector 回退，杜绝残留 `data-xb-id` 属性把点击导向"已不在列表"的旧元素
- **去重修正**：坐标桶改为页面坐标（滚动不再改变去重结果），桶碰撞时按钮/输入控件优先保留
- **坐标修正**：新增 `pageRectOf` 累加所有嵌套滚动容器偏移——modal/聊天窗内元素在仿人模式（真实鼠标）下不再点偏；元素新增 `vx/vy` 视口坐标字段（与截图 1:1 对应）
- **点击前检查**：`elementFromPoint` 遮挡检测（被 cookie 横幅/遮罩盖住的元素报 "covered by ..."）+ disabled 复查；fill 检查 disabled/readOnly

**视觉 grounding**：
- **截图叠加编号标注**：截图时在元素上绘制绿色编号框（5×7 点阵数字），视觉模型看到数字即可对应 get_state 的元素 id——不再靠裸截图脑内对齐坐标
- **dpr 修正**：截图裁剪与标注按窗口缩放比例换算，高 DPI 下截图与元素坐标严格对齐

**动作验证闭环**：
- **点击后生效探测**：click 等待 300ms 探测 URL 变化 / 元素移除 / 焦点转移，结果如 `click 5: ok (urlChanged=true)`——模型能确认动作生效，避免盲目重复点击
- **失效自动刷新**：动作报 "not found" 时引擎自动重新 get_state 并把最新 25 个元素摘要附在结果里，模型当轮即可用新 id 重试
- **危险确认不静默降级**：目标信息读取失败时确认模式直接拒绝点击（不再盲点），普通模式标注 `(target unverified)`
- **提示词与工具描述**：全面指导模型"动作后用 get_state/screenshot 验证、元素不存在先刷新再重试、截图编号框 = 元素 id"

**字段补全**：元素新增 `disabled` / `readOnly` / `placeholder` / `ariaExpanded`，模型能判断控件是否可交互

## 🎯 可观测性与交互补全（第五轮，对标 Playwright MCP）

补齐 AI↔浏览器交互中缺失的**可观测性**与**交互能力**，内置 Agent 与 MCP Server 共用同一注入桥：

**自动化捕获模式（不影响人工浏览）**：
- **引用计数开关**：`setAutomation(on)` 仅在 Agent 任务 / MCP 会话运行期间启用捕获，运行结束自动释放——日常人工浏览零影响
- **console 捕获**：包装 console.* + window error/unhandledrejection → `get_console_messages({level, limit})`，LRU 200 条
- **network 捕获**：包装 fetch/XHR + PerformanceObserver('resource') → `get_network_requests({url, status, limit})`，LRU 300 条，失败请求 status=0
- **对话框拦截**：alert/confirm/prompt 被记录到缓冲，`set_dialog_response(type, value)` 可预设自动应答（默认 alert 放行 / confirm false / prompt null），`get_dialogs()` 读取
- **状态摘要**：`get_page_state` 新增 `viewport` / `consoleErrors`（最近 5 条 error）/ `failedRequests`（最近 5 条）——Agent 每轮自动感知页面故障

**语义可访问性（Playwright 风格）**：
- **ARIA 快照**：`get_aria_snapshot({maxNodes})` 语义树（role/name/checked/expanded/level，深度 ≤8、节点 ≤400），可操作节点带元素 id
- **无障碍检查**：`check_accessibility()` axe 子集启发式（img 无 alt、控件无名称、输入无 label、重复 id、aria-hidden 含可聚焦元素），同源 iframe 一并检查

**交互补全**：
- `double_click` / `focus_element`（聚焦不点击）
- `select_option` 支持按**可见文本 label** 匹配（value 不匹配时）
- `wait_for_selector` 支持 `attached / visible / hidden / detached` 四种状态
- `go_back` / `go_forward` 历史导航；`set_zoom` 缩放；`resize_viewport` 视口模拟
- MCP 新增真实 OS 键盘 `type_text` / `key_press`（仿人输入，中文走剪贴板粘贴）

**同源 iframe 支持**：
- `get_page_state` / 点击 / 填充 / 滚动递归进入同源 iframe（`contentDocument`），元素带 `frame` 路径，坐标自动叠加 iframe 偏移
- 跨域 iframe 受浏览器安全策略限制不支持（同源策略），仅提示用户

**视口对齐（视觉 grounding 不漂移）**：
- `resize_viewport` 后 webview 按 letterbox 居中，截图裁剪与真实鼠标坐标换算同步使用 effective rect——截图像素 ↔ 元素坐标保持 1:1

## 🎯 交互体验提升（第六轮）

让「AI 在干什么」对用户完全可见、可干预、可感知：

**动作可视化（AI 操作实时可见）**：
- Agent 执行 click / fill / select / drag / double_click / focus / scroll / upload 前，目标元素在页面上**实时高亮**（绿色描边 + 编号徽章，与截图标注同风格 #00E676 / #212134）——用户亲眼看到 AI 即将操作哪个元素
- 高亮挂在元素上，滚动/重排后自动跟随；动作完成后立即清除，不影响 Agent 截图
- 危险确认等待期间目标元素**持续高亮**，用户看清「确认的是什么」再点允许/拒绝

**危险确认增强**：
- 确认弹窗新增「原因」行：命中哪个危险关键词（支付/删除/转账…），或场景的全局确认策略——不再是笼统的"需要确认"
- `xbr://agent-confirm` 事件新增 `reason` / `dangerous` 字段（旧版前端兼容，字段可选）

**页面变化感知（Agent 智能感）**：
- 注入桥常驻轻量 MutationObserver（仅计数，无遍历开销），仅 Agent/MCP 会话期间运行
- `get_page_state` 新增 `changes` 字段：自上次读取以来的 DOM 变化摘要 `{added, removed, attr, urlChanged, titleChanged, first}`——Agent 每轮自动判断「点击是否生效 / 页面是否重排」，减少盲目重试
- 导航后变化跟踪随 `setAutomation` 重放自动恢复

**全局运行状态（AI 运行中徽章）**：
- 所有 Agent 入口（批量任务 / 视觉 Agent / 对话）开始发 `xbr://agent-status`，结束（含取消/报错/步数上限）发 `xbr://agent-done`——覆盖全部退出路径
- 标签栏显示「⚡ AI 运行中」徽章 + ⏹ 终止按钮：切换面板、切换标签页后依然可见，随时一键停止
- 新增 `src/stores/agent.ts` 全局 store，状态跨组件共享

## 🔧 全面体验优化

系统性修复 24 项可用性问题，让浏览器真正好用易用实用：

**P0 核心修复**：
- **后退/前进恢复可用**：导航后正确更新 `canGoBack`/`canGoForward`，按钮不再永久灰色
- **标签 loading 超时兜底**：20 秒未收到加载完成信号自动清除 spinner，不再永久卡转
- **导航标题不再退化**：导航瞬间显示域名（而非完整 URL），视觉更稳定

**P1 体验改进**：
- **地址栏精简**：移除冗余主页按钮（功能与 Ctrl+T 重复），后退/前进按 `canGoBack` 启用
- **收藏状态实时同步**：书签栏/历史记录里的增删会即时反映到地址栏星标
- **快捷键补全**：Alt+←/→ 导航、Ctrl+D 收藏、Ctrl+H 历史、Esc 关闭弹窗
- **首启引导**：未配置模型时侧边栏显示醒目引导 + 一键设置入口
- **起始页重构**：移除与地址栏重复的搜索框，改为书签快捷入口 + 常用网站
- **场景面板提示优化**：各面板区分快速操作与 Agent 模式

**P2/P3 细节打磨**：
- **错误友好化**：`friendlyError` 函数区分 401/网络/未配置等常见错误，给出中文引导
- **流式滚动节流**：长回复不再每个 token 强制滚动，减轻卡顿
- **zoom per-tab**：切换标签时重置缩放基准，不再跳变
- **CrawlerPanel 校验**：缺少字段名/URL 时给出明确错误提示而非静默失败
- **FindBar Shift+Enter**：支持向上搜索
- **模板名优化**：自动截取前 20 字 + 省略号，可读性更好
- **弹窗 Esc 统一关闭**：FindBar/Settings/Library/Jobs 都支持 Esc

## 🎨 第二轮体验优化

系统性修复第二轮审计发现的 16 项问题：

**侧边栏重构**：
- 6 个 tab 分为两层：**主模式切换**（💬 对话 / 🤖 自动，大按钮平分宽度）+ **场景选择**（通用/🧪测试/🛡安全/🕷爬虫/📊分析，仅非对话模式显示），不再折行
- 对话 vs 自动加了图标和 title 说明，用户一眼能区分

**Agent 运行体验**：
- 取消的任务不再误记为"已完成"（检测"已停止/已取消"关键词→标为 failed）
- 停止按钮加"正在停止…"状态反馈（`stopping` ref），不再点了没反应
- 进度显示从"当前第 N 步"改为"已完成 N 步"，语义准确
- 清理死代码（空的 `watchStop` 函数 + 中间位置的 import）

**地址栏精简**：
- 移除与侧边栏重复的 ⚙ 按钮（设置入口唯一化）
- ☰ 按钮明确为"历史记录 (Ctrl+H)"
- ★ 按钮加 Ctrl+D 提示
- 搜索框 placeholder 根据搜索引擎动态变化（"用 Google 搜索…"等）

**标签栏改进**：
- 加横向滚动（标签多了不再被挤出可视区）
- pinned 标签真正缩窄（隐藏标题，仅显示图标，40-60px 宽）
- 关闭按钮命中区加大（min 20×20px）

**设置页简化**：
- 添加配置不再需要手填 id（自动生成），用户只需点"+ 添加配置"
- 模板支持按 scene 过滤（GenericPanel 只显示 generic 模板）

**其它修复**：
- 起始页移除与 BookmarksBar 重复的书签区
- rerun 竞态修复（切 mode 后等 nextTick + 50ms 再派发事件）
- CSS 残留清理

## 🏗️ 架构

```
┌─ Rust 后端 (src-tauri) ──────────────────────────────┐
│ webview_manager  单窗口多 Webview 标签页管理          │
│ injection        注入到每个网页的 agent bridge (JS)   │
│ llm              统一 LLM 层 (含 SSE 流式)            │
│ agent            ReAct 循环 + 危险动作确认控制器       │
│ storage          配置/历史/书签 (tauri-plugin-store)  │
└──────────────────────────────────────────────────────┘
          ▲ eval_with_callback (跨域 JS 注入，回传页面状态/动作结果)
┌─ Vue 前端 (src) ────────────────────────────────────┐
│ TabBar / AddressBar  浏览器 chrome (镂空内容区)      │
│ AiSidebar            问答 + 自动任务入口             │
│ AgentPanel           Agent 执行过程可视化            │
│ SettingsView/...     设置 / 历史书签                 │
└──────────────────────────────────────────────────────┘
```

**关键技术点**：
- 标签页 = 挂到主窗口的独立 Webview；非活动标签页移出屏幕实现隐藏。
- 跨域网页控制：用 Tauri 原生 `Webview::eval()` / `eval_with_callback()`（宿主层特权调用，不受同源策略限制）向外部网页注入脚本，**不依赖 Playwright/CDP**（CDP 仅 Windows WebView2 可用，无法跨平台）。
- 注入的 `agent_bridge.js` 给可交互元素打编号 (`data-xb-id`)、生成语义树、执行点击/输入/滚动/提取——这是 Agent 自动化的基础。

## 🚀 快速开始

### 前置要求
- [Node.js](https://nodejs.org/) 18+
- [Rust](https://rustup.rs/) (stable)
- Windows: WebView2 runtime（Win10/11 通常已预装）
- macOS / Linux: 系统 WebView（WKWebView / WebKitGTK）

### 开发运行
```bash
npm install
npm run tauri dev
```

### 构建
```bash
npm run tauri build
```

### 发布更新（自动更新）

应用内置自动更新（「关于」对话框 → 检查更新），更新源为 GitHub Releases：

1. **构建并签名**：发布时设置私钥环境变量，安装包会被自动签名：
   ```bash
   export TAURI_SIGNING_PRIVATE_KEY_PATH=src-tauri/updater.key   # 或 TAURI_SIGNING_PRIVATE_KEY=私钥内容
   npm run tauri build
   ```
   私钥在 `src-tauri/updater.key`（**请妥善保管，丢失后无法再发布更新**），公钥已写入 `tauri.conf.json` 的 `plugins.updater.pubkey`。
2. **发布 Release**：在 [qingfengCode/x-browser](https://github.com/qingfengCode/x-browser) 创建 Release（tag = 新版本号），上传：
   - 安装包：`src-tauri/target/release/bundle/nsis/*-setup.exe`
   - 更新清单：`src-tauri/target/release/bundle/nsis/x86_64-pc-windows-msvc.json`（构建自动生成，须保持 `<target>-<arch>.json` 命名）
3. 应用内「关于 → 检查更新」即可发现并下载安装新版本。

> 更新端点在 `tauri.conf.json` 的 `plugins.updater.endpoints`（当前指向 GitHub Releases latest）。开发模式（`tauri dev`）不检查更新，机制仅在发布构建中生效。

## ⚙️ 配置 AI 模型

首次使用：点击地址栏右侧 **⚙** 或侧边栏 **⚙** → 添加一个配置 → 填入 Base URL / API Key / 模型名 → 保存。

内置预设：
| 服务 | format | Base URL | 模型示例 |
|---|---|---|---|
| 智谱 GLM | openai | `https://open.bigmodel.cn/api/paas/v4` | `glm-4-plus` |
| OpenAI | openai | `https://api.openai.com/v1` | `gpt-4o` |
| Ollama(本地) | openai | `http://localhost:11434/v1` | `qwen2.5:7b` |
| Claude | anthropic | `https://api.anthropic.com/v1` | `claude-3-5-sonnet-20241022` |

## 🌐 浏览器代理

在「设置 → 代理」中为网页浏览配置代理（WebView2 标签页）：

- **跟随系统**（默认）：使用系统 / WebView2 默认连接设置
- **直连**：忽略系统代理，不走任何代理
- **手动代理**：填写协议（HTTP / SOCKS5）、服务器地址与端口，例如 `HTTP 127.0.0.1:7890`（Clash 默认）或 `SOCKS5 127.0.0.1:1080`

注意：

- 代理在标签页**创建时**固定：修改后新开标签页生效，已打开的标签页不受影响（可重开后生效）
- 本地地址（127.0.0.1）自动绕过代理，本地 MCP 服务不受影响
- 仅作用于网页浏览；智能体 / 聊天的大模型请求不走此代理
- 需要用户名/密码认证的代理暂不支持

## 📜 脚本工作区

在侧边栏切换到 **「脚本」**，设置一个**工作区目录**后，即可在该目录中编写并运行 JS 脚本来控制浏览器（不需要安装 Node —— 脚本直接在浏览器内置 JS 引擎中执行）。

**工作区能力**：列出 / 读取 / 写入 / 删除目录内文件（路径限定在工作区内，脚本也可通过 `xbr.readFile / writeFile / listFiles` 读写文件）。

**脚本能力**（注入的 `xbr` 对象，均为 async，需 `await`）：

| 类别 | 方法 |
|---|---|
| 导航 | `xbr.navigate(url, tabId?)` / `goBack` / `goForward` / `waitForLoad` |
| 页面状态 | `xbr.getState()`（URL/标题/正文/可交互元素+坐标） |
| 交互 | `click(elementId)` / `fill(elementId, value)` / `scroll(direction)` / `typeText` / `pressKey` / `evaluate(js)` |
| 提取 | `extract()` / `extractAll({selector, fields})` / `extractTable` / `extractLinks` / `getAriaSnapshot` / `getConsoleMessages` / `getNetworkRequests` |
| 等待 | `wait(ms)` / `waitForSelector(selector, {timeout, state})` |
| 标签页 | `listTabs()` / `newTab(url?)` / `switchTab(ref)` / `closeTab()` |
| 布局 | `screenshot()`（base64 PNG）/ `setZoom` / `setViewport` / `setAutomation` |
| 智能体 | `agentTask(task, {scene})` 委托内置 Agent 完成任务 |
| 工作区 | `readFile(relPath)` / `writeFile(relPath, content)` / `listFiles()` |
| 输出 | `console.log(...)` 实时显示在面板输出区 |

**示例**（首次设置工作区自动生成 `demo.js`）：

```js
await xbr.navigate("https://news.ycombinator.com");
await xbr.waitForLoad(15000);
const state = await xbr.getState();
console.log("标题:", state.title);
const links = await xbr.extractLinks();
console.log("共", links.count, "个链接");
const shot = await xbr.screenshot();
await xbr.writeFile("screenshot.txt", "data:image/png;base64," + shot.image);
```

**注意**：脚本运行在浏览器界面上下文（与前端同信任级别），可读写工作区文件并控制浏览器 —— 请只运行你自己编写或信任的脚本。同步死循环无法通过「停止」中止（仅在 `await xbr.*` 处可中止）。

**历史**：每次运行结束（成功/报错/停止）自动存档为一条历史会话（📜），在侧边栏顶部 🕘 中查看；点击可恢复当时的脚本代码与输出。与对话/智能体历史共用同一列表（上限 50 条）。

## ✨ 技能（Skills）

把有价值的会话总结为可复用的「技能」，在智能体任务中随时加载：

- **总结为技能**：侧边栏顶部「✨」按钮 → 用当前模型把**当前会话**（对话 / 智能体 / 脚本）总结为一条技能（名称 + 描述 + 操作步骤），保存到本地
- **手动加载**（智能体模式）：操作方法栏右侧「✨ 技能」下拉选择技能；选中后出现「📥 加载 / 🗑」操作行，点「📥 加载」把技能内容插入任务输入框（可编辑后再发送）
- 技能存储在本地（上限 50 条），点击「✨」时若未配置模型会禁用

## 🤖 使用 Agent 自动任务

1. 侧边栏切换到 **「自动任务」** 标签。
2. 输入任务，例如：`搜索今天的科技新闻并打开第一条`。
3. Agent 面板会实时显示每一步的思考与动作。

**操作方法**（智能体输入框上方下拉选择）：

| 模式 | 说明 |
| --- | --- |
| 自动 | 按任务关键词自动挑选下面的模式（模型分类兜底） |
| 截图 | 视觉模式：每轮给模型页面截图 + 编号元素清单，按元素 id 操作 |
| 代码 | 用 `evaluate` 写 JS 驱动页面（持久 `window.__code` 沙箱） |
| curl | 直接发 HTTP 请求（绕 CORS、可带当前页面 Cookie）测接口 |
| 仿人 | 真实鼠标/键盘在页面坐标上操作（光标可见移动） |
| MCP | 接入外部 MCP 服务器（搜索等），工具合并进 Agent |
| **增强** | **前后端代码联合分析**：`page_source` 取页面前端源码（可带 `scripts: true` 拉取外部脚本内容，引擎端抓取绕 CORS）；`list_files` / `read_file`（支持行范围）/ `search_files`（工作区代码搜索）读后端源码——自动跳过 node_modules 等生成目录；对照理解页面↔接口关系后精准操作浏览器（可用 `curl` 直接测接口）。未配置工作区时自动降级为纯前端分析 |

**安全机制**：含 `删除/支付/转账/refund` 等关键词的点击会**弹出确认对话框**，由你决定是否允许；Agent 最多执行 15 步防止失控。

## ⚠️ 已知限制 / 后续

- Shadow DOM 元素已支持操作（`idMap` 穿透）；**同源 iframe** 内元素已支持（元素带 frame 路径、坐标叠加偏移），跨域 iframe 受浏览器同源策略限制不支持。
- 提示注入（prompt injection）是 AI 浏览器的固有风险，敏感页面建议使用本地模型（Ollama）。
- 跨平台渲染差异：Windows 用 WebView2，macOS/Linux 用系统 WebKit。

## 📁 目录结构

```
src/                 Vue 前端
  components/        TabBar / AddressBar / AiSidebar / AgentPanel / WebViewArea
  views/             SettingsView / LibraryView
  stores/            tabs / settings (Pinia)
  lib/tauri.ts       所有 Tauri 命令封装
src-tauri/           Rust 后端
  src/webview_manager.rs
  src/injection/agent_bridge.js
  src/llm/           provider / openai / anthropic / tools
  src/agent/         react_loop
  src/storage/       config / history / bookmarks
```
