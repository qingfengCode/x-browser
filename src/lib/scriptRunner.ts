/**
 * Isolated runner for workspace user scripts (H04).
 *
 * Each run gets a disposable ES-module Web Worker created from a Blob URL.
 * User source is embedded verbatim in an `async function` body and compiled
 * by the JS engine's native module parser — no `eval`, `Function`, or
 * `AsyncFunction` is ever used (chrome CSP therefore needs no `unsafe-eval`).
 *
 * The Worker has no DOM, no `window`, and no Tauri IPC internals. It can only
 * talk back to this session over `postMessage`; the host accepts messages
 * solely from this Worker's instance callback, requires the session's exact
 * `runId` and strictly increasing message ids, and dispatches `method` through
 * a fixed whitelist of handlers with per-method parameter validation. Method
 * strings are NEVER forwarded to `invoke`.
 *
 * Security boundary (L07): Worker-realm `fetch`/`Function`/`eval` masking is
 * DEFENSE-IN-DEPTH against accidental misuse only — user code in the Worker
 * realm can reach prototype chains (`WorkerGlobalScope.prototype.fetch` or
 * `({}).constructor.constructor`). Actual isolation comes from: (1) the Worker
 * having no `__TAURI_INTERNALS__` / per-session Tauri invoke key and no DOM;
 * (2) the host `script_action` action allowlist with per-run tombstones and
 * backend parameter/timeout validation (src-tauri/src/script.rs); (3) Tauri IPC
 * ACL and page CSP (`connect-src`, `script-src`) restricting native fetch / IPC.
 */

export type ScriptLogLevel = "log" | "info" | "warn" | "error";

export interface ScriptRunnerIo {
  scriptAction: (action: string, params: Record<string, unknown>) => Promise<unknown>;
  workspaceRead: (relPath: string) => Promise<unknown>;
  workspaceWrite: (relPath: string, content: string) => Promise<unknown>;
  workspaceList: (relDir?: string) => Promise<unknown>;
  cancelScriptRun: (runId: string) => Promise<unknown>;
  finishScriptRun: (runId: string) => Promise<unknown>;
}

/** Minimal structural surface used on a Worker (eases test doubles). */
export interface ScriptWorkerLike {
  onmessage: ((ev: MessageEvent) => void) | null;
  onerror: ((ev: ErrorEvent) => void) | null;
  onmessageerror?: ((ev: MessageEvent) => void) | null;
  postMessage(message: unknown): void;
  terminate(): void;
}

export interface ScriptWorkerSessionOptions {
  io: ScriptRunnerIo;
  runId?: string;
  onLog?: (level: ScriptLogLevel, text: string) => void;
  /** Overall wall-clock run budget in ms (default 30 min; 0 disables). */
  timeoutMs?: number;
  /** Per-RPC ceiling in ms before the whole run fails closed (default 150s). */
  rpcTimeoutMs?: number;
  workerFactory?: (url: string, options: WorkerOptions) => ScriptWorkerLike;
  createObjectURL?: (blob: Blob) => string;
  revokeObjectURL?: (url: string) => void;
}

export interface ScriptWorkerSession {
  readonly runId: string;
  readonly done: Promise<void>;
  readonly closed: boolean;
  /** Immediate hard stop: terminates Worker, cancels & finishes backend run;
   * `done` rejects only after in-flight FS writes settle (bounded timeout). */
  stop(): void;
  /** Host-side RPC calls + cancellable sleeps still tracked (diagnostic). */
  pendingCount(): number;
}

export class ScriptStoppedError extends Error {
  constructor(message = "脚本已停止") {
    super(message);
    this.name = "ScriptStoppedError";
  }
}

export class ScriptTimeoutError extends Error {
  constructor(message = "脚本执行超时") {
    super(message);
    this.name = "ScriptTimeoutError";
  }
}

export const DEFAULT_SCRIPT_TIMEOUT_MS = 30 * 60 * 1000;
// Backend MAX_WAIT_TIMEOUT_MS is 120s; give the backend's own timeout room to
// answer first so normal wait timeouts come back as action results/errors.
export const DEFAULT_RPC_TIMEOUT_MS = 150_000;
export const MAX_LOG_TEXT_CHARS = 8_192;
export const MAX_LOG_LINES = 5_000;
export const MAX_RPC_RESULT_CHARS = 32 * 1024 * 1024;
/** Matches Rust workspace.rs MAX_WORKSPACE_READ_BYTES / MAX_WORKSPACE_WRITE_BYTES. */
export const MAX_WORKSPACE_IO_BYTES = 10 * 1024 * 1024;
/** Worst-case JSON string length for a <=10 MiB UTF-8 readFile result: each byte
 *  can become a 6-char `\u00XX` escape (plus surrounding quotes). Scoped ONLY
 *  to validated readFile strings; every other RPC keeps MAX_RPC_RESULT_CHARS. */
const MAX_READ_FILE_RPC_JSON_CHARS = MAX_WORKSPACE_IO_BYTES * 6 + 2;
const utf8Encoder = new TextEncoder();

const MAX_RPC_ARGS = 64;
const MAX_METHOD_CHARS = 64;
const MAX_ERROR_CHARS = 4_096;
const MAX_WAIT_MS = 2_147_000_000;
// Backend MAX_WAIT_TIMEOUT_MS (src-tauri/src/webview_manager/interaction.rs).
// Exposing a larger validator range made scripts think they waited N minutes
// while the backend silently clamped to 120s (L04).
const BACKEND_MAX_WAIT_TIMEOUT_MS = 120_000;
const LIFECYCLE_IPC_GRACE_MS = 1_500;
/** Maximum time closeSession waits for already-dispatched workspace writes. */
export const SCRIPT_FS_DRAIN_TIMEOUT_MS = 5_000;
const MAX_FILE_CONTENT_CHARS = 32 * 1024 * 1024;

interface WorkerMethodDef {
  name: string;
  params: string[];
  rest?: boolean;
}

