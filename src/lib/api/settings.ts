// Typed wrappers: settings, providers, and the local MCP server.

import { invoke } from "@tauri-apps/api/core";

/** Wire protocol — the OpenAI chat protocol is the only one this build
 *  speaks; the field remains for config compatibility. */
export type ApiFormat = "openai";

export interface ProviderConfig {
  name: string;
  format: ApiFormat;
  baseUrl: string;
  apiKey: string;
  model: string;
  /** 智能体工具调用轮数上限（自动/自主模式步数上限同样被覆盖）。0 = 内置默认 (500)。 */
  maxRounds?: number;
  /** 每次请求最大输出 tokens。0 = 内置默认 (32000)；模型服务拒绝该值时自动改用 8192 重试。 */
  maxOutputTokens?: number;
  /** 上下文窗口长度 (tokens)，请求历史接近窗口时自动总结并丢弃最旧消息。0 = 内置默认 (500000)。 */
  contextLength?: number;
  /** 模型请求超时时间（秒）。普通请求为总超时，流式请求为读取间隔超时。0 = 内置默认 (300s)。 */
  requestTimeout?: number;
  /** 是否支持图片输入（多模态）。false 时智能体的「截图 / 仿人」操作方法不可用。
   *  旧配置缺省此字段 = 视为 true（保持既有截图流程可用）。 */
  multimodal?: boolean;
  /** 思考模式："on" 强制开启 / "off" 强制关闭 / "auto"（默认）不发送参数，
   *  由服务端按模型默认行为处理。旧配置缺省此字段 = "auto"。 */
  thinking?: "on" | "off" | "auto";
}

/** An external MCP server (web search, fetch, …) whose tools the agent's MCP
 *  mode merges into its tool set. Key is a stable id (usually the name). */
export interface McpServerConfig {
  name: string;
  url: string;
  apiKey: string;
}

/** Execution mode (执行模式) — how state-changing tool calls confirm before
 *  running. Selectable per agent run and for the MCP server. */
export type ExecutionMode = "auto" | "manual" | "whitelist";

/** A saved skill snapshot exposed to external MCP clients. */
export interface McpExposedSkill {
  id: string;
  name: string;
  description: string;
  content: string;
}

/** Settings for the local MCP server (this browser acting as an MCP server
 *  for external AI clients). Off by default. */
export interface McpServerSettings {
  enabled: boolean;
  /** IP address to bind to (127.0.0.1 = localhost only). */
  host: string;
  port: number;
  apiKey: string;
  /** Which tools the server exposes (empty = all, the pre-upgrade default). */
  exposedTools: string[];
  /** Saved skills exposed over MCP (prompts + load_skill tool). */
  exposedSkills?: McpExposedSkill[];
  /** Execution mode for mutating MCP tool calls (defaults to "auto"). */
  execMode?: ExecutionMode;
  /** Tools that run without confirmation under whitelist mode. */
  autoApproveTools?: string[];
  /** Persist the MCP audit log to a local JSONL file across restarts. */
  auditLogPersist?: boolean;
  /** Number of audit entries kept in memory (default 100, 1-5000). */
  auditLogMaxEntries?: number;
}

/** One audited MCP tool call (newest first from getMcpAuditLog). */
export interface McpAuditEntry {
  id: number;
  /** Unix time in milliseconds. */
  time: number;
  tool: string;
  arguments: string;
  ok: boolean;
  error: string | null;
  durationMs: number;
  client: string | null;
}

/** Current runtime status of the local MCP server. */
export interface McpServerStatus {
  enabled: boolean;
  host: string;
  port: number;
  running: boolean;
  url: string;
  /** Whether an auto-generated bearer token exists. */
  hasToken: boolean;
  /** The bearer token itself (plaintext, for copying into client configs). */
  token: string;
  /** Ready-to-paste client config JSON (URL + Authorization header). */
  configJson: string | null;
  error: string | null;
  /** Tools actually exposed under the current exposedTools config. */
  tools: string[];
  /** The full tool catalog (for the exposure checklist). */
  allTools: string[];
  /** True when bound to loopback (local mode — file transfer tools enabled). */
  localMode: boolean;
}

