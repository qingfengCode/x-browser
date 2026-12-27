# x-browser · AI 浏览器

基于 Tauri 2 + Vue 3 的 **AI 浏览器**：多标签页浏览 + 侧边栏 AI 助手 + 自然语言驱动的 AI 自动化。

> **一句话价值**：不是浏览器加了个 AI 聊天窗，而是浏览器本身成了 AI 的「眼睛和手」——用自然语言描述任务（"搜索今天的科技新闻并打开第一条"），AI 自己导航、点击、填表、滚动、抓取、验证。全程动作可视化、危险操作人工确认、随时可停止。

## ✨ 核心亮点

| | 能力 |
|---|---|
| 🖥 | **真·多标签页浏览器**：单窗口多 Webview 架构，可加载任意网站（包括 `X-Frame-Options: DENY` 的 Google/GitHub），不依赖 iframe |
| 💬 | **AI 侧边栏助手**：读取当前页正文，总结 / 问答 / 翻译，流式逐字输出；支持粘贴图片多模态分析 |
| 🤖 | **AI 自动化 Agent**：自然语言描述任务，AI 自主点击 / 填表 / 滚动 / 跳转 / 提取；支付 / 删除 / 转账等危险动作**弹窗人工确认** |
| 🧪 | **AI 测试**：自然语言写用例 → Agent 驱动页面执行 → 逐条断言（PASS/FAIL）→ 截图取证 → 测试报告 |
| 🛡 | **AI 安全扫描**：只读检测 CSRF / 敏感信息泄露 / 混合内容等，按高/中/低分级报告 + 证据截图 |
| 🕷 | **AI 爬虫**：智能模式（AI 推断选择器并翻页）或精确模式（CSS 选择器 + 字段映射，批量并发），导出 CSV / JSON |
| 📊 | **AI 数据分析**：自动抽取页面表格 → LLM 清洗分析 → 关键统计、趋势、洞察 |
| 🔌 | **内置 MCP Server**：52 个工具，Claude Desktop / Cursor 等外部 AI 可经标准协议直接控制浏览器；支持暴露技能、审计日志与本地文件上传/下载 |
| 📜 | **脚本工作区**：免安装 Node，直接在浏览器内置 JS 引擎中写脚本控制浏览器（`xbr` API） |
| ✨ | **技能沉淀**：把有价值的会话一键总结为可复用技能，随时加载执行 |

## 🧩 浏览体验

- 标签页：固定 / 右键菜单（复制标签页、在外部浏览器打开）、空白处双击新建、滚轮横向滚动、Ctrl+T 新建 / Ctrl+W 关闭 / Ctrl+Tab 切换 / Ctrl+1-9 跳转、Ctrl+Shift+T 恢复关闭的标签页
- 快捷键在页面获得焦点时同样生效（Ctrl+T / W / L / Tab / D / H / J、Alt+←/→、Alt+D）：页面是独立窗口，由注入桥上报给 chrome 统一处理
- 全屏：F11 或页面自己的全屏按钮（视频）时收起标签栏和工具栏、页面铺满窗口；Esc / F11 / 标题栏「退出全屏」退出
- 页内搜索（Ctrl+F，工具栏内的查找栏高亮跳转）、Ctrl+D 收藏、Ctrl+H 历史、F5 刷新、Alt+←/→ 前进后退
- 页面缩放：Ctrl+滚轮 / 触控板捏合 / Ctrl+加号/减号/0（25%–500%，每标签独立，内嵌框架里也可缩放）；F12 开发者工具
- 会话恢复：启动时重新打开上次开着的标签页（顺序、当前标签页、固定、移动版模式照旧），崩溃后同样能恢复；设置 → 启动可关闭
- 地址栏：按浏览历史内联联想，输入时下拉列出历史 / 书签里的匹配项（按地址或标题，↑↓ 选择）；鼠标停在链接上时预览链接要去的地方；未聚焦时显示站点名加粗的地址，https 带锁、http 标注"不安全"；Esc 还原
- 网站图标：标签页、书签栏、历史和书签列表显示网站的真实图标
- 下载：保存到系统「下载」文件夹（设置 → 下载可改为每次先询问保存位置），工具栏实时进度，Ctrl+J 打开下载管理（暂停 / 继续、取消、打开文件或所在文件夹）
- 网页里可以像在普通浏览器里一样拖入文件上传（把文件从资源管理器拖到网页的上传区）
- 智能地址栏：自动识别网址 / 搜索词，搜索引擎可配置
- 历史记录 / 书签本地持久化，可搜索；常驻书签栏，右键可编辑书签的名称和网址
- 代理支持：跟随系统 / 直连 / 手动（HTTP / SOCKS5）
- 深色无边框标题栏，内置自动更新（签名校验更新包，更新清单托管于静态对象存储，端点见 `src-tauri/tauri.conf.json`）

