// Typed wrappers around the Rust backend commands.
// These are the only place the frontend should touch `invoke`/events, so the
// rest of the app stays decoupled from Tauri specifics.

import { invoke, Channel } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

/** Tab metadata, mirrored from `TabInfo` in webview_manager.rs. */
export interface TabInfo {
  id: string;
  title: string;
  url: string;
  canGoBack: boolean;
  canGoForward: boolean;
  loading: boolean;
  isNewtab: boolean;
  pinned: boolean;
}

/** Logical-pixel rectangle where tab content should render. */
export interface ContentRect {
  x: number;
  y: number;
  width: number;
  height: number;
}

export interface TabCreateResult {
  id: string;
  info: TabInfo;
}

// --- Tab / navigation commands ----------------------------------------------

export const createTab = (url: string | null, active = true) =>
  invoke<TabCreateResult>("create_tab", {
    url: url ?? null,
    active,
  });

export const closeTab = (id: string) => invoke<void>("close_tab", { id });

export const activateTab = (id: string) => invoke<void>("activate_tab", { id });

export const setContentRect = (rect: ContentRect) =>
  invoke<void>("set_content_rect", { rect });

export const navigate = (id: string, input: string) =>
  invoke<void>("navigate", { id, input });

export const reloadTab = (id: string) => invoke<void>("reload_tab", { id });

export const goBack = (id: string) => invoke<void>("go_back", { id });

export const goForward = (id: string) => invoke<void>("go_forward", { id });

export const listTabs = () => invoke<TabInfo[]>("list_tabs");

export const activeTab = () => invoke<string | null>("active_tab");

// --- Backend events ---------------------------------------------------------

/** Subscribe to the full tab list whenever it changes. */
export function onTabsUpdated(cb: (tabs: TabInfo[]) => void): Promise<UnlistenFn> {
  return listen<TabInfo[]>("xbr://tab-updated", (e) => cb(e.payload));
}

/** Subscribe to active-tab changes. */
export function onActiveChanged(cb: (id: string | null) => void): Promise<UnlistenFn> {
  return listen<string | null>("xbr://active-changed", (e) => cb(e.payload));
}

// --- Agent control (Phase 2) ------------------------------------------------

/** Page state the agent reasons over: url, title, body text, indexed elements. */
export interface TabState {
  url: string;
  title: string;
  text: string;
  elements: Array<{
    id: string;
    tag: string;
    role: string;
    name: string;
    text: string;
    type: string;
    href: string;
  }>;
}

export interface ExtractResult {
  url: string;
  title: string;
  text: string;
}

export const getTabState = (id: string) =>
  invoke<TabState>("get_tab_state", { id });

export const clickElement = (id: string, elementId: string | number) =>
  invoke<{ ok: boolean; error?: string }>("click_element", {
    id,
    elementId,
  });

export const fillElement = (id: string, elementId: string | number, value: string) =>
  invoke<{ ok: boolean; error?: string }>("fill_element", {
    id,
    elementId,
    value,
  });

export const scrollTab = (id: string, direction: "up" | "down") =>
  invoke<{ ok: boolean }>("scroll_tab", { id, direction });

export const extractTab = (id: string) =>
  invoke<ExtractResult>("extract_tab", { id });

// --- Find in page -----------------------------------------------------------

export interface FindResult {
  count: number;
  index: number;
}

export const findInPage = (id: string, query: string, forward = true) =>
  invoke<FindResult>("find_in_page", { id, query, forward });

export const findNext = (id: string, forward = true) =>
  invoke<FindResult>("find_next", { id, forward });

export const clearFind = (id: string) => invoke<void>("clear_find", { id });

// --- Settings (Phase 3) -----------------------------------------------------

export type ApiFormat = "openai" | "anthropic";

