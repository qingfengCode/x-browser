<script setup lang="ts">
// Script panel: write JS scripts in a workspace folder and run them against
// the browser. Scripts execute in this webview's own JS engine (no Node
// needed) with an injected `xbr` object whose methods drive the browser via
// the `script_action` backend command — the same logic the MCP server uses.

import { computed, nextTick, onMounted, ref } from "vue";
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
const editingWorkspace = ref(false);
const workspaceInput = ref("");
const workspaceError = ref("");

const files = ref<WorkspaceEntry[]>([]);
const currentFile = ref<string | null>(null);
const script = ref("");
const saved = ref(false);
const showNewFile = ref(false);
const newFileName = ref("");
const confirmDelete = ref(false);

const output = ref<{ kind: "log" | "info" | "warn" | "error" | "done"; text: string }[]>([]);
const running = ref(false);
const abortFlag = ref(false);
const outEl = ref<HTMLElement | null>(null);

const shortPath = computed(() => {
  const p = workspaceDir.value;
  if (!p) return "";
  return p.length > 34 ? "…" + p.slice(-33) : p;
});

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

async function refreshWorkspace() {
  workspaceDir.value = await api.getWorkspaceDir();
  workspaceError.value = "";
  if (!workspaceDir.value) {
    files.value = [];
    return;
  }
  try {
    files.value = await api.workspaceList();
    // First-time bootstrap: an empty workspace gets a demo script.
    if (!files.value.length) {
      await api.workspaceWrite("demo.js", DEMO_SCRIPT);
      files.value = await api.workspaceList();
      currentFile.value = "demo.js";
      script.value = DEMO_SCRIPT;
    }
  } catch (e) {
    workspaceError.value = String(e);
    files.value = [];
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
    workspaceError.value = String(e);
  }
}

function startEditWorkspace() {
  editingWorkspace.value = true;
  workspaceInput.value = workspaceDir.value ?? "";
}

// --- files -------------------------------------------------------------------

async function loadFile() {
  if (!currentFile.value) return;
  try {
    script.value = await api.workspaceRead(currentFile.value);
    workspaceError.value = "";
  } catch (e) {
    workspaceError.value = String(e);
  }
}

async function saveFile(flash = true) {
  if (!currentFile.value) return;
  try {
    await api.workspaceWrite(currentFile.value, script.value);
    if (flash) {
      saved.value = true;
      setTimeout(() => (saved.value = false), 1200);
    }
    workspaceError.value = "";
  } catch (e) {
    workspaceError.value = String(e);
  }
}

async function createFile() {
  const name = newFileName.value.trim();
  if (!name) return;
  if (!/^[\w./-]+\.js$/.test(name)) {
    workspaceError.value = "文件名需以 .js 结尾，如 task.js";
    return;
  }
  await api.workspaceWrite(name, "// 新脚本\n");
  showNewFile.value = false;
  newFileName.value = "";
  await refreshFilesAndSelect(name);
}

async function deleteFile() {
  if (!currentFile.value) return;
  if (!confirmDelete.value) {
    confirmDelete.value = true;
    setTimeout(() => (confirmDelete.value = false), 2500);
    return;
  }
  await api.workspaceDelete(currentFile.value);
  confirmDelete.value = false;
  currentFile.value = null;
  script.value = "";
  await refreshWorkspace();
}

async function refreshFilesAndSelect(select: string | null) {
  files.value = await api.workspaceList();
  if (select) {
    currentFile.value = select;
    await loadFile();
  }
}

// --- run ---------------------------------------------------------------------

/** The xbr API injected into scripts. Each browser method calls the backend
 *  `script_action` command (async) and rejects once the script is stopped. */