/** Public `xbr` surface and exact positional signatures (from legacy buildXbr). */
const WORKER_METHODS: readonly WorkerMethodDef[] = [
  { name: "navigate", params: ["url", "tabId"] },
  { name: "getState", params: ["tabId"] },
  { name: "goBack", params: ["tabId"] },
  { name: "goForward", params: ["tabId"] },
  { name: "reload", params: ["tabId"] },
  { name: "click", params: ["elementId", "tabId"] },
  { name: "fill", params: ["elementId", "value", "tabId"] },
  { name: "scroll", params: ["direction", "tabId"] },
  { name: "typeText", params: ["text", "tabId"] },
  { name: "pressKey", params: ["key", "tabIdOrOptions", "options"] },
  { name: "evaluate", params: ["expression", "tabId"] },
  { name: "extract", params: ["tabId"] },
  { name: "extractAll", params: ["opts", "tabId"] },
  { name: "extractTable", params: ["selector", "tabId"] },
  { name: "extractLinks", params: ["selector", "tabId"] },
  { name: "getAriaSnapshot", params: ["maxNodes", "tabId"] },
  { name: "getConsoleMessages", params: ["opts", "tabId"] },
  { name: "getNetworkRequests", params: ["opts", "tabId"] },
  { name: "wait", params: ["ms"] },
  { name: "waitForSelector", params: ["selector", "opts", "tabId"] },
  { name: "waitForLoad", params: ["timeout", "tabId"] },
  { name: "waitForText", params: ["text", "timeout", "tabId"] },
  { name: "waitForNetworkIdle", params: ["opts", "tabId"] },
  { name: "locateElement", params: ["query", "opts", "tabId"] },
  { name: "listTabs", params: [] },
  { name: "newTab", params: ["url"] },
  { name: "switchTab", params: ["tabId"] },
  { name: "closeTab", params: ["tabId"] },
  { name: "screenshot", params: ["tabId"] },
  { name: "setZoom", params: ["factor", "tabId"] },
  { name: "setViewport", params: ["width", "height", "tabId"] },
  { name: "setAutomation", params: ["on"] },
  { name: "agentTask", params: ["task", "opts"] },
  { name: "readFile", params: ["relPath"] },
  { name: "writeFile", params: ["relPath", "content"] },
  { name: "listFiles", params: ["relDir"] },
  { name: "log", params: ["args"], rest: true },
];

function positiveMs(value: number | undefined, fallback: number): number {
  return typeof value === "number" && Number.isFinite(value) && value > 0
    ? Math.floor(value)
    : fallback;
}

function nonNegativeMs(value: number | undefined, fallback: number): number {
  return typeof value === "number" && Number.isFinite(value) && value >= 0
    ? Math.floor(value)
    : fallback;
}

/**
 * Build the one-shot Blob ES module source for one run. Exported for tests.
 * The returned source uses only standard module syntax (no import/export and
 * no dynamic code construction), so tests can also run it with `vm`.
 */
