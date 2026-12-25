<script lang="ts">
/**
 * Normalize a user-entered script filename to a clean workspace-relative path.
 * Returns null for anything unsafe or not ending in `.js`:
 * - absolute paths (`/x.js`), backslashes (`a\b.js`), drive/NTFS tricks (`:` via regex)
 * - any `..` segment (`a/../task.js`), empty segments (`a//task.js`)
 * Leading/repeated `.` segments (`./task.js`, `././task.js`, `a/./task.js`) are
 * normalized away so they cannot disguise `task.js` from the overwrite guard.
 */
export function normalizeNewScriptPath(raw: string): string | null {
  const name = raw.trim();
  if (!name || name.startsWith("/") || name.includes("\\")) return null;
  if (!/^[\w./-]+\.js$/.test(name)) return null;
  const out: string[] = [];
  for (const seg of name.split("/")) {
    if (seg === "..") return null;
    if (seg === ".") continue;
    if (!seg) return null;
    out.push(seg);
  }
  if (!out.length) return null;
  const normalized = out.join("/");
  return /^[\w./-]+\.js$/.test(normalized) ? normalized : null;
}

/** Case-insensitive canonical key for comparing workspace-relative paths
 *  (Windows NTFS is case-insensitive; workspaceList uses forward slashes). */
function workspacePathKey(p: string): string {
  const out: string[] = [];
  for (const seg of p.replace(/\\/g, "/").split("/")) {
    if (!seg || seg === ".") continue;
    if (seg === "..") {
      out.pop();
      continue;
    }
    out.push(seg);
  }
  return out.join("/").toLowerCase();
}

/**
 * True iff `raw` is a valid new script path that collides with NO existing
 * workspace entry (files OR directories) under normalized, case-insensitive
 * comparison. Prevents `TASK.js` vs `task.js` and `./task.js` vs `task.js`
 * from truncating an existing script to "// 新脚本\n".
 */
export function canCreateScript(
  raw: string,
  existing: ReadonlyArray<{ path: string }>
): boolean {
  const normalized = normalizeNewScriptPath(raw);
  if (!normalized) return false;
  const key = normalized.toLowerCase();
  return !existing.some((f) => workspacePathKey(f.path) === key);
}
</script>

<script setup lang="ts">
// Script panel: write JS scripts in a workspace folder and run them against
// the browser. Scripts execute in this webview's own JS engine (no Node
// needed) with an injected `xbr` object whose methods drive the browser via
// the `script_action` backend command — the same logic the MCP server uses.

import { computed, nextTick, onBeforeUnmount, onMounted, ref } from "vue";
import { errorMessage } from "../../lib/errors";
import * as api from "../../lib/tauri";
import type { WorkspaceEntry } from "../../lib/tauri";

/** A snapshot of one script run (archived into the sidebar session history). */
export interface ScriptRunSnapshot {
  file: string | null;
  code: string;
  output: { kind: "log" | "info" | "warn" | "error" | "done"; text: string }[];
}

const emit = defineEmits<{
  /** Fired when a run finishes (success / error / stopped) so the sidebar can
   *  archive it into the session history. */
  (e: "run-finished", snap: ScriptRunSnapshot & { ts: number }): void;
}>();

const workspaceDir = ref<string | null>(null);
const workspaceLoading = ref(true);
const editingWorkspace = ref(false);
const workspaceInput = ref("");
const workspaceError = ref("");

const files = ref<WorkspaceEntry[]>([]);
const currentFile = ref<string | null>(null);
const script = ref("");
const saved = ref(false);
const showNewFile = ref(false);
const newFileName = ref("");
const confirmDelete = ref<string | null>(null); // file path the 🗑 confirmation is armed for
// Guards loadFile against out-of-order workspaceRead replies (see loadFile).
let loadSeq = 0;
// Handles for the "已保存" flash and the 🗑 confirmation window (cleared on
// unmount — see onBeforeUnmount).
let savedTimer = 0;
let confirmTimer = 0;

const output = ref<{ kind: "log" | "info" | "warn" | "error" | "done"; text: string }[]>([]);
const running = ref(false);
const abortFlag = ref(false);
// Backend run handle for Stop: lets the backend abort in-flight waits and
// agentTask jobs instead of only flipping this frontend flag.
let activeRunId: string | null = null;
const outEl = ref<HTMLElement | null>(null);

