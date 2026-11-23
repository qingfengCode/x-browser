# x-browser AI Agent 浏览器能力增强路线图（goto.md）

> 目标：超越 Playwright 的 **AI agent 浏览器操作能力**。Playwright 为测试脚本服务（假设人已知道选择器），我们为不确定的智能体服务（模型自己看页面、自己纠错、自己扛反爬）。三大支柱：**感知优先、操作即事务、失败自愈**。
>
> 架构基线：无 CDP，三通路 —— ① 注入桥 `window.__xbr`（`src-tauri/src/injection/agent_bridge.js`）；② Tauri webview / Win32 API（`webview_manager.rs`）；③ OS 级真实输入 SendInput（`agent/input.rs`）。这是差异化优势（真实指纹 + isTrusted 输入），本路线图保持该架构。

---

## 阶段 1：感知 + 自愈（✅ 已实施，函数级设计）

### 1.1 结构化 diff（元素级变化感知）
- 位置：`agent_bridge.js` change tracker（现 js:671-757，v8 仅计数）。
- MutationObserver 回调升级：新增 actionable 元素 → 预分配 xbId 并记 `{id,tag,role,name,text}`；移除 → 记最后已知 id + 签名摘要；文本/属性变化 → 记 `{id, field, from, to}`。
- `takeChanges()` 返回 `{ counts, added[≤20], removed[≤20], changed[≤20] }`，随 `getState().changes` 输出。
- 价值：agent 每次操作后拿到"页面发生了什么"的结构化增量，无需整页重理解。Playwright 无此能力。

### 1.2 find_element 自动滚动扫描
- 新增 `__xbr.findElement(query, by∈text/role/selector, timeoutMs≈10000)`：循环 { index() → locate → 命中返回元素信息（含 id/坐标/是否需滚动到位）；未命中 scrollBy(一屏) 直至页底；到底回顶再扫一轮 }。命中后自动 scrollIntoView 并刷新索引。
- 新工具 `find_element(query, by)`（tools.rs `t()` + react_loop.rs match arm，经 `eval_promise_poll` 执行）。
- 价值：模型像人一样"找"，替代现在"看不见就放弃"。

### 1.3 dismiss_overlay（障碍自动清除）
- 新增 `__xbr.dismissOverlay()`：检测高 z-index、fixed/absolute 且覆盖视口大比例的容器；匹配关闭模式（`[aria-label*=close/i]`、文本 /(accept|agree|同意|接受|got it|知道了|关闭|×|✕|dismiss|继续浏览)/i）；复用合成 click 依次尝试；返回 `{dismissed, matched}`。
- 新工具 `dismiss_overlay`。
- 价值：cookie 弹窗 / newsletter modal 不再浪费 agent 步骤。

### 1.4 hover / double_click 效果探测升级
- `hover_with_probe`（webview_manager.rs，仿 `click_with_probe` :1911）：合成 hover → 300-1500ms 探测（新 actionable 元素 / aria-expanded 变化）→ 无效果且活动 tab 则 OS 级 `mouse_move_to` 再探测。解决 CSS `:hover` 不触发问题。
- `double_click`：JS 派发 dblclick 序列 + 两次 `el.click()`（间隔 40ms）保默认导航；无效果走真实输入双击。
- react_loop.rs 对应 arm 改调新函数，复用 `with_probe` / `fmt_action`。

### 1.5 区域化快照 + 表单语义
- `getState()` 增加顶层 `regions` 骨架：landmark（header/nav/main/aside/footer/[role=banner|navigation|main|contentinfo|search|form]）+ 大块容器启发式，输出 `{regionId, role, label, rect, elementCount}`（≤12），元素附 `region` 字段；`MAX_ELEMENTS` 80→120 按区域配额。
- 新增 `__xbr.zoomRegion(regionId)`：返回区域内全部 actionable 元素（绕过全局上限）+ 文本摘要；新工具 `zoom_region(region_id)`。模型行为模式：先扫版式 → 聚焦分区。
- 表单语义：`collectActionable` 解析 `<label for>` / `aria-labelledby` / `placeholder`，get_state 元素新增 `label` 字段。

### 1.6 工具目录更新
- all_tools() 新增 `find_element` / `dismiss_overlay` / `zoom_region`；更新 get_state / hover / double_click 描述；scenes.rs 各场景默认子集同步加入。

---

## 阶段 2：Agent 特权能力（✅ 已实施，见下方各节）

### 2.1 拟人化输入引擎（input.rs 升级）
- 键入节奏：间隔对数正态分布（μ≈80ms，σ≈35ms），偶发 typo+退格修正（概率 ~0.8%）。
- 鼠标轨迹：贝塞尔曲线（3-4 控制点）+ 速度曲线（ease-in-out）+ 微抖动（±1-2px），替代现直线插值（input.rs:219）。
- 滚动：加速度曲线 + 随机步长。
- 工具级开关 `humanize(level=off/fast/balanced/paranoid)`，配置存 settings。
- 价值：SendInput 已就绪，补的是"人性参数"；反反爬护城河。