function buildXbr(): Record<string, unknown> {
  const act = async (action: string, params: Record<string, unknown> = {}) => {
    if (abortFlag.value) throw new Error("脚本已停止");
    try {
      return await api.scriptAction(action, params);
    } catch (e) {
      throw new Error(String(e));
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
    wait: (ms: number) => new Promise((r) => setTimeout(r, ms)),
    waitForSelector: (selector: string, opts?: { timeout?: number; state?: string }, tabId?: string) =>
      act("waitForSelector", { selector, ...opts, tabId }),
    waitForLoad: (timeout?: number, tabId?: string) => act("waitForLoad", { timeout, tabId }),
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
  if (currentFile.value) await saveFile(false);
  output.value = [];
  running.value = true;
  abortFlag.value = false;
  try {
    // `AsyncFunction` = the constructor of async functions (avoids CSP-irrelevant
    // direct eval); scripts get `xbr` + a sandbox console as parameters.
    type AsyncFunctionCtor = new (...args: string[]) => (...args: unknown[]) => Promise<unknown>;
    const AsyncFunction = Object.getPrototypeOf(async function () {}).constructor as AsyncFunctionCtor;
    const fn = new AsyncFunction(
      "xbr",
      "console",
      "return (async () => {\n" + script.value + "\n})()"
    );
    const sandboxConsole = {
      log: (...a: unknown[]) => pushOut("log", a),
      info: (...a: unknown[]) => pushOut("info", a),
      warn: (...a: unknown[]) => pushOut("warn", a),
      error: (...a: unknown[]) => pushOut("error", a),
    };
    await fn(buildXbr(), sandboxConsole);
    pushOut("done", ["✓ 脚本执行完成"]);
  } catch (e) {
    const msg = e instanceof Error ? e.message : String(e);
    pushOut("error", ["✗ " + msg]);
  } finally {
    running.value = false;
    // Archive this run into the sidebar's session history (last 200 lines of
    // output to keep the localStorage payload bounded).
    emit("run-finished", {
      file: currentFile.value,
      code: script.value,
      output: output.value.slice(-200),
      ts: Date.now(),
    });
  }
}

function stop() {
  abortFlag.value = true;
  pushOut("warn", ["⏹ 正在停止（等待当前步骤结束）…"]);
}

/** Load a past run from the session history: code into the editor, output
 *  replayed into the panel, and the file selected if still in the workspace. */
function loadSnapshot(snap: ScriptRunSnapshot) {
  script.value = snap.code ?? "";
  output.value = snap.output ? [...snap.output] : [];
  workspaceError.value = "";
  if (snap.file && files.value.some((f) => f.path === snap.file)) {
    currentFile.value = snap.file;
  } else {
    currentFile.value = null;
  }
}

defineExpose({
  loadSnapshot,
  /** Current editor content — used by the sidebar to summarize the session. */
  getCurrentCode: () => script.value,
});

onMounted(refreshWorkspace);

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
    <!-- Mode picker injected by the sidebar (lets the user switch modes). Held
         in a row wrapper: this panel is a column flex layout, so the two
         dropdowns must sit side by side on one compact line — directly as
         children they each stretch to a full-width row. -->
    <div class="picker-bar">
      <slot name="picker" />
    </div>
    <!-- workspace row -->
    <div class="ws-row">
      <span class="ws-label">📁 工作区</span>
      <template v-if="workspaceDir && !editingWorkspace">
        <span class="ws-path" :title="workspaceDir">{{ shortPath }}</span>
        <button class="mini" @click="startEditWorkspace" title="更改工作区">更改</button>
        <button class="mini" @click="refreshWorkspace" title="刷新">⟳</button>
      </template>
      <template v-else>
        <input
          v-model="workspaceInput"
          class="ws-input"
          placeholder="输入文件夹路径，如 D:\scripts"
          @keydown.enter="saveWorkspace"
        />
        <button class="mini primary" @click="saveWorkspace">保存</button>
        <button v-if="workspaceDir" class="mini" @click="editingWorkspace = false">取消</button>
      </template>
    </div>
    <p v-if="workspaceError" class="ws-error">{{ workspaceError }}</p>

    <template v-if="workspaceDir">
      <!-- file row -->
      <div class="file-row">
        <select v-model="currentFile" class="file-select" @change="loadFile">
          <option value="" disabled>选择文件…</option>
          <option v-for="f in files" :key="f.path" :value="f.path">
            {{ f.isDir ? "📁 " : "📄 " }}{{ f.path }}{{ f.isDir ? "/" : "" }}
          </option>
        </select>
        <input
          v-if="showNewFile"
          v-model="newFileName"
          class="ws-input new-file"
          placeholder="task.js"
          @keydown.enter="createFile"
        />
        <button class="mini" :title="showNewFile ? '取消' : '新建脚本'" @click="showNewFile = !showNewFile">
          {{ showNewFile ? "✕" : "＋" }}
        </button>
        <button class="mini danger" :disabled="!currentFile" @click="deleteFile" title="删除文件">
          {{ confirmDelete ? "确认？" : "🗑" }}
        </button>
      </div>

      <!-- editor -->
      <textarea
        v-model="script"
        class="editor"
        spellcheck="false"
        placeholder="// 编写脚本，xbr.* 控制浏览器，console.log 输出到下方面板"
      ></textarea>

      <!-- actions -->
      <div class="actions">
        <button class="btn run" :disabled="running" @click="run">{{ running ? "运行中…" : "▶ 运行" }}</button>
        <button class="btn stop" :disabled="!running" @click="stop">⏹ 停止</button>
        <button class="btn" :disabled="!currentFile" @click="saveFile()">💾 保存</button>
        <span v-if="saved" class="saved">已保存 ✓</span>
      </div>

      <!-- output -->
      <div ref="outEl" class="output">
        <div v-for="(l, i) in output" :key="i" class="out-line" :class="l.kind">{{ l.text }}</div>
        <div v-if="!output.length" class="out-empty">运行脚本后在此显示输出…</div>
      </div>
    </template>

    <div v-else class="ws-guide">
      设置一个工作区目录后，可在此编写并运行脚本控制浏览器：<br />
      导航、点击、填表、提取、截图、多标签页、委托 Agent 等。<br /><br />
      在上方输入目录路径（需已存在）并点击「保存」。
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
/* Mode/model picker row (injected via the picker slot): one compact line so
   the model dropdown follows the mode dropdown instead of becoming a second
   full-width row. */
.picker-bar {
  flex: 0 0 auto;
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
  background: var(--chrome-bg-2);
  border: 1px solid var(--border);
  color: var(--text);
  border-radius: var(--radius);
  padding: 3px 6px;
  font-size: 11px;
  outline: none;
}
.ws-input:focus {
  border-color: var(--accent);
}
.ws-error {
  margin: 0;
  font-size: 10.5px;
  color: #e06c6c;
  flex: 0 0 auto;
}
.ws-guide {
  font-size: 11.5px;
  line-height: 1.7;
  color: var(--text-dim);
  padding: 12px 4px;
}
.mini {
  background: var(--chrome-bg-2);
  border: 1px solid var(--border);
  color: var(--text-dim);
  border-radius: var(--radius);
  padding: 2px 7px;
  font-size: 10.5px;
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
  color: #14161a;
  font-weight: 600;
}
.mini.danger {
  color: #e06c6c;
}
.mini.danger:hover {
  border-color: #e06c6c;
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
  background: var(--chrome-bg-2);
  border: 1px solid var(--border);
  color: var(--text);
  border-radius: var(--radius);
  padding: 3px 4px;
  font-size: 10.5px;
  outline: none;
}
.new-file {
  flex: 1 1 auto;
}
.editor {
  flex: 1 1 auto;
  min-height: 120px;
  resize: none;
  background: var(--chrome-bg-2);
  border: 1px solid var(--border);
  border-radius: var(--radius);
  color: var(--text);
  padding: 8px;
  font-family: ui-monospace, Consolas, "Courier New", monospace;
  font-size: 11.5px;
  line-height: 1.55;
  outline: none;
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
}
.btn {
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
  color: #14161a;
  font-weight: 600;
}
.btn.stop {
  color: #e06c6c;
  border-color: rgba(224, 108, 108, 0.4);
}
.btn:disabled {
  opacity: 0.5;
  cursor: default;
}
.saved {
  font-size: 10.5px;
  color: #8bd88b;
}
.output {
  flex: 0 0 auto;
  max-height: 150px;
  min-height: 48px;
  overflow-y: auto;
  background: rgba(0, 0, 0, 0.35);
  border: 1px solid var(--border);
  border-radius: var(--radius);
  padding: 6px 8px;
  font-family: ui-monospace, Consolas, monospace;
  font-size: 10.5px;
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
  color: #d9a05b;
}
.out-line.error {
  color: #e06c6c;
}
.out-line.done {
  color: #8bd88b;
}
.out-empty {
  color: var(--text-faint);
}
</style>