const shortPath = computed(() => {
  const p = workspaceDir.value;
  if (!p) return "";
  return p.length > 34 ? "…" + p.slice(-33) : p;
});

// Only real files belong in the editor dropdown: selecting a directory made
// the delete button (labelled "删除文件") recursively delete the whole folder
// tree on the backend.
const selectableFiles = computed(() => files.value.filter((f) => !f.isDir));

function onWorkspaceEnter(e: KeyboardEvent) {
  if (e.isComposing || e.keyCode === 229) return;
  void saveWorkspace();
}

function onNewFileEnter(e: KeyboardEvent) {
  if (e.isComposing || e.keyCode === 229) return;
  void createFile();
}

function pushOut(kind: "log" | "info" | "warn" | "error" | "done", args: unknown[]) {
  const text = args.map(fmtArg).join(" ");
  output.value.push({ kind, text });
  void nextTick(() => {
    if (outEl.value) outEl.value.scrollTop = outEl.value.scrollHeight;
  });
}

function fmtArg(a: unknown): string {
  if (typeof a === "string") return a;
  if (a instanceof Error) return String(a.message || a);
  try {
    return JSON.stringify(a, null, 2);
  } catch {
    return String(a);
  }
}

// --- workspace ---------------------------------------------------------------

async function refreshWorkspace(bootstrap = true) {
  workspaceLoading.value = true;
  try {
    try {
      workspaceDir.value = await api.getWorkspaceDir();
    } catch (e) {
      // This call runs on mount with no surrounding catch — an unhandled
      // rejection left the panel stuck mid-init with no error surfaced.
      workspaceDir.value = null;
      workspaceError.value = errorMessage(e);
      return;
    }
    workspaceError.value = "";
    if (!workspaceDir.value) {
      files.value = [];
      return;
    }
    try {
      files.value = await api.workspaceList();
      // First-time bootstrap: an empty workspace gets a demo script. NOT after a
      // delete — deleting the last script used to "resurrect" demo.js, select it
      // and replace whatever was in the editor, so the delete looked like it
      // never happened.
      if (!files.value.length && bootstrap) {
        await api.workspaceWrite("demo.js", DEMO_SCRIPT);
        files.value = await api.workspaceList();
        currentFile.value = "demo.js";
        script.value = DEMO_SCRIPT;
      }
    } catch (e) {
      workspaceError.value = errorMessage(e);
      files.value = [];
    }
  } finally {
    workspaceLoading.value = false;
  }
}

async function saveWorkspace() {
  const path = workspaceInput.value.trim();
  if (!path) return;
  try {
    await api.setWorkspaceDir(path);
    editingWorkspace.value = false;
    currentFile.value = null;
    script.value = "";
    await refreshWorkspace();
  } catch (e) {
    workspaceError.value = errorMessage(e);
  }
}

function startEditWorkspace() {
  editingWorkspace.value = true;
  workspaceInput.value = workspaceDir.value ?? "";
}

// --- files -------------------------------------------------------------------

async function loadFile() {
  if (!currentFile.value) return;
  // A fast A→B switch fires two reads; without this guard a slow reply for A
  // could land after B's and make the editor show A's code while the dropdown
  // says B — "save" would then write A's content into B.
  const my = ++loadSeq;
  try {
    const content = await api.workspaceRead(currentFile.value);
    if (my !== loadSeq) return;
    script.value = content;
    workspaceError.value = "";
  } catch (e) {
    if (my !== loadSeq) return;
    workspaceError.value = errorMessage(e);
  }
}

async function saveFile(flash = true) {
  if (!currentFile.value) return;
  try {
    await api.workspaceWrite(currentFile.value, script.value);
    if (flash) {
      saved.value = true;
      clearTimeout(savedTimer);
      savedTimer = window.setTimeout(() => (saved.value = false), 1200);
    }
    workspaceError.value = "";
  } catch (e) {
    workspaceError.value = errorMessage(e);
  }
}