## 🔌 MCP Server（外部 AI 控制浏览器）

内置 **Streamable HTTP MCP Server**（MCP 2025+ 规范），把浏览器控制能力暴露给外部 AI 工具。默认关闭，在「设置 → 远程控制」启用后自动生成 Token 与客户端配置，一键复制即可接入 Claude Desktop / Cursor（仅本机监听，支持局域网）。

工具按能力分组（共 52 个）：

| 分组 | 工具 |
|---|---|
| 导航 | `navigate` `go_back` `go_forward` `new_tab` `switch_tab` `close_tab` `list_tabs` `set_zoom` `resize_viewport` |
| 交互 | `click_element` `fill_element` `type_text` `key_press` `press_key` `select_option` `hover_element` `double_click` `focus_element` `scroll` `dismiss_overlay` |
| 提取 | `get_page_state` `extract_text` `extract_table` `extract_links` `extract_all` `extract_structured` `find_in_page` `locate_element` `search_page` `get_request_detail` |
| 等待 | `wait` `wait_for_load` `wait_for_selector` `wait_for_text` `wait_for_network_idle` |
| 观察 | `screenshot`(base64 多模态) `get_console_messages` `get_network_requests` `get_aria_snapshot` `check_accessibility` `get_dialogs` `set_dialog_response` `set_automation` |
| 文件（仅本地模式） | `upload_file` `download` `list_downloads` |
| 技能 | `load_skill`（读取已暴露的用户技能） |
| 高级 | `evaluate`（任意 JS）`run_agent_task`（委托内置 Agent，含危险确认）`find_element` `zoom_region` |

每次工具调用都会写入**审计日志**（工具名、脱敏后的参数、成功/失败、耗时、客户端），默认在内存中保留最近 100 条；在「设置 → 审计日志」可开启持久化到本地文件，并查看或清空。文件上传/下载工具仅在 MCP 本地模式（监听回环地址）下可用，上传始终需要在浏览器中人工确认。在「设置 → 远程控制 → 暴露的技能」可多选 AI 助手的技能库条目：选中的技能会作为 **MCP Prompts**（`prompts/list` / `prompts/get`）暴露，并可通过 `load_skill` 工具读取。

Claude Desktop 配置示例（`claude_desktop_config.json`，Token 由浏览器自动生成）：

```json
{
  "mcpServers": {
    "x-browser": {
      "url": "http://127.0.0.1:16699/mcp",
      "headers": { "Authorization": "Bearer <自动生成的 Token>" }
    }
  }
}
```

**配套技能（可选，推荐）**：[`skills/x-browser-mcp/`](skills/x-browser-mcp/) 是给外部 AI 客户端加载的操作手册——核心循环（状态 → 元素 id → 操作 → 重新取状态）、验证闭环、提取工具选择、确认门控/凭据/自动化采集的注意事项。52 个工具光靠各自的描述，客户端 agent 容易选错工具或跳过验证；把该目录复制进客户端的技能目录（如 Claude 的 `~/.claude/skills/`）即可提升操控质量。服务端 `initialize` 的 `instructions` 字段已有简短引导，此技能是其完整版。