export function buildWorkerModuleSource(
  code: string,
  runId: string,
  config: { rpcTimeoutMs?: number; runTimeoutMs?: number } = {},
): string {
  const rpcTimeoutMs = positiveMs(config.rpcTimeoutMs, DEFAULT_RPC_TIMEOUT_MS);
  const runTimeoutMs = nonNegativeMs(config.runTimeoutMs, DEFAULT_SCRIPT_TIMEOUT_MS);
  const methodLines = WORKER_METHODS.map((m) => {
    const sig = (m.rest ? "..." : "") + m.params.join(", ");
    const argsExpr = m.rest ? m.params[0] : "[" + m.params.join(", ") + "]";
    return `    ${m.name}(${sig}) { return __rpc(${JSON.stringify(m.name)}, ${argsExpr}); }`;
  }).join(",\n");

  return `const __xbrRunId = ${JSON.stringify(runId)};
(() => {
  "use strict";
  const __g = globalThis;
  // Capture host capabilities BEFORE user code can touch globals/prototypes.
  const __post = __g.postMessage.bind(__g);
  const __onMessage = __g.addEventListener.bind(__g);
  const __setTimeout = __g.setTimeout.bind(__g);
  const __clearTimeout = __g.clearTimeout.bind(__g);
  const __Object = __g.Object;
  const __Array = __g.Array;
  const __Map = __g.Map;
  const __Promise = __g.Promise;
  const __Error = __g.Error;
  const __String = __g.String;
  const __Number = __g.Number;
  const __isFinite = __g.Number.isFinite;
  const __isSafeInteger = __g.Number.isSafeInteger;
  const __isArray = __Array.isArray;
  const __stringify = __g.JSON.stringify.bind(__g.JSON);
  const __objToStr = __Object.prototype.toString;
  const __apply = __g.Reflect.apply;
  const __getOwnDesc = __Object.getOwnPropertyDescriptor;
  const __defineProp = __Object.defineProperty;

  function __clip(s, max) {
    return s.length > max ? s.slice(0, max) : s;
  }

  // Defense-in-depth masking of direct network / nested-worker / eval globals.
  // NOT a hard security sandbox boundary: user code can still recover natives
  // via prototype chains (e.g. Object.getPrototypeOf on globals) or
  // ({}).constructor.constructor. Real security relies on the host whitelist
  // + backend script_action method/param allowlist and run tombstones, absence
  // of __TAURI_INTERNALS__/invoke keys in this realm, Tauri IPC ACL, and CSP.
  const __maskedNames = [
    'fetch', 'WebSocket', 'EventSource', 'XMLHttpRequest', 'importScripts',
    'Worker', 'SharedWorker', 'BroadcastChannel', 'RTCPeerConnection',
    'webkitRTCPeerConnection', 'WebTransport', 'close', 'eval', 'Function',
    'postMessage', 'dispatchEvent', 'MessageEvent'
  ];
  for (let i = 0; i < __maskedNames.length; i++) {
    const name = __maskedNames[i];
    try {
      const desc = __getOwnDesc(__g, name);
      if (desc && desc.configurable === false) {
        if (desc.writable) {
          try { __g[name] = undefined; } catch (e) {}
        }
        continue;
      }
      __defineProp(__g, name, {
        value: undefined, writable: false, enumerable: false, configurable: false
      });
    } catch (e) {
      try { __g[name] = undefined; } catch (e2) {}
    }
  }

  const __RPC_TIMEOUT_MS = ${rpcTimeoutMs};
  const __RUN_TIMEOUT_MS = ${runTimeoutMs};
  const __pending = new __Map();
  let __nextId = 0;

  function __timeoutFor(method, args) {
    if (method === 'agentTask') {
      return __RUN_TIMEOUT_MS > 0 ? __RUN_TIMEOUT_MS : ${DEFAULT_SCRIPT_TIMEOUT_MS};
    }
    if (method === 'wait') {
      const raw = __Number(args[0]);
      const ms = __isFinite(raw) && raw > 0 ? Math.min(raw, ${MAX_WAIT_MS}) : 0;
      return ms + 15000;
    }
    return __RPC_TIMEOUT_MS;
  }

  function __rpc(method, args) {
    return new __Promise((resolve, reject) => {
      const id = ++__nextId;
      // Host closes/cancels the whole run at __timeoutFor(...); this timer is
      // only a +5s backstop in case the host itself stops responding entirely,
      // so a script can never catch a timeout while its backend action lives on.
      const timer = __setTimeout(() => {
        if (__pending.delete(id)) {
          reject(new __Error('xbr.' + method + ' 调用超时（宿主未响应）'));
        }
      }, __timeoutFor(method, args) + 5000);
      __pending.set(id, [resolve, reject, timer]);
      try {
        __post({ type: 'xbr-rpc', runId: __xbrRunId, id: id, method: method, args: args });
      } catch (e) {
        __clearTimeout(timer);
        __pending.delete(id);
        reject(new __Error('xbr.' + method + ' 参数无法序列化'));
      }
    });
  }

  __onMessage('message', (ev) => {
    const m = ev && ev.data;
    if (!m || m.type !== 'xbr-rpc-result' || m.runId !== __xbrRunId) return;
    const id = m.id;
    if (typeof id !== 'number' || !__isSafeInteger(id)) return;
    const entry = __pending.get(id);
    if (!entry) return;
    __pending.delete(id);
    __clearTimeout(entry[2]);
    if (m.ok === true) entry[0](m.result);
    else {
      const msg = typeof m.error === 'string' && m.error ? __clip(m.error, ${MAX_ERROR_CHARS}) : 'xbr 调用失败';
      entry[1](new __Error(msg));
    }
  }, false);

  function __fmtOne(v) {
    if (typeof v === 'string') return v;
    if (v instanceof __Error) {
      try { return __String(v.message || v); } catch (e) { return '[Error]'; }
    }
    try {
      const s = __stringify(v);
      if (typeof s === 'string') return s;
    } catch (e) {}
    try { return __String(__apply(__objToStr, v, [])); } catch (e) { return '[value]'; }
  }

  // Producer-side log budget (M54): cap BEFORE postMessage so a synchronous
  // console.log flood never queues 500,000 messages on the Worker->host channel
  // ahead of xbr-done (host UI callback caps alone could not stop that queue).
  const __MAX_LOG_LINES = ${MAX_LOG_LINES};
  const __MAX_LOG_TOTAL_CHARS = 4194304; // 4M chars (~4M UTF-16 code units) total budget
  let __logLines = 0;
  let __logChars = 0;
  let __logDropNoticeSent = false;

  function __sendLog(level, args) {
    if (__logLines >= __MAX_LOG_LINES || __logChars >= __MAX_LOG_TOTAL_CHARS) {
      if (!__logDropNoticeSent) {
        __logDropNoticeSent = true;
        try {
          __post({ type: 'xbr-log', runId: __xbrRunId, level: 'warn', text: '日志超过上限，后续日志已丢弃' });
        } catch (e) {}
      }
      return;
    }
    let text = '';
    try {
      const parts = [];
      const n = args.length > 32 ? 32 : args.length;
      for (let i = 0; i < n; i++) parts.push(__clip(__fmtOne(args[i]), ${MAX_LOG_TEXT_CHARS}));
      text = __clip(parts.join(' '), ${MAX_LOG_TEXT_CHARS});
    } catch (e) {
      text = '[日志格式化失败]';
    }
    __logLines++;
    __logChars += text.length;
    try {
      __post({ type: 'xbr-log', runId: __xbrRunId, level: level, text: text });
    } catch (e) {}
  }

  const __xbrConsole = {
    log(...args) { __sendLog('log', args); },
    info(...args) { __sendLog('info', args); },
    warn(...args) { __sendLog('warn', args); },
    error(...args) { __sendLog('error', args); }
  };

  const __xbr = {
${methodLines}
  };

  // Compiled by the native ES module parser as an async function body.
  // Top-level await and explicit return both work; no eval/Function involved.
  const __userMain = async function(xbr, console) { "use strict";
${code}
  };

  __userMain(__xbr, __xbrConsole).then(
    () => {
      try { __post({ type: 'xbr-done', runId: __xbrRunId, ok: true }); } catch (e) {}
    },
    (e) => {
      let msg = '脚本执行失败';
      try { msg = e && e.message ? __String(e.message) : __String(e); } catch (err) {}
      try { __post({ type: 'xbr-done', runId: __xbrRunId, ok: false, error: __clip(msg, 8192) }); } catch (err) {}
    }
  );
})();
//# sourceURL=xbr-user-script.js
`;
}

// --- host-side parameter validation & RPC whitelist --------------------------

function isRecord(v: unknown): v is Record<string, unknown> {
  return typeof v === "object" && v !== null && !Array.isArray(v);
}

function compact(obj: Record<string, unknown>): Record<string, unknown> {
  const out: Record<string, unknown> = {};
  for (const [k, v] of Object.entries(obj)) {
    if (v !== undefined) out[k] = v;
  }
  return out;
}

function strArg(
  v: unknown,
  name: string,
  maxChars: number,
  opts: { nonEmpty?: boolean } = {},
): string {
  if (typeof v !== "string") throw new Error(`${name} 必须是字符串`);
  const nonEmpty = opts.nonEmpty ?? true;
  if (nonEmpty && v.trim().length === 0) throw new Error(`${name} 不能为空`);
  if (v.length > maxChars) throw new Error(`${name} 超过长度上限（${maxChars}）`);
  return v;
}

function optStr(v: unknown, name: string, maxChars: number, nonEmpty = false): string | undefined {
  if (v === undefined || v === null) return undefined;
  return strArg(v, name, maxChars, { nonEmpty });
}

function tabArg(v: unknown, name = "tabId"): string | undefined {
  return optStr(v, name, 256, false);
}