async function createFile() {
  const normalized = normalizeNewScriptPath(newFileName.value);
  if (!normalized) {
    if (!newFileName.value.trim()) return;
    workspaceError.value = "文件名需以 .js 结尾（如 task.js），不能包含 ..、空路径段、反斜杠或绝对路径";
    return;
  }
  try {
    // Re-list right before writing so a script/external write that landed
    // after our last refresh cannot be overwritten either.
    const latest = await api.workspaceList();
    files.value = latest;
    // Creating a file used to overwrite an existing script with "// 新脚本"
    // without asking — refuse instead of destroying the old content. Compare
    // normalized paths case-insensitively (NTFS) to catch `TASK.js` / `./task.js`.
    if (!canCreateScript(normalized, latest)) {
      workspaceError.value = `文件 ${normalized} 已存在，请换一个文件名（不会覆盖已有脚本）`;
      return;
    }
    // Atomic backend create_new: immune to NTFS case aliases, `./` spellings
    // and TOCTOU between the list check above and this write.
    await api.workspaceCreateFile(normalized, "// 新脚本\n");
    showNewFile.value = false;
    newFileName.value = "";
    await refreshFilesAndSelect(normalized);
  } catch (e) {
    workspaceError.value = errorMessage(e);
  }
}

async function deleteFile() {
  if (!currentFile.value) return;
  if (files.value.find((f) => f.path === currentFile.value)?.isDir) {
    workspaceError.value = "所选目标是文件夹，不能用「删除文件」删除";
    return;
  }
  // The confirmation arms for a SPECIFIC file: a boolean used to carry the
  // armed state across file switches, so arming 🗑 on file A and then
  // clicking 🗑 on file B within the 2.5s window deleted B on the first
  // click (no confirmation for what was actually deleted).
  if (confirmDelete.value !== currentFile.value) {
    const armed = currentFile.value;
    confirmDelete.value = armed;
    clearTimeout(confirmTimer);
    confirmTimer = window.setTimeout(() => {
      if (confirmDelete.value === armed) confirmDelete.value = null;
    }, 2500);
    return;
  }
  try {
    await api.workspaceDelete(currentFile.value);
    confirmDelete.value = null;
    currentFile.value = null;
    script.value = "";
    await refreshWorkspace(false);
  } catch (e) {
    workspaceError.value = errorMessage(e);
  }
}

async function refreshFilesAndSelect(select: string | null) {
  try {
    files.value = await api.workspaceList();
    if (select) {
      currentFile.value = select;
      await loadFile();
    }
  } catch (e) {
    workspaceError.value = errorMessage(e);
  }
}

// --- run ---------------------------------------------------------------------

/** The xbr API injected into scripts. Each browser method calls the backend
 *  `script_action` command (async) and rejects once the script is stopped. */