## 📜 脚本工作区

侧边栏「脚本」设置工作区目录后，即可编写 JS 脚本直接控制浏览器（运行在内置 JS 引擎，无需安装 Node）。注入的 `xbr` 对象提供导航、页面状态、点击 / 填充 / 滚动、结构化提取、等待原语、标签页管理、截图、文件读写等能力：

```js
await xbr.navigate("https://news.ycombinator.com");
await xbr.waitForLoad(15000);
const state = await xbr.getState();
console.log("标题:", state.title);
await xbr.writeFile("screenshot.txt", "data:image/png;base64," + (await xbr.screenshot()).image);
```

每次运行自动存档为历史会话，可恢复脚本与输出；也可用 `xbr.agentTask(task)` 直接委托内置 Agent 完成复杂任务。

## 🏗️ 架构

```
┌─ Rust 后端 (src-tauri) ──────────────────────────────┐
│ webview_manager  单窗口多 Webview 标签页管理          │
│ injection        注入到每个网页的 agent bridge (JS)   │
│ llm              统一 LLM 层 (OpenAI/Anthropic 兼容)  │
│ agent            ReAct 循环 + 危险动作确认控制器       │
│ mcp              MCP Server (Streamable HTTP)         │
│ storage          配置/历史/书签 (tauri-plugin-store)  │
└──────────────────────────────────────────────────────┘
          ▲ eval_with_callback (跨域 JS 注入，回传页面状态/动作结果)
┌─ Vue 前端 (src) ────────────────────────────────────┐
│ TabBar / AddressBar  浏览器 chrome (镂空内容区)      │
│ AiSidebar            问答 + 自动任务 + 场景入口       │
│ AgentPanel           Agent 执行过程可视化            │
└──────────────────────────────────────────────────────┘
```

**关键技术点**：

- 标签页 = 挂到主窗口的独立 Webview，非活动标签移出屏幕实现隐藏。
- 跨域网页控制用 Tauri 原生 `Webview::eval_with_callback()`（宿主层特权调用，不受同源策略限制），**不依赖 Playwright/CDP**，天然跨平台。
- 注入的 `agent_bridge.js` 给可交互元素打编号、生成语义树、执行点击 / 输入 / 滚动 / 提取，是 Agent 自动化与 MCP 的基础。

## 🚀 快速开始

前置要求：Node.js `^22.22.2 || ^24.15.0 || >=26.0.0`（与 `package.json` 的 `engines` 一致；当前 Vite/Vitest/jsdom 不再支持 Node 18/20）、Rust stable、WebView2 / WKWebView / WebKitGTK（系统通常已预装）。

```bash
npm install
npm run tauri dev     # 开发运行
npm run tauri build   # 构建
```

### 发布更新（自动更新）

1. 构建时用私钥签名安装包（私钥在 `src-tauri/updater.key`，**丢失后无法再发布更新**）：
   ```bash
   export TAURI_SIGNING_PRIVATE_KEY_PATH=src-tauri/updater.key
   npm run tauri build
   ```
2. 在 GitHub Releases 创建 Release（tag = 版本号），上传 `nsis/*-setup.exe` 与 `x86_64-pc-windows-msvc.json` 更新清单。
3. 应用内「关于 → 检查更新」即可发现并安装新版本。

## ⚙️ 配置 AI 模型

首次使用：设置 → 添加配置 → 填入 Base URL / API Key / 模型名（API Key 仅保存在本地）。支持一键「测试连接」验证配置是否有效。

| 服务 | 格式 | Base URL | 模型示例 |
|---|---|---|---|
| 智谱 GLM | openai | `https://open.bigmodel.cn/api/paas/v4` | `glm-4-plus` |
| OpenAI | openai | `https://api.openai.com/v1` | `gpt-4o` |
| Ollama(本地) | openai | `http://localhost:11434/v1` | `qwen2.5:7b` |
| Claude | anthropic | `https://api.anthropic.com/v1` | `claude-3-5-sonnet-20241022` |