/** Proxy mode for browser tabs (WebView2). */
export type ProxyMode = "system" | "off" | "manual";

/** Proxy configuration for browser tabs. Only applies to newly created tabs. */
export interface ProxySettings {
  mode: ProxyMode;
  /** Proxy scheme: "http" or "socks5". */
  scheme: string;
  host: string;
  port: number;
}

/** Agent execution-mode defaults — the backend's `AgentExecSettings` (kept in
 *  `Settings.agent_exec`; camelCase on the wire like every other settings
 *  field). `mode` is the default confirmation policy of a run (the picker in
 *  each panel overrides it); `autoApprove` lists the tools that run without
 *  confirmation under whitelist mode (agent tool names: click, fill, …). */
export interface AgentExecSettings {
  mode: ExecutionMode;
  autoApprove: string[];
}

/** Settings wire shape — identical in both directions: what get_settings
 *  returns (API keys scrubbed to the "••••••" sentinel) and what save_settings
 *  accepts (sentinel keys preserved server-side). */
export interface Settings {
  active: string | null;
  providers: Record<string, ProviderConfig>;
  searchEngineUrl?: string;
  mcpServers?: Record<string, McpServerConfig>;
  mcpServer?: McpServerSettings;
  proxy?: ProxySettings;
  /** Agent execution-mode defaults (default mode + whitelist). */
  agentExec?: AgentExecSettings;
}

export const getSettings = () => invoke<Settings>("get_settings");
export const saveSettings = (settings: Settings) =>
  invoke<void>("save_settings", { settings });
/** Switch the active provider without sending any other settings section —
 *  a full save here used to roll back stale MCP/remote settings from another
 *  window. */
export const setActiveProvider = (id: string) =>
  invoke<void>("set_active_provider", { id });
/** `id` is the provider's settings-map key — the backend uses it to resolve a
 *  scrubbed "••••••" api key back to the stored one before testing. */
export const testProvider = (provider: ProviderConfig, id?: string) =>
  invoke<string>("test_provider", { provider, id });

// --- MCP servers (agent MCP mode) -------------------------------------------

export interface TestMcpResult {
  ok: boolean;
  tools: string[];
  error?: string | null;
}

/** Test-connect to an MCP server (unsaved form values). Returns the tool list
 *  it exposes on success, or a readable error. `id` is the server's
 *  settings-map key — the backend resolves a scrubbed "••••••" api key back to
 *  the stored one before testing (same as testProvider). */
export const testMcpServer = (name: string, url: string, apiKey: string, id?: string) =>
  invoke<TestMcpResult>("test_mcp_server", {
    params: { name, url, apiKey, id },
  });

// --- Local MCP server (this browser as an MCP server) -----------------------

/** Read-only status of the local MCP server (for the settings UI). */
export const getMcpServerStatus = () =>
  invoke<McpServerStatus>("get_mcp_server_status");

/** Persist local MCP server settings and apply them immediately (start/stop/
 *  restart on the configured host:port). `regenerateToken` forces a fresh
 *  auto-generated token. Returns the resulting status. */
export const applyMcpServer = (
  settings: McpServerSettings,
  regenerateToken = false,
) =>
  invoke<McpServerStatus>("apply_mcp_server", {
    settings,
    regenerateToken,
  });

/** Recent MCP audit entries, newest first. */
export const getMcpAuditLog = () =>
  invoke<McpAuditEntry[]>("get_mcp_audit_log");

/** Clear the MCP audit log (memory + persisted file). */
export const clearMcpAuditLog = () => invoke<void>("clear_mcp_audit_log");

// --- Script workspace (script panel) ----------------------------------------