function buildXbr(
  runId: string,
  isStopped: () => boolean,
  inFlight: Set<Promise<unknown>>
): Record<string, unknown> {
  const act = async (action: string, params: Record<string, unknown> = {}) => {
    if (isStopped()) throw new Error("脚本已停止");
    const req = api.scriptAction(action, { ...params, runId });
    inFlight.add(req);
    try {
      const result = await req;
      if (isStopped()) throw new Error("脚本已停止");
      return result;
    } catch (e) {
      throw new Error(errorMessage(e));
    } finally {
      inFlight.delete(req);
    }
  };
  return {
    // navigation & state
    navigate: (url: string, tabId?: string) => act("navigate", { url, tabId }),
    getState: (tabId?: string) => act("getState", { tabId }),
    goBack: (tabId?: string) => act("goBack", { tabId }),
    goForward: (tabId?: string) => act("goForward", { tabId }),
    reload: (tabId?: string) => act("reload", { tabId }),
    // interactions
    click: (elementId: unknown, tabId?: string) => act("click", { elementId, tabId }),
    fill: (elementId: unknown, value: string, tabId?: string) => act("fill", { elementId, value, tabId }),
    scroll: (direction?: string, tabId?: string) => act("scroll", { direction, tabId }),
    typeText: (text: string, tabId?: string) => act("typeText", { text, tabId }),
    pressKey: (key: string, tabId?: string) => act("pressKey", { key, tabId }),
    evaluate: (expression: string, tabId?: string) => act("evaluate", { expression, tabId }),
    // extraction
    extract: (tabId?: string) => act("extract", { tabId }),
    extractAll: (opts?: { selector?: string; fields?: unknown }, tabId?: string) =>
      act("extractAll", { ...opts, tabId }),
    extractTable: (selector?: string, tabId?: string) => act("extractTable", { selector, tabId }),
    extractLinks: (selector?: string, tabId?: string) => act("extractLinks", { selector, tabId }),
    getAriaSnapshot: (maxNodes?: number, tabId?: string) => act("getAriaSnapshot", { maxNodes, tabId }),
    getConsoleMessages: (opts?: { level?: string; limit?: number }, tabId?: string) =>
      act("getConsoleMessages", { ...opts, tabId }),
    getNetworkRequests: (opts?: { url?: string; status?: number; limit?: number }, tabId?: string) =>
      act("getNetworkRequests", { ...opts, tabId }),
    // waiting
    // `wait` sleeps in the webview, so it has no backend call to check the
    // stop flag on: slice it and poll, or `await xbr.wait(60000)` kept running
    // to completion after the user hit 停止.
    wait: (ms: number) =>
      new Promise<void>((resolve, reject) => {
        const end = Date.now() + Math.max(0, Number(ms) || 0);
        const tick = () => {
          if (isStopped()) {
            reject(new Error("脚本已停止"));
            return;
          }
          if (Date.now() >= end) resolve();
          else setTimeout(tick, 100);
        };
        tick();
      }),
    waitForSelector: (selector: string, opts?: { timeout?: number; state?: string }, tabId?: string) =>
      act("waitForSelector", { selector, ...opts, tabId }),
    waitForLoad: (timeout?: number, tabId?: string) => act("waitForLoad", { timeout, tabId }),
    waitForText: (text: string, timeout?: number, tabId?: string) =>
      act("waitForText", { text, timeout, tabId }),
    waitForNetworkIdle: (opts?: { timeout?: number; quietMs?: number }, tabId?: string) =>
      act("waitForNetworkIdle", { ...opts, tabId }),
    locateElement: (query: string, opts?: { by?: "text" | "role" | "selector"; limit?: number }, tabId?: string) =>
      act("locateElement", { query, ...opts, tabId }),
    // tabs
    listTabs: () => act("listTabs", {}),
    newTab: (url?: string) => act("newTab", { url }),
    switchTab: (tabId: string) => act("switchTab", { tabId }),
    closeTab: (tabId?: string) => act("closeTab", { tabId }),
    // layout & observability
    screenshot: (tabId?: string) => act("screenshot", { tabId }),
    setZoom: (factor: number, tabId?: string) => act("setZoom", { factor, tabId }),
    setViewport: (width: number, height: number, tabId?: string) => act("setViewport", { width, height, tabId }),
    setAutomation: (on: boolean) => act("setAutomation", { on }),
    // AI agent delegation
    agentTask: (task: string, opts?: { scene?: string; tabId?: string }) =>
      act("agentTask", { task, ...opts }),
    // workspace files
    readFile: (relPath: string) => api.workspaceRead(relPath),
    writeFile: (relPath: string, content: string) => api.workspaceWrite(relPath, content),
    listFiles: (relDir?: string) => api.workspaceList(relDir),
    log: (...args: unknown[]) => pushOut("log", args),
  };
}