export interface ProviderConfig {
  name: string;
  format: ApiFormat;
  baseUrl: string;
  apiKey: string;
  model: string;
  /** 智能体工具调用轮数上限（自动/自主模式步数上限同样被覆盖）。0 = 内置默认。 */
  maxRounds?: number;
  /** 每次请求最大输出 tokens。0 = 内置默认 (8192)。 */
  maxOutputTokens?: number;
  /** 上下文窗口长度 (tokens)，超限时自动丢弃最旧历史消息。0 = 不裁剪。 */
  contextLength?: number;
  /** 模型请求超时时间（秒）。普通请求为总超时，流式请求为读取间隔超时。0 = 内置默认 (300s)。 */
  requestTimeout?: number;
  /** 是否支持图片输入（多模态）。false 时智能体的「截图 / 仿人」操作方法不可用。
   *  旧配置缺省此字段 = 视为 true（保持既有截图流程可用）。 */
  multimodal?: boolean;
}

/** An external MCP server (web search, fetch, …) whose tools the agent's MCP
 *  mode merges into its tool set. Key is a stable id (usually the name). */
export interface McpServerConfig {
  name: string;
  url: string;
  apiKey: string;
}

/** Settings for the local MCP server (this browser acting as an MCP server
 *  for external AI clients). Off by default. */