function numArg(
  v: unknown,
  name: string,
  opts: { min?: number; max?: number; integer?: boolean; optional?: boolean } = {},
): number | undefined {
  if (v === undefined || v === null) {
    if (opts.optional) return undefined;
    throw new Error(`缺少参数 ${name}`);
  }
  if (typeof v !== "number" || !Number.isFinite(v)) {
    throw new Error(`${name} 必须是有限数值`);
  }
  if (opts.integer && !Number.isInteger(v)) throw new Error(`${name} 必须是整数`);
  if (opts.min !== undefined && v < opts.min) throw new Error(`${name} 不能小于 ${opts.min}`);
  if (opts.max !== undefined && v > opts.max) throw new Error(`${name} 不能大于 ${opts.max}`);
  return v;
}

function boolArg(v: unknown, name: string): boolean {
  if (typeof v !== "boolean") throw new Error(`${name} 必须是布尔值`);
  return v;
}

function elementIdArg(v: unknown): string | number {
  if (typeof v === "string") return strArg(v, "elementId", 512);
  if (typeof v === "number" && Number.isFinite(v)) return v;
  throw new Error("elementId 必须是字符串或有限数值");
}

function optsArg(v: unknown): Record<string, unknown> {
  if (v === undefined || v === null) return {};
  if (!isRecord(v)) throw new Error("opts 必须是对象");
  return v;
}

/**
 * `pressKey` positional compatibility:
 *   pressKey(key, tabId?)
 *   pressKey(key, optionsOrBoolean)             // 2nd arg options / boolean
 *   pressKey(key, tabId, optionsOrBoolean)      // 3rd arg options / boolean
 * Default never sends `allowSystemShortcuts` (backend defaults false); only an
 * explicit boolean (or options.allowSystemShortcuts boolean) is forwarded.
 */
function pressKeyParamsFromArgs(a: unknown[]): Record<string, unknown> {
  const key = strArg(a[0], "key", 128);
  let tabId: string | undefined;
  let allowSystemShortcuts: boolean | undefined;

  const applyOptions = (v: unknown): void => {
    if (v === undefined || v === null) return;
    if (typeof v === "boolean") {
      allowSystemShortcuts = v;
      return;
    }
    if (isRecord(v)) {
      if (v.allowSystemShortcuts !== undefined && v.allowSystemShortcuts !== null) {
        allowSystemShortcuts = boolArg(v.allowSystemShortcuts, "allowSystemShortcuts");
      }
      if (v.tabId !== undefined && v.tabId !== null) {
        tabId = tabArg(v.tabId);
      }
      return;
    }
    throw new Error("pressKey options 必须是布尔值或对象");
  };

  if (typeof a[1] === "string" || a[1] === undefined || a[1] === null) {
    tabId = tabArg(a[1]);
    applyOptions(a[2]);
  } else {
    applyOptions(a[1]);
    // Also tolerate pressKey(key, optionsOrBoolean, tabId).
    if (a[2] !== undefined && a[2] !== null) {
      tabId = tabArg(a[2]);
    }
  }

  return compact({ key, tabId, allowSystemShortcuts });
}

/** Bound JSON-like values (e.g. extractAll fields) before passing to Tauri IPC. */
function jsonValueArg(v: unknown, name: string): unknown {
  const budget = { nodes: 0 };
  const walk = (val: unknown, depth: number): void => {
    budget.nodes++;
    if (budget.nodes > 20_000 || depth > 16) {
      throw new Error(`${name} 结构过大或嵌套过深`);
    }
    if (val === null || typeof val === "boolean") return;
    if (typeof val === "number") {
      if (!Number.isFinite(val)) throw new Error(`${name} 含非有限数值`);
      return;
    }
    if (typeof val === "string") {
      if (val.length > 1_000_000) throw new Error(`${name} 字符串过长`);
      return;
    }
    if (Array.isArray(val)) {
      if (val.length > 5_000) throw new Error(`${name} 数组过长`);
      for (const item of val) walk(item, depth + 1);
      return;
    }
    if (isRecord(val)) {
      const entries = Object.entries(val);
      if (entries.length > 2_000) throw new Error(`${name} 字段过多`);
      for (const [k, item] of entries) {
        if (k.length > 1_024) throw new Error(`${name} 键名过长`);
        walk(item, depth + 1);
      }
      return;
    }
    throw new Error(`${name} 含不可序列化的值`);
  };
  walk(v, 0);
  return v;
}

interface RpcContext {
  runId: string;
  io: ScriptRunnerIo;
  isClosed: () => boolean;
  sleep: (ms: number) => Promise<void>;
  emitLog: (level: ScriptLogLevel, text: string) => void;
  /** Already-dispatched workspace write promises still awaiting backend settlement. */
  inFlightFs: Set<Promise<unknown>>;
}

interface RpcSpec {
  run: (args: unknown[], ctx: RpcContext) => Promise<unknown>;
}

async function act(
  ctx: RpcContext,
  action: string,
  params: Record<string, unknown>,
): Promise<unknown> {
  if (ctx.isClosed()) throw new ScriptStoppedError();
  const result = await ctx.io.scriptAction(action, { ...params, runId: ctx.runId });
  if (ctx.isClosed()) throw new ScriptStoppedError();
  return result;
}

function actionSpec(
  action: string,
  buildParams: (args: unknown[]) => Record<string, unknown>,
): RpcSpec {
  // `action` is captured from the literal table below — never user input.
  return { run: (args, ctx) => act(ctx, action, buildParams(args)) };
}