### 2.2 障碍/风控检测
- `detect_obstacle()`：特征匹配 Cloudflare challenge / Turnstile、reCAPTCHA / hCaptcha / 极验（iframe src 域名特征 + 容器特征），返回 `{type, needsHuman, hint}`。
- 融入 get_state 顶层 `obstacles` 字段：agent 看到"这是验证码，需人类介入"而不是瞎点。

### 2.3 do_intent 复合原语
- `search(query)`：定位搜索框（role=searchbox / input[type=search] / name~search 启发）→ fill → Enter → wait network idle。
- `login(credential_id)`：复用站点知识库流程；无流程时探索式登录。
- `download(link_id)`：点击 → wait_for_download → 汇报路径。
- 每个原语内部复用阶段 1 的自愈管线。

### 2.4 凭据安全 fill_secret（已选：系统凭据管理器）
- crate `keyring`（Windows Credential Manager 后端），service=`x-browser`，user=`<host>:<login_name>`。
- Tauri 命令：`save_credential / delete_credential / list_credentials`（只返回名字，永不回传明文）；前端设置页管理。
- 工具 `fill_secret(element_id, credential_name)`：Rust 侧取明文 → base64 → `__xbr.fill`（value 在注入层即用即焚，不进 LLM 上下文，工具结果只显示 `***`）。

---

## 阶段 3：硬能力 + 记忆闭环（✅ 已实施，方案要点保留）

### 3.1 网络捕获增强
- fetch/XHR 包装（agent_bridge.js:1843 处）记录 request body 与响应体（Content-Type 文本类，截断 32k），环形缓冲。
- 新工具 `get_request_detail(request_id)` 返回 method/url/status/req body/resp body(截断)/耗时。

### 3.2 Cookie / Storage API（WebView2 原生）
- `ICoreWebView2CookieManager`：新增 `get_cookies(url)` / `set_cookie(...)`（可读 HttpOnly，强于 JS）。
- `clear_storage(scope∈cookies/localStorage/all)`、`export_storage_state()`（Playwright storage_state 对等物）。

### 3.3 下载管理
- 订阅 WebView2 `DownloadStarting` 事件：拦截默认行为 → 存到工作区 downloads/ → 记录元数据。
- 新工具 `wait_for_download(timeout)` / `list_downloads`。

### 3.4 站点知识库 site_knowledge（跨任务记忆）
- 照 `storage/templates.rs` 模式新建 `storage/site_knowledge.rs`：`SiteKnowledge { id, host, loginUrl, selectors: HashMap, flows: Vec<FlowStep>, notes: Vec<String>, updatedAt }`，KEY="site_knowledge"，CAP=200，WRITE_LOCK 串行。
- 写入时机：agent 任务成功后，由 Rust 侧从动作轨迹提炼（登录按钮 id 签名、cookie 弹窗关闭方式、列表是否虚拟滚动）。
- 读取时机：任务开始按 host 匹配，注入 system prompt 前言（"该站点已知：…"）。

### 3.5 流程固化（learned procedures）
- 成功轨迹 → 参数化流程（动作序列中把具体值抽象为参数）→ 存 site_knowledge.flows / templates。
- 下次 `do_intent` 优先确定性回放（复用 ScriptPanel 基础设施），失败再回退探索。**agent 探索一次，永久受益** —— 对 Playwright codegen 的降维打击。

---

## 冒烟验收清单（阶段 1）

> **实施状态**：阶段 1/2/3/3.5 已全部落地（含前端「记忆」设置页与 MCP 服务端工具暴露：find_element / dismiss_overlay / zoom_region / get_request_detail / search_page，hover/double_click MCP 工具同步升级为效果探测版）。完整 `cargo build` 链接通过。
1. `get_state`：长页面看到 regions 骨架、元素带 region/label、changes 为结构化对象。
2. `find_element("提交订单", "text")`：在需滚动 3 屏的页面命中并返回 id。
3. `dismiss_overlay`：任一有 cookie 弹窗的站点一键清除。
4. `hover`：hover 导航菜单能触发下拉（合成无效果时自动真实移动）。
5. `zoom_region`：对超大列表区域返回 >80 个元素。
6. 回归：click / fill / wait_for_* 行为不变。

## 风险与原则
- 所有 JS 改动集中在 agent_bridge.js 单 IIFE 内，版本号 `__xbr.version` 递增，保持幂等守卫。
- 工具只增不改语义，react_loop 分发向后兼容。
- 不引入 CDP；跨平台真实输入留待后续抽象 InputBackend trait。
