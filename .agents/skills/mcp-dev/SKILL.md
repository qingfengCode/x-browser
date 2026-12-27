---
name: mcp-dev
description: 在 x-browser 仓库中开发 MCP 相关功能时使用。涵盖新增/修改 MCP 工具的完整流程、MCP Server 与 Client 的接线、执行模式门控、exposed_tools 过滤、协议兼容硬约束，以及注册表快照测试与路由漂移测试的同步。只要任务涉及 src-tauri/src/mcp/、agent/tools/registry.rs 中的 mcp 映射、agent/mcp_client.rs、storage/config.rs 的 McpServerSettings/McpServerConfig 或 tests/wire_contract.rs 就应触发——即使用户没有明说 "MCP"（例如只说"加一个浏览器工具""让外部 AI 调用 xx"）。Use for any change to MCP tooling in this repo, including adding browser tools that external AI clients can call.
---

# x-browser MCP 开发指引

本仓库的 MCP 面横跨 6+ 个文件且有多个测试锁定不变量。改之前先读完本文，能避免最常见的失败模式：改了一处、漏了另外三处的联动，测试在 CI 才炸。

## 先分清两条独立链路

1. **MCP Server**（`src-tauri/src/mcp/`）— 把浏览器控制能力暴露给外部 AI 客户端（Claude Desktop / Cursor）。Streamable HTTP + Bearer Token，默认关闭。
2. **MCP Client**（`src-tauri/src/agent/mcp_client.rs`）— 反方向：内置 Agent 作为客户端连接用户配置的外部 MCP 服务器（网页搜索等），工具以复合 wire 名合并进 Agent 工具集。

用户说"接入 MCP"时要先确认指哪条链路。

## 单一事实源：工具注册表

`src-tauri/src/agent/tools/registry.rs` 的 `ToolSpec` 是一切工具属性的出处，`mcp: Option<&'static str>` 字段把 Agent 工具名映射到 MCP 工具名。外部 MCP 工具面由 `mcp::server::tool_names()` 派生：所有非 None 的 `mcp` 映射（按 catalog 顺序）+ `MCP_ONLY_TOOLS`（`run_agent_task`、`set_automation`、`set_dialog_response`、`find_in_page`、`load_skill` 这五个无 Agent 对应物的工具）。

**不要**手写任何独立的 MCP 工具名数组——历史上同一工具曾在六处手工维护，typo 会导致工具静默丢失。新增映射后 `tool_names()`、UI 工具列表、漂移测试自动更新。

## 新增一个 MCP 工具（检查清单）

以"给 Agent 加一个也能被外部 AI 调用的新工具"为例，按序：

1. `agent/tools/registry.rs`：追加一个 `ToolSpec`（顺序 = 模型可见顺序），填 `group`（实现所在模块）、`confirm`（确认策略）、`mcp: Some("工具名")`。
2. 在对应 group 模块（`agent/tools/` 下）实现 Agent 侧逻辑。
3. `mcp/params.rs`：新建**强类型**参数结构体（见下文布尔子模式约束）。
4. `mcp/tools.rs`：在 `#[tool_router] impl BrowserMcp` 内加 `#[tool(description = "...")]` 异步方法，签名模式：

   ```rust
   #[tool(description = "...")]
   async fn my_tool(
       &self,
       Parameters(MyParams { foo, tab_id }): Parameters<MyParams>,
   ) -> Result<CallToolResult, ErrorData> {
       if let Err(r) = self.exec_gate("my_tool", "中文动作描述").await {
           return Ok(r);   // Err 携带"已拦截"的结果，直接透传
       }
       ...
   }
   ```

5. 尽量复用 Tauri command 的内部逻辑而非另写一份（如 `navigate` 委托 `webview_manager::navigate`，保持 tab 元数据同步；`get_page_state` 委托 command 而非复制 bridge JS）。
6. 更新 `registry.rs` 底部的快照测试期望向量（`catalog_snapshot` 等会因 catalog 变化而失败，这是刻意的）。
7. 跑测试（见文末）。

只加 MCP-only 工具（无 Agent 对应物）时：把名字追加进 `MCP_ONLY_TOOLS`，其余同上（跳过 1–2）。

## 硬性不变量（测试会拦，别绕过）

- **路由漂移**：`tool_router_registers_all_tools` 要求已注册的 `#[tool]` 方法集合与 `tool_names()` 完全一致。失败原因几乎总是：加了 `mcp` 映射但没写 `#[tool]` 方法，或反之。
- **执行模式门控**：`exec_gate` 只对"会变更状态"的工具弹确认。是否 mutating 由注册表 `confirm` 字段派生（`mcp_is_mutating`：ReadOnly → 不拦，Scene/Custom → 拦）。所以**改 `confirm` 策略会自动改变 MCP 门控行为**，这不是副作用而是设计。
- **exposed_tools 过滤**：`exposed_router()` 把未暴露工具同时从 `tools/list` 隐藏并在 `tools/call` 拒绝——空列表 = 全部暴露（向后兼容默认）。
- **协议兼容三件套**（`mcp/tools.rs` 测试锁定）：
  - `initialize` 必须声明 `capabilities.tools`，否则严格客户端不会调 `tools/list`；
  - `ProtocolVersion::V_2026_07_28` 的 `tools/list` 结果必须带 `ttlMs`/`cacheScope`，旧版本不能带（`cache_hints_required_tracks_protocol_version`）；
  - **任何工具的 input schema 不得含布尔子模式**：参数结构体禁止用 `serde_json::Value`（schemars 会编译出裸 `true` schema，Claude Code / Anthropic API 会拒绝整个工具列表）。用强类型如 `ElementId`/`FieldSpec`。
- **设置契约**：`McpServerSettings`（`host`/`port`/`enabled`/`apiKey`/`exposedTools`/`execMode`/`autoApproveTools`/`exposedSkills`/`auditLogPersist`/`auditLogMaxEntries`）的字段名被 `tests/wire_contract.rs` 锁定——改字段名是破坏性变更，需同步契约测试。`api_key` 走 `KEY_SENTINEL` 脱敏回填，别明文回显。

## MCP 客户端侧要点

- 外部工具 wire 名格式为 `mcp_<serverSlug>_<hash6(server_id)>_<toolSlug>_<hash6(server,tool)>`（前缀 `MCP_TOOL_PREFIX = "mcp_"`，`serverSlug` ≤16 字符，总长度预算 64 字符，带双哈希避免服务器/工具名清洗或截断后碰撞）。**不要手写解析 wire 名来反推服务器名或工具名**（服务器 id 本身可能含下划线或哈希后缀）：调用时一律通过 `mcp_client` 的 `WireNameBindings` 绑定表解析 `(server_id, tool_name)`。
- 连接懒建立（MCP 模式启动/测试连接时），缓存在 Tauri state 里；用户改配置后在下次使用时重连，不做热重载。
- 外部服务器配置存于 `storage/config.rs` 的 `mcp_servers: BTreeMap<String, McpServerConfig>`。

## 验证

```bash
cd src-tauri
cargo test --lib                    # 注册表快照 + 路由漂移 + 协议测试
cargo test --test wire_contract     # 设置字段契约
cargo check                         # 快速类型反馈
```

测试失败时先对照上面的"硬性不变量"定位是哪条被破坏，通常是漏了联动文件而非逻辑错误。