const RPC_SPEC_ENTRIES: Array<[string, RpcSpec]> = [
  [
    "navigate",
    actionSpec("navigate", (a) =>
      compact({ url: strArg(a[0], "url", 16_384), tabId: tabArg(a[1]) }),
    ),
  ],
  ["getState", actionSpec("getState", (a) => compact({ tabId: tabArg(a[0]) }))],
  ["goBack", actionSpec("goBack", (a) => compact({ tabId: tabArg(a[0]) }))],
  ["goForward", actionSpec("goForward", (a) => compact({ tabId: tabArg(a[0]) }))],
  ["reload", actionSpec("reload", (a) => compact({ tabId: tabArg(a[0]) }))],
  [
    "click",
    actionSpec("click", (a) => compact({ elementId: elementIdArg(a[0]), tabId: tabArg(a[1]) })),
  ],
  [
    "fill",
    actionSpec("fill", (a) =>
      compact({
        elementId: elementIdArg(a[0]),
        value: strArg(a[1], "value", 2_000_000, { nonEmpty: false }),
        tabId: tabArg(a[2]),
      }),
    ),
  ],
  [
    "scroll",
    actionSpec("scroll", (a) =>
      compact({ direction: optStr(a[0], "direction", 64), tabId: tabArg(a[1]) }),
    ),
  ],
  [
    "typeText",
    actionSpec("typeText", (a) =>
      compact({ text: strArg(a[0], "text", 200_000, { nonEmpty: false }), tabId: tabArg(a[1]) }),
    ),
  ],
  ["pressKey", actionSpec("pressKey", (a) => pressKeyParamsFromArgs(a))],
  [
    "evaluate",
    actionSpec("evaluate", (a) =>
      compact({ expression: strArg(a[0], "expression", 512_000), tabId: tabArg(a[1]) }),
    ),
  ],
  ["extract", actionSpec("extract", (a) => compact({ tabId: tabArg(a[0]) }))],
  [
    "extractAll",
    actionSpec("extractAll", (a) => {
      const o = optsArg(a[0]);
      return compact({
        selector: optStr(o.selector, "selector", 8_192),
        fields:
          o.fields === undefined || o.fields === null
            ? undefined
            : jsonValueArg(o.fields, "fields"),
        tabId: tabArg(a[1]),
      });
    }),
  ],
  [
    "extractTable",
    actionSpec("extractTable", (a) =>
      compact({ selector: optStr(a[0], "selector", 8_192, true), tabId: tabArg(a[1]) }),
    ),
  ],
  [
    "extractLinks",
    actionSpec("extractLinks", (a) =>
      compact({ selector: optStr(a[0], "selector", 8_192, true), tabId: tabArg(a[1]) }),
    ),
  ],
  [
    "getAriaSnapshot",
    actionSpec("getAriaSnapshot", (a) =>
      compact({
        maxNodes: numArg(a[0], "maxNodes", {
          min: 0,
          max: 1_000_000,
          integer: true,
          optional: true,
        }),
        tabId: tabArg(a[1]),
      }),
    ),
  ],
  [
    "getConsoleMessages",
    actionSpec("getConsoleMessages", (a) => {
      const o = optsArg(a[0]);
      return compact({
        level: optStr(o.level, "level", 32, true),
        limit: numArg(o.limit, "limit", { min: 0, max: 1_000_000, integer: true, optional: true }),
        tabId: tabArg(a[1]),
      });
    }),
  ],
  [
    "getNetworkRequests",
    actionSpec("getNetworkRequests", (a) => {
      const o = optsArg(a[0]);
      return compact({
        url: optStr(o.url, "url", 16_384),
        status: numArg(o.status, "status", { min: 0, max: 10_000, integer: true, optional: true }),
        limit: numArg(o.limit, "limit", { min: 0, max: 1_000_000, integer: true, optional: true }),
        tabId: tabArg(a[1]),
      });
    }),
  ],
  [
    "wait",
    {
      run: async (args, ctx) => {
        const ms = numArg(args[0], "ms", { min: 0, max: MAX_WAIT_MS });
        if (ms === undefined || ms === 0) return undefined;
        await ctx.sleep(ms);
        return undefined;
      },
    },
  ],
  [
    "waitForSelector",
    actionSpec("waitForSelector", (a) => {
      const o = optsArg(a[1]);
      return compact({
        selector: strArg(a[0], "selector", 8_192),
        timeout: numArg(o.timeout, "timeout", {
          min: 0,
          max: BACKEND_MAX_WAIT_TIMEOUT_MS,
          integer: true,
          optional: true,
        }),
        state: optStr(o.state, "state", 32, true),
        tabId: tabArg(a[2]),
      });
    }),
  ],
  [
    "waitForLoad",
    actionSpec("waitForLoad", (a) =>
      compact({
        timeout: numArg(a[0], "timeout", {
          min: 0,
          max: BACKEND_MAX_WAIT_TIMEOUT_MS,
          integer: true,
          optional: true,
        }),
        tabId: tabArg(a[1]),
      }),
    ),
  ],
  [
    "waitForText",
    actionSpec("waitForText", (a) =>
      compact({
        text: strArg(a[0], "text", 16_384, { nonEmpty: false }),
        timeout: numArg(a[1], "timeout", {
          min: 0,
          max: BACKEND_MAX_WAIT_TIMEOUT_MS,
          integer: true,
          optional: true,
        }),
        tabId: tabArg(a[2]),
      }),
    ),
  ],
  [
    "waitForNetworkIdle",
    actionSpec("waitForNetworkIdle", (a) => {
      const o = optsArg(a[0]);
      return compact({
        timeout: numArg(o.timeout, "timeout", {
          min: 0,
          max: BACKEND_MAX_WAIT_TIMEOUT_MS,
          integer: true,
          optional: true,
        }),
        quietMs: numArg(o.quietMs, "quietMs", {
          min: 0,
          max: 3_600_000,
          integer: true,
          optional: true,
        }),
        tabId: tabArg(a[1]),
      });
    }),
  ],
  [
    "locateElement",
    actionSpec("locateElement", (a) => {
      const o = optsArg(a[1]);
      return compact({
        query: strArg(a[0], "query", 8_192),
        by: optStr(o.by, "by", 16, true),
        limit: numArg(o.limit, "limit", { min: 0, max: 1_000_000, integer: true, optional: true }),
        tabId: tabArg(a[2]),
      });
    }),
  ],
  ["listTabs", actionSpec("listTabs", () => ({}))],
  ["newTab", actionSpec("newTab", (a) => compact({ url: optStr(a[0], "url", 16_384) }))],
  ["switchTab", actionSpec("switchTab", (a) => ({ tabId: strArg(a[0], "tabId", 256) }))],
  ["closeTab", actionSpec("closeTab", (a) => compact({ tabId: tabArg(a[0]) }))],
  ["screenshot", actionSpec("screenshot", (a) => compact({ tabId: tabArg(a[0]) }))],
  [
    "setZoom",
    actionSpec("setZoom", (a) => compact({ factor: numArg(a[0], "factor"), tabId: tabArg(a[1]) })),
  ],
  [
    "setViewport",
    actionSpec("setViewport", (a) =>
      compact({
        width: numArg(a[0], "width", { min: 0, max: 1_000_000 }),
        height: numArg(a[1], "height", { min: 0, max: 1_000_000 }),
        tabId: tabArg(a[2]),
      }),
    ),
  ],
  ["setAutomation", actionSpec("setAutomation", (a) => ({ on: boolArg(a[0], "on") }))],
  [
    "agentTask",
    actionSpec("agentTask", (a) => {
      const o = optsArg(a[1]);
      return compact({
        task: strArg(a[0], "task", 200_000),
        scene: optStr(o.scene, "scene", 32, true),
        tabId: tabArg(o.tabId),
      });
    }),
  ],
  [
    "readFile",
    {
      run: async (args, ctx) => {
        const relPath = strArg(args[0], "relPath", 4_096);
        const r = await ctx.io.workspaceRead(relPath);
        if (ctx.isClosed()) throw new ScriptStoppedError();
        if (typeof r !== "string") {
          throw new Error("readFile 读取结果不是字符串");
        }
        const byteLength = utf8Encoder.encode(r).byteLength;
        if (byteLength > MAX_WORKSPACE_IO_BYTES) {
          throw new Error(
            `读取内容过大（${byteLength} 字节，单次读取上限 ${MAX_WORKSPACE_IO_BYTES / 1024 / 1024} MiB）`,
          );
        }
        return r;
      },
    },
  ],
  [
    "writeFile",
    {
      run: async (args, ctx) => {
        const relPath = strArg(args[0], "relPath", 4_096);
        const content = strArg(args[1], "content", MAX_FILE_CONTENT_CHARS, { nonEmpty: false });
        // Rust caps UTF-8 BYTES (10 MiB), not UTF-16 code units: reject over-byte
        // content here before any workspaceWrite IPC reaches the host.
        const byteLength = utf8Encoder.encode(content).byteLength;
        if (byteLength > MAX_WORKSPACE_IO_BYTES) {
          throw new Error(
            `写入内容过大（${byteLength} 字节，单次写入上限 ${MAX_WORKSPACE_IO_BYTES / 1024 / 1024} MiB）`,
          );
        }
        if (ctx.isClosed()) throw new ScriptStoppedError();
        // Invoke synchronously (after the closed check) and register BEFORE
        // the first await so closeSession's snapshot sees every dispatched
        // OS write. `finally` removes it on resolve, reject or throw.
        const tracked = Promise.resolve(ctx.io.workspaceWrite(relPath, content));
        ctx.inFlightFs.add(tracked);
        try {
          await tracked;
        } finally {
          ctx.inFlightFs.delete(tracked);
        }
        if (ctx.isClosed()) throw new ScriptStoppedError();
        return undefined;
      },
    },
  ],
  [
    "listFiles",
    {
      run: async (args, ctx) => {
        const relDir = optStr(args[0], "relDir", 4_096, true);
        const r = await ctx.io.workspaceList(relDir);
        if (ctx.isClosed()) throw new ScriptStoppedError();
        return r;
      },
    },
  ],
  [
    "log",
    {
      run: async (args, ctx) => {
        const parts: string[] = [];
        const n = Math.min(args.length, 32);
        for (let i = 0; i < n; i++) {
          const v = args[i];
          let s: string;
          if (typeof v === "string") s = v;
          else {
            try {
              s = JSON.stringify(v) ?? String(v);
            } catch {
              s = String(v);
            }
          }
          parts.push(s.length > MAX_LOG_TEXT_CHARS ? s.slice(0, MAX_LOG_TEXT_CHARS) : s);
        }
        ctx.emitLog("log", parts.join(" ").slice(0, MAX_LOG_TEXT_CHARS));
        return undefined;
      },
    },
  ],
];