export interface McpServerSettings {
  enabled: boolean;
  /** IP address to bind to (127.0.0.1 = localhost only). */
  host: string;
  port: number;
  apiKey: string;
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
  /** Ready-to-paste client config JSON (URL + Authorization header). */
  configJson: string | null;
  error: string | null;
  tools: string[];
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

export interface Settings {
  active: string | null;
  providers: Record<string, ProviderConfig>;
  searchEngineUrl?: string;
  mcpServers?: Record<string, McpServerConfig>;
  mcpServer?: McpServerSettings;
  proxy?: ProxySettings;
}

export interface SettingsView {
  active: string | null;
  providers: Record<string, ProviderConfig>;
  searchEngineUrl?: string;
  mcpServers?: Record<string, McpServerConfig>;
  mcpServer?: McpServerSettings;
  proxy?: ProxySettings;
}

export const getSettings = () => invoke<SettingsView>("get_settings");
export const saveSettings = (settings: Settings) =>
  invoke<void>("save_settings", { settings });
export const testProvider = (provider: ProviderConfig) =>
  invoke<string>("test_provider", { provider });

// --- MCP servers (agent MCP mode) -------------------------------------------

export interface TestMcpResult {
  ok: boolean;
  tools: string[];
  error?: string | null;
}

/** Test-connect to an MCP server (unsaved form values). Returns the tool list
 *  it exposes on success, or a readable error. */
export const testMcpServer = (name: string, url: string, apiKey: string) =>
  invoke<TestMcpResult>("test_mcp_server", {
    params: { name, url, apiKey },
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

// --- Script workspace (script panel) ----------------------------------------

/** A single entry in the workspace file listing (relative path). */
export interface WorkspaceEntry {
  path: string;
  name: string;
  isDir: boolean;
  size: number;
}

/** Run one backend browser action from a script. `action` is a whitelisted
 *  name (navigate/click/fill/…); params carry its arguments. Resolves to the
 *  action's result JSON. */
export const scriptAction = (action: string, params: Record<string, unknown> = {}) =>
  invoke<unknown>("script_action", { action, params });

/** Current workspace directory, or null when unset. */
export const getWorkspaceDir = () => invoke<string | null>("get_workspace_dir");

/** Set (and persist) the workspace directory. The path must exist. */
export const setWorkspaceDir = (path: string) =>
  invoke<void>("set_workspace_dir", { path });

/** List the workspace recursively (relative paths). */
export const workspaceList = (relDir?: string) =>
  invoke<WorkspaceEntry[]>("workspace_list", { relDir });

/** Read a text file from the workspace. */
export const workspaceRead = (relPath: string) =>
  invoke<string>("workspace_read", { relPath });

/** Write a text file into the workspace (parent dirs auto-created). */
export const workspaceWrite = (relPath: string, content: string) =>
  invoke<void>("workspace_write", { relPath, content });

/** Delete a file or directory from the workspace. */
export const workspaceDelete = (relPath: string) =>
  invoke<void>("workspace_delete", { relPath });

// --- Chat (Phase 4) ---------------------------------------------------------

export interface ContentPart {
  type: "text" | "image_url";
  text?: string;
  image_url?: { url: string };
}

export interface ChatMessage {
  role: "system" | "user" | "assistant" | "tool";
  /** Plain text, or multimodal parts array (text + image_url). */
  content: string | ContentPart[] | null;
}

export const chat = (messages: ChatMessage[], pageContext?: string) =>
  invoke<string>("chat", { messages, pageContext });

/** Streamed chat event, mirrored from Rust `StreamEvent`. */
export type StreamEvent =
  | { kind: "delta"; text: string }
  | { kind: "thinking"; text: string }
  | { kind: "done"; full: string; tool_calls?: unknown[] }
  | { kind: "error"; message: string };

/** Streaming chat. Calls back for each chunk as tokens arrive.
 *  Resolves to the task id (the caller-provided `taskId` when given) so the
 *  caller can cancel this turn via `cancelAgentTask` if the user hits stop. */
export async function chatStream(
  messages: ChatMessage[],
  pageContext: string | undefined,
  onEvent: (e: StreamEvent) => void,
  taskId?: string
): Promise<string> {
  const channel = new Channel<StreamEvent>();
  channel.onmessage = onEvent;
  return invoke<string>("chat_stream", { messages, pageContext, onEvent: channel, taskId });
}

// --- Agent (Phase 5) --------------------------------------------------------

export interface AgentStep {
  index: number;
  /** The page state snapshot the model acted on for this step. */
  action: Record<string, unknown>;
  /** Outcome of executing the action. */
  result: string;
  /** The model's reasoning text, if any. */
  thought: string;
  /** Whether this was the final step. */
  done: boolean;
}

export type Scene = "generic" | "agent" | "test" | "security" | "crawler" | "analytics";

export const runAgentTask = (tabId: string, task: string, scene: Scene = "generic", jobId?: string) =>
  invoke<string>("run_agent_task", { params: { tabId, task, scene, jobId } });

/** Run the autonomous vision agent (browser-use style: screenshot + element
 *  coordinates every turn). Same params shape as runAgentTask. */
export const runAutonomousAgent = (tabId: string, task: string, jobId?: string) =>
  invoke<string>("run_autonomous_agent", { params: { tabId, task, jobId } });

// --- Conversational agent (chat that can operate the browser) ---------------

/** One structured event from the agent chat stream. Mirrors Rust AgentChatEvent. */
export type AgentChatEvent =
  | { kind: "mode"; mode: string; note?: string | null }
  | { kind: "delta"; text: string }
  | { kind: "thinking"; text: string }
  | { kind: "action"; round: number; call: number; name: string; args: Record<string, unknown> }
  | { kind: "actionresult"; round: number; call: number; name: string; result: string; ok: boolean }
  | { kind: "done"; text: string; rounds: number }
  | { kind: "error"; message: string };

/** History message for agent chat (same shape as ChatMessage). */
export type AgentChatMessage = ChatMessage;

/** Operation modes for the agent (操作方法). */
export type AgentOpMode = "auto" | "screenshot" | "code" | "curl" | "human" | "mcp" | "enhanced";

/** Conversational agent: a chat turn that may trigger browser tool calls.
 *  Streams AgentChatEvents over `onEvent` (mode/thinking/delta/action/actionresult/done).
 *  Resolves to the task id (the caller-provided `taskId` when given) so the
 *  caller can cancel this turn via `cancelAgentTask` if the user hits stop. */
export async function agentChat(
  tabId: string,
  history: AgentChatMessage[],
  message: string,
  onEvent: (e: AgentChatEvent) => void,
  mode: AgentOpMode = "auto",
  taskId?: string
): Promise<string> {
  const channel = new Channel<AgentChatEvent>();
  channel.onmessage = onEvent;
  return invoke<string>("agent_chat", { params: { tabId, history, message, mode, taskId }, onEvent: channel });
}

export const cancelAgentTask = (jobId: string) =>
  invoke<void>("cancel_agent_task", { jobId });

export function onAgentStep(cb: (step: AgentStep) => void): Promise<UnlistenFn> {
  return listen<AgentStep>("xbr://agent-step", (e) => cb(e.payload));
}

export interface AgentAction {
  step: number;
  name: string;
  args: Record<string, unknown>;
  /** The run's job id — lets listeners ignore events from other runs
   *  (a cancelled run still drains events while a new one starts). */
  taskId?: string;
}
export function onAgentAction(cb: (a: AgentAction) => void): Promise<UnlistenFn> {
  return listen<AgentAction>("xbr://agent-action", (e) => cb(e.payload));
}

export interface AgentScreenshot {
  step: number;
  path: string;
  taskId?: string;
}
export function onAgentScreenshot(cb: (s: AgentScreenshot) => void): Promise<UnlistenFn> {
  return listen<AgentScreenshot>("xbr://agent-screenshot", (e) => cb(e.payload));
}

export interface AgentConfirm {
  requestId: string;
  elementId: string;
  label: string;
  action: string;
  taskId?: string;
  /** Why confirmation was requested — matched danger keyword, or a scene's
   *  blanket policy (v8). Empty when the confirm came from an older build. */
  reason?: string;
  /** True when a danger keyword / blanket policy triggered this confirm. */
  dangerous?: boolean;
}

export const resolveAgentAction = (requestId: string, allow: boolean) =>
  invoke<void>("resolve_agent_action", { requestId, allow });

export function onAgentConfirm(cb: (c: AgentConfirm) => void): Promise<UnlistenFn> {
  return listen<AgentConfirm>("xbr://agent-confirm", (e) => cb(e.payload));
}

/** Global "AI running" indicator events (v8): emitted by every agent entry
 *  point (batch / autonomous / chat) so the UI can show a running badge that
 *  survives panel switches. */
export interface AgentStatus {
  running: boolean;
  taskId: string;
  mode: string;
}
export function onAgentStatus(cb: (s: AgentStatus) => void): Promise<UnlistenFn> {
  return listen<AgentStatus>("xbr://agent-status", (e) => cb(e.payload));
}

export interface AgentDone {
  running: false;
  taskId: string;
  summary: string;
}
export function onAgentDone(cb: (d: AgentDone) => void): Promise<UnlistenFn> {
  return listen<AgentDone>("xbr://agent-done", (e) => cb(e.payload));
}

// --- History & Bookmarks (Phase 6) ------------------------------------------

export interface HistoryEntry {
  url: string;
  title: string;
  visitedAt: number;
}
export interface Bookmark {
  url: string;
  title: string;
  addedAt: number;
}

export const listHistory = (limit = 200) =>
  invoke<HistoryEntry[]>("list_history", { limit });
export const clearHistory = () => invoke<void>("clear_history");
export const addBookmark = (url: string, title: string) =>
  invoke<void>("add_bookmark", { url, title });
export const removeBookmark = (url: string) =>
  invoke<void>("remove_bookmark", { url });
export const listBookmarks = () => invoke<Bookmark[]>("list_bookmarks");
export const isBookmarked = (url: string) => invoke<boolean>("is_bookmarked", { url });

// --- Scene capabilities (Stage A) -------------------------------------------

/** Analyze extracted data with a natural-language instruction. */
export const analyze = (
  data: unknown,
  instructions: string,
  format?: "json" | "text"
) => invoke<string>("analyze", { data, instructions, format });

/** Extract a list of records (crawler). */
export const extractAll = (id: string, selector: string, fields: Record<string, { selector?: string; attr?: string }>) =>
  invoke<{ count: number; rows: Record<string, string>[]; url: string }>("extract_all", {
    id,
    opts: { selector, fields },
  });

/** Extract an HTML table. */
export const extractTable = (id: string, selector?: string) =>
  invoke<{ found: boolean; headers: string[]; rows: string[][]; url: string }>("extract_table", {
    id,
    selector,
  });

/** Extract links. */
export const extractLinks = (id: string, selector?: string) =>
  invoke<{ count: number; links: { text: string; href: string }[]; url: string }>("extract_links", {
    id,
    selector,
  });

export const waitForSelector = (id: string, selector: string, timeout = 8000) =>
  invoke<{ found: boolean }>("wait_for_selector", { id, selector, timeout });

export const waitForLoad = (id: string, timeout = 15000) =>
  invoke<{ ready: boolean }>("wait_for_load", { id, timeout });

// --- DevTools + zoom --------------------------------------------------------

export const toggleDevtools = (id: string) => invoke<void>("toggle_devtools", { id });
export const setZoom = (id: string, factor: number) =>
  invoke<void>("set_zoom", { id, factor });
export const setPinned = (id: string, pinned: boolean) =>
  invoke<void>("set_pinned", { id, pinned });

/** Batch crawl many URLs with a shared schema. */
export interface BatchCrawlParams {
  urls: string[];
  schema: { selector: string; fields: Record<string, { selector?: string; attr?: string }> };
  concurrency?: number;
  delayMs?: number;
}
export interface CrawlResult {
  url: string;
  ok: boolean;
  error?: string;
  records: { count?: number; rows?: Record<string, string>[] };
}
export interface BatchCrawlOutput {
  results: CrawlResult[];
  totalRecords: number;
  errors: number;
}
export const batchCrawl = (params: BatchCrawlParams) =>
  invoke<BatchCrawlOutput>("batch_crawl", { params });

// --- Jobs persistence (Stage C) ---------------------------------------------

export type JobScene = Scene;
export type JobStatus = "running" | "done" | "failed";
export interface Job {
  id: string;
  scene: JobScene;
  task: string;
  status: JobStatus;
  summary: string;
  data: unknown;
  screenshots: string[];
  startedAt: number;
  finishedAt: number;
}

export const saveJob = (job: Job) => invoke<void>("save_job", { job });
export const listJobs = (scene?: JobScene) => invoke<Job[]>("list_jobs", { scene });
export const getJob = (id: string) => invoke<Job | null>("get_job", { id });
export const deleteJob = (id: string) => invoke<void>("delete_job", { id });
export const clearJobs = (scene?: JobScene) => invoke<void>("clear_jobs", { scene });

// --- Task templates ---------------------------------------------------------

export interface TaskTemplate {
  id: string;
  name: string;
  task: string;
  scene: JobScene;
}

export const saveTemplate = (template: TaskTemplate) =>
  invoke<void>("save_template", { template });
export const listTemplates = (scene?: string) =>
  invoke<TaskTemplate[]>("list_templates", { scene });
export const deleteTemplate = (id: string) => invoke<void>("delete_template", { id });

// --- Linkage mode (Page ↔ AI) -----------------------------------------------

/** Payload emitted when the user selects text on a page and clicks "Ask AI". */
export interface PageAskPayload {
  tabId: string;
  text: string;
  url: string;
  title: string;
}

export const setLinkageMode = (enabled: boolean) =>
  invoke<void>("set_linkage_mode", { enabled });

export const getLinkageMode = () => invoke<boolean>("get_linkage_mode");

/** Insert text into the currently focused editable element on a page. */
export const insertToPage = (id: string, text: string) =>
  invoke<{ ok: boolean; method?: string; error?: string }>("insert_to_page", { id, text });

/** Subscribe to page→AI linkage requests (selection bubble clicks). */
export function onPageAskAi(cb: (p: PageAskPayload) => void): Promise<UnlistenFn> {
  return listen<PageAskPayload>("xbr://page-ask-ai", (e) => cb(e.payload));
}

// --- Standalone sidebar window ----------------------------------------------

/** Toggle the standalone AI sidebar window (docked to the main window's right
 *  edge). Resolves to true when the window ends up open. */
export const toggleSidebar = () => invoke<boolean>("toggle_sidebar");

/** Create the sidebar window if it isn't open yet (idempotent). */
export const openSidebarIfClosed = () => invoke<void>("open_sidebar_if_closed");

/** Relay a rerun request across windows via the backend. */
export const notifyRerun = (scene: string, task: string) =>
  invoke<void>("notify_rerun", { scene, task });

/** Rerun request payload relayed by the backend. */
export interface RerunRequest {
  scene: string;
  task: string;
}

/** Subscribe to cross-window rerun requests. */
export function onRerunRequest(cb: (r: RerunRequest) => void): Promise<UnlistenFn> {
  return listen<RerunRequest>("xbr://rerun-request", (e) => cb(e.payload));
}

/** Fired when the standalone sidebar window is destroyed (closed). */
export function onSidebarClosed(cb: () => void): Promise<UnlistenFn> {
  return listen<null>("xbr://sidebar-closed", () => cb());
}