async function run() {
  if (!workspaceDir.value || running.value) return;
  // Set the running flag BEFORE the saveFile await: the save is a real
  // backend round-trip, and a second "▶ 运行" click during it used to pass
  // the still-false `running` guard and start a parallel run.
  running.value = true;
  abortFlag.value = false;
  // Snapshot WHAT is running now: the editor stays editable during a long
  // script, and switching files overwrites `script.value` — archiving from
  // the refs in `finally` used to record the wrong code with this run's
  // output (and loadSnapshot would then restore the wrong file's content).
  const runFile = currentFile.value;
  const runCode = script.value;
  const runId = "run-" + (crypto.randomUUID ? crypto.randomUUID() : Math.random().toString(36).slice(2));
  activeRunId = runId;
  const inFlight = new Set<Promise<unknown>>();
  // Per-run stop scope: `abortFlag` alone is reset by the NEXT run, which used
  // to let a detached timer from a finished run pass the frontend check and
  // issue browser actions (the backend run tombstone refuses them as well).
  let runClosed = false;
  const isStopped = () => abortFlag.value || runClosed || activeRunId !== runId;
  try {
    if (currentFile.value) await saveFile(false);
    if (isStopped()) throw new Error("脚本已停止");
    output.value = [];
    // `AsyncFunction` = the constructor of async functions; scripts get `xbr`
    // + a sandbox console as parameters. NOTE: the Function constructor is an
    // eval sink under CSP exactly like `eval` — direct vs. indirect makes no
    // difference — so the app's `script-src` must carry `'unsafe-eval'`
    // (tauri.conf.json) or every run dies with an EvalError in a packaged
    // build. Dev mode is unaffected: the page comes from the Vite dev server,
    // which serves no CSP header.
    type AsyncFunctionCtor = new (...args: string[]) => (...args: unknown[]) => Promise<unknown>;
    const AsyncFunction = Object.getPrototypeOf(async function () {}).constructor as AsyncFunctionCtor;
    const fn = new AsyncFunction(
      "xbr",
      "console",
      "return (async () => {\n" + runCode + "\n})()"
    );
    const sandboxConsole = {
      log: (...a: unknown[]) => pushOut("log", a),
      info: (...a: unknown[]) => pushOut("info", a),
      warn: (...a: unknown[]) => pushOut("warn", a),
      error: (...a: unknown[]) => pushOut("error", a),
    };
    await fn(buildXbr(runId, isStopped, inFlight), sandboxConsole);
    if (isStopped()) pushOut("warn", ["⏹ 脚本已停止"]);
    else pushOut("done", ["✓ 脚本执行完成"]);
  } catch (e) {
    const msg = e instanceof Error ? e.message : errorMessage(e);
    if (isStopped()) pushOut("warn", ["⏹ 脚本已停止"]);
    else pushOut("error", ["✗ " + msg]);
  } finally {
    // Close this run's closures FIRST so detached promises/timers cannot
    // start fresh actions while we drain calls already dispatched.
    runClosed = true;
    if (inFlight.size > 0) {
      // Bounded grace period for in-flight IPC to settle before marking the
      // run finished on the backend; never wedges Run/Stop on a hung call.
      await Promise.race([
        Promise.allSettled([...inFlight]),
        new Promise((resolve) => setTimeout(resolve, 1500)),
      ]);
    }
    if (activeRunId === runId) activeRunId = null;
    // Always finish with THIS run's id (even on Stop / early error), turning
    // it into a backend tombstone so late detached script_action calls fail.
    try {
      await api.finishScriptRun(runId);
    } catch (e) {
      console.error("[script] finish run failed:", e);
    }
    running.value = false;
    // Archive this run into the sidebar's session history (last 200 lines of
    // output to keep the localStorage payload bounded).
    emit("run-finished", {
      file: runFile,
      code: runCode,
      output: output.value.slice(-200),
      ts: Date.now(),
    });
  }
}

function stop() {
  if (!running.value) return;
  abortFlag.value = true;
  const runId = activeRunId;
  if (runId) {
    // Backend records the cancelled runId even if its first script_action
    // has not arrived on a tokio worker yet.
    void api.cancelScriptRun(runId).catch((e) => console.error("[script] cancel failed:", e));
  }
  pushOut("warn", ["⏹ 正在停止…"]);
}

/** Load a past run from the session history: code into the editor, output
 *  replayed into the panel, and the file selected if still in the workspace.
 *  Returns a promise — the caller dispatches it right after the panel mounts,
 *  when the file list is still loading (see refreshWorkspace). */
async function loadSnapshot(snap: ScriptRunSnapshot) {
  // A file read still in flight (a switch just before opening history) must
  // not land on top of the restored code.
  loadSeq++;
  workspaceError.value = "";
  // Wait for the file list first: matching against the still-empty list
  // always failed on the first restore, and re-picking the file by hand then
  // reloaded the DISK content over the snapshot code. Programmatic selection
  // here does not fire the select's @change, so nothing reloads the editor.
  await refreshWorkspace();
  script.value = snap.code ?? "";
  output.value = snap.output ? [...snap.output] : [];
  currentFile.value =
    snap.file && files.value.some((f) => f.path === snap.file && !f.isDir) ? snap.file : null;
}

defineExpose({
  loadSnapshot,
  /** Stop a running script (used by the sidebar when the mode is switched
   *  away mid-run). */
  stop,
  /** Current editor content — used by the sidebar to summarize the session. */
  getCurrentCode: () => script.value,
});

onMounted(refreshWorkspace);