> 视觉模型（`gpt-4o` / `glm-4v`）在设置中开启「多模态」后，AI 可看截图、读图表、做视觉回归；文本模型（deepseek 等）保持关闭。

## 🤖 使用 Agent 自动任务

侧边栏「自动任务」输入自然语言任务即可，Agent 面板实时显示每一步的思考与动作。可选的**操作方法**：

| 模式 | 说明 |
|---|---|
| 自动 | 按任务关键词自动挑选模式 |
| 截图 | 视觉模式：每轮给模型页面截图 + 编号元素清单，按元素 id 操作 |
| 代码 | 用 `evaluate` 写 JS 驱动页面 |
| curl | 直接发 HTTP 请求（绕 CORS、带当前页面 Cookie） |
| 仿人 | 真实鼠标 / 键盘操作，光标可见移动 |
| MCP | 接入外部 MCP 服务器，工具合并进 Agent |
| 增强 | 前后端代码联合分析：读取页面源码 + 工作区代码，对照理解页面 ↔ 接口关系 |

**安全机制**：含支付 / 删除 / 转账等关键词的点击或导航会**弹窗人工确认**（显示命中原因）；Agent 默认最多执行 15 步防止失控；任务可随时「⏹ 停止」。

## ⚖️ 与 Playwright 的对比

x-browser 不依赖 Playwright/CDP，定位也不同：**Playwright 让开发者精确控制浏览器，x-browser 让 AI 替任何人操作浏览器，而人只负责监督。**

| | Playwright | x-browser |
|---|---|---|
| 使用方式 | 写代码：手写选择器 / 等待 / 断言 | 自然语言描述任务，Agent 自主执行 |
| 前置条件 | 安装 Node/Python + 下载浏览器二进制（几十至几百 MB） | 系统自带 Webview，零额外下载 |
| 页面控制 | CDP 驱动捆绑的浏览器 | Tauri 原生 `eval_with_callback()` 跨域注入，不受同源策略限制 |
| 浏览器会话 | 每次启动隔离的临时上下文 | 用户日常浏览器：登录态 / Cookie / 书签 / 代理现成可用 |
| 页面结构 | 需事先已知，选择器失效即失败 | 事先未知也能跑：AI 推断选择器（截图编号元素 / 语义树） |
| 过程可见性 | 黑盒运行，trace 事后回放 | Agent 面板实时展示每步思考与动作 |
| 人工干预 | 无内置机制 | 危险动作弹窗确认、默认 15 步上限、随时「⏹ 停止」 |
| 场景能力 | 通用自动化库，功能自己写 | AI 测试 / 安全扫描 / 爬虫 / 数据分析开箱即用 |
| 外部 AI 接入 | — | 内置 MCP Server（52 个工具），Claude Desktop / Cursor 可直接控制 |
| 多模态 / 多模式 | — | 截图视觉 / 仿人操作 / curl（绕 CORS 带 Cookie）/ 增强分析 |

**Playwright 仍然更强的场景**：大规模确定性回归测试、CI 集成、Chromium/Firefox/WebKit 三浏览器矩阵、网络拦截 mock、并行 worker、headless 性能。x-browser 不试图替代它——目标是**探索式、一次性、用户驱动的自动化**（"帮我查今天的科技新闻并总结"），这类任务用 Playwright 写脚本的成本远高于收益。

## ⚠️ 已知限制

- 跨域 iframe 受浏览器同源策略限制无法操作（同源 iframe 已支持）。
- 提示注入（prompt injection）是 AI 浏览器的固有风险，敏感页面建议使用本地模型（Ollama）。
- 脚本运行在浏览器界面上下文，可读写工作区文件——只运行你信任的脚本。

## 📄 更新记录

历史更新记录见 [CHANGELOG.md](./CHANGELOG.md)。