const RPC_SPECS: ReadonlyMap<string, RpcSpec> = new Map<string, RpcSpec>(RPC_SPEC_ENTRIES);

export function isWhitelistedXbrMethod(method: string): boolean {
  return RPC_SPECS.has(method);
}

function toErrorMessage(e: unknown): string {
  let msg: string;
  if (typeof e === "string") msg = e;
  else if (isRecord(e) && typeof e.message === "string" && e.message) msg = e.message;
  else {
    try {
      msg = String(e ?? "未知错误");
    } catch {
      msg = "未知错误";
    }
  }
  return msg.length > MAX_ERROR_CHARS ? msg.slice(0, MAX_ERROR_CHARS) : msg;
}

function hostRpcTimeout(
  method: string,
  args: unknown[],
  rpcTimeoutMs: number,
  runTimeoutMs: number,
): number {
  if (method === "agentTask") return runTimeoutMs > 0 ? runTimeoutMs : DEFAULT_SCRIPT_TIMEOUT_MS;
  if (method === "wait") {
    const raw = args[0];
    const ms =
      typeof raw === "number" && Number.isFinite(raw) && raw > 0 ? Math.min(raw, MAX_WAIT_MS) : 0;
    return ms + 15_000;
  }
  // Wait timeouts are validated at <= 120_000ms (BACKEND_MAX_WAIT_TIMEOUT_MS)
  // before reaching here, so the backend's own timeout + poll grace finishes
  // well inside the default 150s RPC ceiling.
  return rpcTimeoutMs;
}

function settleWithin(promise: Promise<unknown>, ms: number): Promise<void> {
  return settleWithinStatus(promise, ms).then(() => undefined);
}

/** Like settleWithin, but resolves `true` iff `promise` settled before timeout. */
function settleWithinStatus(promise: Promise<unknown>, ms: number): Promise<boolean> {
  return new Promise((resolve) => {
    const timer = setTimeout(() => resolve(false), ms);
    const settled = () => {
      clearTimeout(timer);
      resolve(true);
    };
    promise.then(settled, settled);
  });
}

interface PendingHostRpc {
  settled: boolean;
  timer: ReturnType<typeof setTimeout>;
}

interface ActiveSleep {
  settled: boolean;
  timer: ReturnType<typeof setTimeout>;
  finish: (err?: unknown) => void;
}

/**
 * Start one script in its own disposable ES-module Blob Worker.
 * Never throws synchronously for worker/module failures — those settle `done`.
 */
