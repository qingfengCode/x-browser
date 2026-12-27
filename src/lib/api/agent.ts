// Typed wrappers: agent runs, streaming events, confirmation dialogs,
// and the batch crawler.

import { invoke, Channel } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

import type { ChatMessage } from "./chat";
import type { ExecutionMode } from "./settings";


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
  /** The run's task id — lets listeners ignore events from other runs
   *  (a cancelled run still drains events while a new one starts). */
  taskId?: string;
}

export type Scene = "generic" | "agent" | "test" | "security" | "crawler" | "analytics";

/** Structured outcome of an agent run — mirrors Rust `AgentRunResult`. The
 *  engine reports facts only: how the run ended and the full result content.
 *  Whether the task actually succeeded is for the caller to judge from
 *  `summary`. */
export interface AgentRunResult {
  /** "completed" (normal end with the model's final content) | "cancelled"
   *  (user stopped it) | "error" (system failure or step limit). */
  outcome: "completed" | "cancelled" | "error";
  /** The final result content: the model's done() summary, its last plain
   *  reply, or the error/limit message when the run ended without a result. */
  summary: string;
  steps: number;
}

export const runAgentTask = (
  tabId: string,
  task: string,
  scene: Scene = "generic",
  jobId?: string,
  execMode?: ExecutionMode
) =>
  invoke<AgentRunResult>("run_agent_task", {
    params: { tabId, task, scene, jobId, execMode },
  });

/** Run the autonomous vision agent (browser-use style: screenshot + element
 *  coordinates every turn). Same params shape as runAgentTask. */
export const runAutonomousAgent = (
  tabId: string,
  task: string,
  jobId?: string,
  execMode?: ExecutionMode
) =>
  invoke<AgentRunResult>("run_autonomous_agent", {
    params: { tabId, task, jobId, execMode },
  });

// --- Conversational agent (chat that can operate the browser) ---------------

/** One structured event from the agent chat stream. Mirrors Rust AgentChatEvent. */
export type AgentChatEvent =
  | { kind: "mode"; mode: string; note?: string | null }
  | { kind: "delta"; text: string }
  | { kind: "thinking"; text: string }
  | { kind: "action"; round: number; call: number; name: string; args: Record<string, unknown> }
  | { kind: "actionresult"; round: number; call: number; name: string; result: string; ok: boolean }
  | { kind: "planupdate"; items: { content: string; status: string }[] }
  | { kind: "done"; text: string; rounds: number; usage?: TokenUsage | null }
  | { kind: "error"; message: string };

/** Provider-reported token counts for one chat turn / agent run. */
export interface TokenUsage {
  prompt_tokens: number;
  completion_tokens: number;
}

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
  /** Standing danger that sessionAutoAllow must NEVER auto-answer and whose
   *  dialog must not offer "本会话默认允许" (upload, secret fill, cookie
   *  download/curl, site-data wipe, file: navigation, etc.). Optional so
   *  older backends / tests without the field are treated as false. */
  noAutoAllow?: boolean;
}

export const resolveAgentAction = (requestId: string, allow: boolean, auto?: boolean) =>
  invoke<void>("resolve_agent_action", {
    requestId,
    allow,
    ...(auto ? { auto: true } : {}),
  });

export function onAgentConfirm(cb: (c: AgentConfirm) => void): Promise<UnlistenFn> {
  return listen<AgentConfirm>("xbr://agent-confirm", (e) => cb(e.payload));
}

/** Authoritative close notification for confirm/ask cards answered in
 *  another window, timed out, cancelled, or unwound by task cancellation.
 *  Listeners must remove matching cards locally WITHOUT resolving again. */
export interface AgentDialogClosed {
  taskId?: string | null;
  requestIds?: string[];
}
export function onAgentDialogClosed(cb: (p: AgentDialogClosed) => void): Promise<UnlistenFn> {
  return listen<AgentDialogClosed>("xbr://agent-dialog-closed", (e) => cb(e.payload));
}

// --- ask_user_question (the model asks the user; answer payload goes back) --

export interface AskOption {
  label: string;
  description?: string;
}
export interface AskQuestion {
  question: string;
  header?: string;
  options?: AskOption[];
  multi_select?: boolean;
}
export interface AgentAsk {
  requestId: string;
  taskId?: string;
  questions: AskQuestion[];
}
export const resolveAgentAsk = (
  requestId: string,
  answers: { question: string; answer: string | string[] }[],
) => invoke<void>("resolve_agent_ask", { requestId, answers });
export function onAgentAsk(cb: (a: AgentAsk) => void): Promise<UnlistenFn> {
  return listen<AgentAsk>("xbr://agent-ask-user", (e) => cb(e.payload));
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
  /** How the run ended: "completed" | "cancelled" | "error". A run the agent
   *  itself reported as failed (done with success=false) ends as "error"; a
   *  "completed" run only means it finished — read `summary` for the result. */
  outcome: "completed" | "cancelled" | "error";
}
export function onAgentDone(cb: (d: AgentDone) => void): Promise<UnlistenFn> {
  return listen<AgentDone>("xbr://agent-done", (e) => cb(e.payload));
}

/** A file the agent's `download` tool finished saving. Emitted for every
 *  entry point (UI run, MCP client, script), so the user learns a file landed
 *  on disk even when the run was driven from elsewhere. */
export interface AgentDownload {
  taskId: string;
  url: string;
  path: string;
  bytes: number;
}
export function onAgentDownload(cb: (d: AgentDownload) => void): Promise<UnlistenFn> {
  return listen<AgentDownload>("xbr://agent-download", (e) => cb(e.payload));
}

// --- History & Bookmarks (Phase 6) ------------------------------------------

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
  /** True when the user stopped the crawl — results are partial. */
  cancelled?: boolean;
}
export const batchCrawl = (params: BatchCrawlParams) =>
  invoke<BatchCrawlOutput>("batch_crawl", { params });
export const cancelBatchCrawl = () => invoke<void>("cancel_batch_crawl");