// Both UI timers are tracked so unmount can cancel them: an armed delete
// confirmation that outlives the panel would still fire into a dead component.
onBeforeUnmount(() => {
  clearTimeout(savedTimer);
  clearTimeout(confirmTimer);
  // A run outliving its panel would otherwise keep driving the browser with
  // nobody able to press Stop.
  if (running.value && activeRunId) {
    abortFlag.value = true;
    void api.cancelScriptRun(activeRunId).catch(() => {});
  }
});

// --- demo script -------------------------------------------------------------

const DEMO_SCRIPT = `// 演示脚本：导航 → 提取链接 → 截图 → 保存到工作区
// xbr.* 方法均为 async，需要 await；console.log 输出到面板。

// 1. 打开一个页面
await xbr.navigate("https://news.ycombinator.com");

// 2. 等待页面加载完成
await xbr.waitForLoad(15000);

// 3. 获取页面状态（含元素列表）
const state = await xbr.getState();
console.log("页面标题:", state.title);
console.log("URL:", state.url);

// 4. 提取所有链接
const links = await xbr.extractLinks();
console.log("共 " + links.count + " 个链接，前 5 个：");
for (const l of links.links.slice(0, 5)) {
  console.log("  - " + l.text + " → " + l.href);
}

// 5. 等待 1 秒后截图，保存到工作区
await xbr.wait(1000);
const shot = await xbr.screenshot();
await xbr.writeFile("screenshot.txt", "data:image/png;base64," + shot.image);
console.log("截图已保存到工作区 screenshot.txt");

// 6. 委托内置 Agent 完成一个任务（可选，需要已配置模型）
// const result = await xbr.agentTask("总结当前页面内容", { scene: "generic" });
// console.log("Agent 结果:", result.summary);
`;
</script>