export function startScriptWorkerSession(
  code: string,
  options: ScriptWorkerSessionOptions,
): ScriptWorkerSession {
  const runId =
    options.runId && options.runId.trim()
      ? options.runId
      : "run-" +
        (typeof crypto !== "undefined" && typeof crypto.randomUUID === "function"
          ? crypto.randomUUID()
          : Math.random().toString(36).slice(2) + Date.now().toString(36));
  const io = options.io;
  const timeoutMs = nonNegativeMs(options.timeoutMs, DEFAULT_SCRIPT_TIMEOUT_MS);
  const rpcTimeoutMs = positiveMs(options.rpcTimeoutMs, DEFAULT_RPC_TIMEOUT_MS);
  const createUrl = options.createObjectURL ?? ((blob: Blob) => URL.createObjectURL(blob));
  const revokeUrl = options.revokeObjectURL ?? ((url: string) => URL.revokeObjectURL(url));
  const makeWorker =
    options.workerFactory ??
    ((url: string, opts: WorkerOptions) => new Worker(url, opts) as unknown as ScriptWorkerLike);

  let closed = false;
  let worker: ScriptWorkerLike | null = null;
  let blobUrl: string | null = null;
  let runTimer: ReturnType<typeof setTimeout> | undefined;
  let lastRpcId = 0;
  let logCount = 0;
  let logCapNotified = false;
  const hostPending = new Map<number, PendingHostRpc>();
  const activeSleeps = new Set<ActiveSleep>();
  const inFlightFs = new Set<Promise<unknown>>();

  let resolveDone!: () => void;
  let rejectDone!: (e: unknown) => void;
  const done = new Promise<void>((resolve, reject) => {
    resolveDone = resolve;
    rejectDone = reject;
  });
  // Mark handled internally without altering the promise callers await.
  void done.catch(() => {});

  const emitLog = (level: ScriptLogLevel, text: string) => {
    if (closed || typeof options.onLog !== "function") return;
    if (logCount >= MAX_LOG_LINES) {
      if (!logCapNotified) {
        logCapNotified = true;
        options.onLog("warn", `日志超过 ${MAX_LOG_LINES} 行上限，后续日志已忽略`);
      }
      return;
    }
    logCount++;
    const safeLevel: ScriptLogLevel =
      level === "info" || level === "warn" || level === "error" ? level : "log";
    const line = typeof text === "string" ? text.slice(0, MAX_LOG_TEXT_CHARS) : "";
    options.onLog(safeLevel, line);
  };

  const ctx: RpcContext = {
    runId,
    io,
    isClosed: () => closed,
    sleep: (ms: number) =>
      new Promise<void>((resolve, reject) => {
        if (closed) {
          reject(new ScriptStoppedError());
          return;
        }
        const entry: ActiveSleep = {
          settled: false,
          timer: setTimeout(() => entry.finish(), ms),
          finish: () => {},
        };
        entry.finish = (err?: unknown) => {
          if (entry.settled) return;
          entry.settled = true;
          activeSleeps.delete(entry);
          clearTimeout(entry.timer);
          if (err !== undefined) reject(err);
          else resolve();
        };
        activeSleeps.add(entry);
      }),
    emitLog,
    inFlightFs,
  };

  const postToWorker = (msg: Record<string, unknown>): boolean => {
    if (closed || !worker) return false;
    try {
      worker.postMessage(msg);
      return true;
    } catch {
      return false;
    }
  };

  const postRpcError = (id: number, error: string) => {
    postToWorker({
      type: "xbr-rpc-result",
      runId,
      id,
      ok: false,
      error: error.slice(0, MAX_ERROR_CHARS),
    });
  };

  const finishLifecycle = async (
    kind: "done" | "error" | "stopped" | "timeout",
    cause: unknown,
    drainFs: Promise<boolean>,
  ) => {
    const lifecycle = (async () => {
      if (kind === "stopped" || kind === "timeout") {
        try {
          await settleWithin(Promise.resolve(io.cancelScriptRun(runId)), LIFECYCLE_IPC_GRACE_MS);
        } catch {
          // Best-effort cancellation; finish still runs below.
        }
      }
      try {
        await settleWithin(Promise.resolve(io.finishScriptRun(runId)), LIFECYCLE_IPC_GRACE_MS);
      } catch {
        // Tombstone is best-effort once worker is already terminated.
      }
    })();
    // Do NOT settle `done` while an already-dispatched workspaceWrite is still
    // able to land silently. Backend cancel/finish cannot abort workspace_write
    // (it carries no runId), so we bound the wait and report stop honestly.
    const [fsSettled] = await Promise.all([drainFs, lifecycle]);
    if (kind === "done") resolveDone();
    else if (kind === "stopped") {
      if (!fsSettled) {
        // Already-dispatched OS writes cannot be cancelled from here; be honest
        // if the 5s tracking window expired without confirmation.
        rejectDone(
          new ScriptStoppedError(
            "脚本已停止，但部分已发出的文件写入在超时前仍未确认完成（已进入后端的写入无法取消，可能稍后落盘）",
          ),
        );
      } else {
        rejectDone(cause instanceof Error ? cause : new ScriptStoppedError());
      }
    } else if (kind === "timeout") {
      rejectDone(cause instanceof Error ? cause : new ScriptTimeoutError());
    } else {
      rejectDone(cause instanceof Error ? cause : new Error(toErrorMessage(cause)));
    }
  };

  const closeSession = (kind: "done" | "error" | "stopped" | "timeout", cause?: unknown): void => {
    if (closed) return;
    closed = true;
    if (runTimer !== undefined) clearTimeout(runTimer);
    for (const s of Array.from(activeSleeps)) s.finish(new ScriptStoppedError());
    for (const entry of hostPending.values()) {
      entry.settled = true;
      clearTimeout(entry.timer);
    }
    hostPending.clear();

    const w = worker;
    worker = null;
    if (w) {
      try {
        w.onmessage = null;
        w.onerror = null;
        if ("onmessageerror" in w) w.onmessageerror = null;
      } catch {
        // Ignore teardown errors on partial doubles.
      }
      try {
        w.terminate();
      } catch {
        // Already terminated.
      }
    }
    if (blobUrl !== null) {
      const url = blobUrl;
      blobUrl = null;
      try {
        revokeUrl(url);
      } catch {
        // Ignore revoke failures.
      }
    }
    // `closed = true` and Worker teardown above have ALREADY stopped all new
    // action/write dispatch (including queued microtasks in dispatchRpc).
    // Snapshot ONLY writes already dispatched before close and wait for them
    // with allSettled inside a hard 5s bound before settling session.done.
    const drainFs = settleWithinStatus(
      Promise.allSettled(Array.from(inFlightFs)).then(() => undefined),
      SCRIPT_FS_DRAIN_TIMEOUT_MS,
    );
    void finishLifecycle(kind, cause, drainFs);
  };

  const dispatchRpc = (id: number, method: string, args: unknown[]) => {
    const spec = RPC_SPECS.get(method);
    if (!spec) {
      postRpcError(id, `不允许的 xbr 方法: ${method.slice(0, MAX_METHOD_CHARS)}`);
      return;
    }
    if (closed) return;
    const entry: PendingHostRpc = {
      settled: false,
      // A hung backend action (notably agentTask jobs registered under this
      // runId) must NOT keep running after a mere RPC error reply that user
      // code could catch and ignore: fail the session closed, terminate the
      // Worker, and cancel + finish the backend runId.
      timer: setTimeout(
        () => {
          if (entry.settled || closed) return;
          closeSession(
            "timeout",
            new ScriptTimeoutError(
              `xbr.${method.slice(0, MAX_METHOD_CHARS)} 调用超时，已终止整个脚本运行`,
            ),
          );
        },
        hostRpcTimeout(method, args, rpcTimeoutMs, timeoutMs),
      ),
    };
    hostPending.set(id, entry);

    Promise.resolve()
      .then(() => {
        if (closed || entry.settled) throw new ScriptStoppedError();
        return spec.run(args, ctx);
      })
      .then(
        (value) => {
          if (entry.settled) return;
          entry.settled = true;
          clearTimeout(entry.timer);
          hostPending.delete(id);
          if (closed) return;
          if (value !== undefined) {
            let encoded: string | undefined;
            try {
              encoded = JSON.stringify(value);
            } catch {
              postRpcError(id, "xbr 返回结果无法序列化");
              return;
            }
            const maxResultChars =
              method === "readFile" && typeof value === "string"
                ? MAX_READ_FILE_RPC_JSON_CHARS
                : MAX_RPC_RESULT_CHARS;
            if (typeof encoded !== "string" || encoded.length > maxResultChars) {
              postRpcError(id, `xbr 返回结果过大（上限 ${maxResultChars} 字符）`);
              return;
            }
          }
          if (
            !postToWorker({ type: "xbr-rpc-result", runId, id, ok: true, result: value }) &&
            !closed
          ) {
            postRpcError(id, "xbr 返回结果无法通过 Worker 消息发送");
          }
        },
        (err) => {
          if (entry.settled) return;
          entry.settled = true;
          clearTimeout(entry.timer);
          hostPending.delete(id);
          if (closed) return;
          postRpcError(id, toErrorMessage(err));
        },
      );
  };

  const onMessage = (ev: MessageEvent) => {
    if (closed) return;
    const m = ev ? (ev.data as Record<string, unknown> | null) : null;
    if (!m || typeof m !== "object") return;
    // Every message must belong to THIS run session; mismatches are ignored.
    if (m.runId !== runId) return;

    if (m.type === "xbr-log") {
      // Once host log cap is reached, skip all per-message string/level work
      // (emitLog only emits the one-time cap notice on the first capped hit).
      if (logCount >= MAX_LOG_LINES) {
        emitLog("warn", "");
        return;
      }
      if (typeof m.level !== "string" || typeof m.text !== "string") return;
      emitLog(m.level as ScriptLogLevel, m.text);
      return;
    }
    if (m.type === "xbr-done") {
      if (m.ok === true) closeSession("done");
      else closeSession("error", new Error(toErrorMessage(m.error || "脚本执行失败")));
      return;
    }
    if (m.type !== "xbr-rpc") return;
    const id = m.id;
    if (typeof id !== "number" || !Number.isSafeInteger(id) || id < 1) return;
    // Worker emits monotonically increasing ids; duplicates/replays are ignored.
    if (id <= lastRpcId) return;
    if (closed) return;
    if (
      typeof m.method !== "string" ||
      m.method.length > MAX_METHOD_CHARS ||
      !Array.isArray(m.args) ||
      m.args.length > MAX_RPC_ARGS
    ) {
      // Malformed envelopes do NOT advance the watermark: a bogus huge id must
      // never starve subsequent well-formed monotonic messages.
      postRpcError(id, "非法的 xbr RPC 请求");
      return;
    }
    lastRpcId = id;
    dispatchRpc(id, m.method, m.args);
  };

  if (timeoutMs > 0) {
    runTimer = setTimeout(() => {
      if (closed) return;
      closeSession(
        "timeout",
        new ScriptTimeoutError(
          `脚本运行超时（${Math.round(timeoutMs / 1000)}s），已强制终止 Worker`,
        ),
      );
    }, timeoutMs);
  }

  try {
    const moduleSource = buildWorkerModuleSource(code, runId, {
      rpcTimeoutMs,
      runTimeoutMs: timeoutMs,
    });
    const blob = new Blob([moduleSource], { type: "text/javascript" });
    const url = createUrl(blob);
    blobUrl = url;
    const w = makeWorker(url, { type: "module" });
    worker = w;
    w.onmessage = onMessage;
    w.onerror = (ev: ErrorEvent) => {
      if (closed) return;
      try {
        ev?.preventDefault?.();
      } catch {
        // Ignore preventDefault errors in test doubles.
      }
      const msg =
        ev && typeof ev.message === "string" && ev.message
          ? ev.message
          : "脚本 Worker 加载失败或存在语法错误";
      closeSession("error", new Error(msg.slice(0, MAX_ERROR_CHARS)));
    };
    w.onmessageerror = () => {
      if (!closed) closeSession("error", new Error("脚本 Worker 消息反序列化失败"));
    };
  } catch (e) {
    closeSession("error", new Error("无法启动脚本 Worker: " + toErrorMessage(e)));
  }

  return {
    runId,
    done,
    get closed() {
      return closed;
    },
    stop() {
      closeSession("stopped", new ScriptStoppedError());
    },
    pendingCount() {
      // Every active sleep belongs to a tracked `wait` RPC in hostPending.
      return hostPending.size;
    },
  };
}