<template>
  <div class="script-panel">
    <template v-if="workspaceDir">
      <!-- editor -->
      <textarea
        v-model="script"
        class="editor"
        spellcheck="false"
        placeholder="// 编写脚本，xbr.* 控制浏览器，console.log 输出到下方面板"
      ></textarea>

      <!-- output -->
      <div ref="outEl" class="output">
        <div v-for="(l, i) in output" :key="i" class="out-line" :class="l.kind">{{ l.text }}</div>
        <div v-if="!output.length" class="out-empty">运行脚本后在此显示输出…</div>
      </div>
    </template>

    <div v-else-if="workspaceLoading" class="ws-guide">正在加载工作区…</div>

    <div v-else class="ws-guide">
      设置一个工作区目录后，可在此编写并运行脚本控制浏览器：<br />
      导航、点击、填表、提取、截图、多标签页、委托 Agent 等。<br /><br />
      在下方输入目录路径（需已存在）并点击「保存」。
    </div>

    <!-- All controls live at the bottom, stacked toward the composer:
         workspace row → file row → picker/actions bar. -->
    <div class="ws-row">
      <span class="ws-label">
        <svg viewBox="0 0 16 16" width="12" height="12" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linejoin="round">
          <path d="M2.5 4.2a1 1 0 0 1 1-1h3l1.2 1.6h3.8a1 1 0 0 1 1 1v6a1 1 0 0 1-1 1h-8a1 1 0 0 1-1-1z" />
        </svg>
        工作区
      </span>
      <template v-if="workspaceDir && !editingWorkspace">
        <span class="ws-path" :title="workspaceDir">{{ shortPath }}</span>
        <button class="mini" @click="startEditWorkspace" title="更改工作区">更改</button>
        <button class="mini" @click="refreshWorkspace()" title="刷新">
          <svg viewBox="0 0 16 16" width="11" height="11" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round">
            <path d="M13.5 8a5.5 5.5 0 1 1-1.62-3.9" />
            <path d="M13.65 2.3v3.2h-3.2" />
          </svg>
        </button>
      </template>
      <template v-else>
        <input
          v-model="workspaceInput"
          class="ws-input"
          placeholder="输入文件夹路径，如 D:\scripts"
          @keydown.enter="onWorkspaceEnter"
        />
        <button class="mini primary" @click="saveWorkspace">保存</button>
        <button v-if="workspaceDir" class="mini" @click="editingWorkspace = false">取消</button>
      </template>
    </div>
    <p v-if="workspaceError" class="ws-error">{{ workspaceError }}</p>

    <div v-if="workspaceDir" class="file-row">
      <select v-model="currentFile" class="file-select" @change="loadFile">
        <option value="" disabled>选择文件…</option>
        <option v-for="f in selectableFiles" :key="f.path" :value="f.path">
          {{ f.path }}
        </option>
      </select>
      <input
        v-if="showNewFile"
        v-model="newFileName"
        class="ws-input new-file"
        placeholder="task.js"
        @keydown.enter="onNewFileEnter"
      />
        <button class="mini" :title="showNewFile ? '取消' : '新建脚本'" @click="showNewFile = !showNewFile">
          <svg v-if="showNewFile" viewBox="0 0 16 16" width="11" height="11" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round">
            <path d="M4 4l8 8M12 4l-8 8" />
          </svg>
          <svg v-else viewBox="0 0 16 16" width="11" height="11" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round">
            <path d="M8 3v10M3 8h10" />
          </svg>
        </button>
        <button class="mini danger" :disabled="!currentFile" @click="deleteFile" title="删除文件">
          <span v-if="confirmDelete === currentFile">确认？</span>
          <svg v-else viewBox="0 0 16 16" width="11" height="11" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round">
            <path d="M3 4.5h10M6.5 4.5V3.2c0-.4.3-.7.7-.7h1.6c.4 0 .7.3.7.7v1.3M5 4.5l.5 8c0 .55.45 1 1 1h3c.55 0 1-.45 1-1l.5-8" />
          </svg>
        </button>
    </div>

    <!-- Bottom composer bar, mirroring the ask-mode input box: mode/model
         picker (injected via slot) bottom-left, run/stop/save bottom-right.
         Rendered unconditionally so the mode switcher is reachable even
         without a workspace. Wraps to two lines on the default sidebar
         width, one line when widened. -->
    <div class="bottom-bar">
      <div class="picker-bar">
        <slot name="picker" />
      </div>
      <div class="actions">
        <button class="btn run" :disabled="running || !workspaceDir" @click="run">
          <svg viewBox="0 0 16 16" width="10" height="10" fill="currentColor">
            <path d="M5 3.2v9.6L13 8z" />
          </svg>
          {{ running ? "运行中…" : "运行" }}
        </button>
        <button class="btn stop" :disabled="!running" @click="stop">
          <svg viewBox="0 0 16 16" width="10" height="10" fill="currentColor">
            <rect x="3.5" y="3.5" width="9" height="9" rx="1.5" />
          </svg>
          停止
        </button>
        <button class="btn" :disabled="!currentFile" @click="saveFile()">
          <svg viewBox="0 0 16 16" width="11" height="11" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linejoin="round">
            <path d="M3.5 3.5h7l2 2v7h-9z" />
            <path d="M5.5 3.5v2.6h5V3.5" />
            <path d="M5.5 12.5V9h5v3.5" />
          </svg>
          保存
        </button>
        <span v-if="saved" class="saved">已保存 ✓</span>
      </div>
    </div>
  </div>
</template>

<style scoped>
.script-panel {
  display: flex;
  flex-direction: column;
  height: 100%;
  min-height: 0;
  padding: 8px;
  gap: 6px;
  box-sizing: border-box;
}
/* Bottom composer bar: picker left, actions right. On the default sidebar
   width the two groups don't fit one line — flex-wrap drops the actions to a
   second right-aligned row; a widened sidebar gets the single-line form. */
.bottom-bar {
  flex: 0 0 auto;
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 6px 8px;
}
/* Mode/model picker row (injected via the picker slot): one compact line so
   the model dropdown follows the mode dropdown instead of becoming a second
   full-width row. */
.picker-bar {
  flex: 0 1 auto;
  min-width: 0;
  display: flex;
  align-items: center;
  gap: 6px;
}
/* The model dropdown grows by default (ModeModelPicker targets the ask/agent
   toolbars); here it must stay compact — right after the mode picker, content
   width, long model names truncated. */
.picker-bar :deep(.model-dd) {
  flex: 0 1 auto;
  min-width: 0;
  max-width: 150px;
}
.ws-row {
  display: flex;
  align-items: center;
  gap: 6px;
  font-size: 11px;
  flex: 0 0 auto;
}
.ws-label {
  display: inline-flex;
  align-items: center;
  gap: 4px;
  color: var(--text-dim);
  white-space: nowrap;
}
.ws-path {
  color: var(--text);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  flex: 1 1 auto;
  min-width: 0;
}
.ws-input {
  flex: 1 1 auto;
  min-width: 0;
  background-color: var(--chrome-bg-2);
  border: 1px solid var(--border);
  color: var(--text);
  border-radius: var(--radius);
  padding: 4px 7px;
  font-size: 11px;
  outline: none;
  transition: border-color var(--dur-fast), box-shadow var(--dur-fast);
}
.ws-input:focus {
  border-color: var(--accent);
  box-shadow: 0 0 0 3px var(--accent-dim);
}
.ws-error {
  margin: 0;
  font-size: 11px;
  color: var(--danger);
  flex: 0 0 auto;
}
.ws-guide {
  flex: 1 1 auto;
  font-size: 11.5px;
  line-height: 1.7;
  color: var(--text-dim);
  padding: 12px 4px;
}
.mini {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  gap: 4px;
  background: var(--chrome-bg-2);
  border: 1px solid var(--border);
  color: var(--text-dim);
  border-radius: var(--radius);
  padding: 2px 7px;
  font-size: 11px;
  cursor: pointer;
  flex: 0 0 auto;
}
.mini:hover {
  color: var(--text);
  border-color: var(--accent);
}
.mini.primary {
  background: var(--accent);
  border-color: var(--accent);
  color: var(--accent-ink);
  font-weight: 600;
}
.mini.danger {
  color: var(--danger);
}
.mini.danger:hover {
  border-color: var(--danger);
}
.file-row {
  display: flex;
  align-items: center;
  gap: 5px;
  flex: 0 0 auto;
}
.file-select {
  flex: 1 1 auto;
  min-width: 0;
  background-color: var(--chrome-bg-2);
  border: 1px solid var(--border);
  color: var(--text);
  border-radius: var(--radius);
  padding: 3px 24px 3px 6px;
  font-size: 11px;
  outline: none;
}
.new-file {
  flex: 1 1 auto;
}
.editor {
  flex: 1 1 auto;
  min-height: 120px;
  resize: none;
  background-color: var(--chrome-bg-2);
  border: 1px solid var(--border);
  border-radius: var(--radius);
  color: var(--text);
  padding: 8px 10px;
  font-family: var(--font-mono);
  font-size: 11.5px;
  line-height: 1.55;
  outline: none;
  tab-size: 2;
  caret-color: var(--accent);
  transition: border-color var(--dur-fast), box-shadow var(--dur-fast);
  white-space: pre;
}
.editor:focus {
  border-color: var(--accent);
}
.actions {
  display: flex;
  align-items: center;
  gap: 6px;
  flex: 0 0 auto;
  margin-left: auto;
}
.btn {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  gap: 5px;
  background: var(--chrome-bg-2);
  border: 1px solid var(--border);
  color: var(--text);
  border-radius: var(--radius);
  padding: 3px 10px;
  font-size: 11px;
  cursor: pointer;
}
.btn:hover:not(:disabled) {
  border-color: var(--accent);
}
.btn.run {
  background: var(--accent);
  border-color: var(--accent);
  color: var(--accent-ink);
  font-weight: 600;
}
.btn.stop {
  color: var(--danger);
  border-color: rgba(var(--danger-rgb) / 0.4);
}
.btn:disabled {
  opacity: 0.5;
  cursor: default;
}
.saved {
  font-size: 11px;
  color: var(--success);
}
.output {
  flex: 0 0 auto;
  max-height: 150px;
  min-height: 48px;
  overflow-y: auto;
  background: rgba(0, 0, 0, 0.35);
  border: 1px solid var(--border);
  border-radius: var(--radius);
  padding: 7px 10px;
  font-family: var(--font-mono);
  font-size: 11.5px;
  line-height: 1.6;
}
.out-line {
  white-space: pre-wrap;
  word-break: break-all;
  color: var(--text-dim);
}
.out-line.log {
  color: var(--text-dim);
}
.out-line.info {
  color: var(--text-dim);
}
.out-line.warn {
  color: var(--warn);
}
.out-line.error {
  color: var(--danger);
}
.out-line.done {
  color: var(--success);
}
.out-empty {
  color: var(--text-faint);
}
</style>
