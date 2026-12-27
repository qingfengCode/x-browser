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
// the browser. Each run executes inside a disposable ES-module Blob Web Worker
// (no DOM, no Tauri IPC internals, hard-killable by terminate()) and reaches
// the browser only through host-mediated, whitelisted xbr RPC calls.

import { computed, nextTick, onBeforeUnmount, onMounted, ref } from "vue";
import { errorMessage } from "../../lib/errors";
import {
  ScriptStoppedError,
  ScriptTimeoutError,
  startScriptWorkerSession,
  type ScriptWorkerSession,
} from "../../lib/scriptRunner";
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

type OutputKind = "log" | "info" | "warn" | "error" | "done";
interface OutputLine {
  kind: OutputKind;
  text: string;
}

// Panel & archive budgets (M54): bound DOM rows, total live characters and
// archive byte size so a noisy run can never freeze the sidebar or evict chat
// history from localStorage.
const MAX_PANEL_LINES = 2_000;
const MAX_PANEL_LINE_CHARS = 1_000;
const MAX_PANEL_TOTAL_CHARS = 512_000;
const MAX_RUN_BUFFER_CHARS = 128_000;
const MAX_ARCHIVE_OUTPUT_CHARS = 64_000;
const MAX_ARCHIVE_CODE_CHARS = 256_000;
const MAX_ARCHIVE_LINE_CHARS = 8_192;

const output = ref<OutputLine[]>([]);
let panelOutputChars = 0;
let scrollScheduled = false;
// Incremented whenever the visible output is replaced by a history snapshot or
// the panel unmounts — running scripts capture the epoch they started in and
// never write into (or archive over) a superseded view (M53).
let viewEpoch = 0;
const running = ref(false);
// Per-run lifecycle handle: `cancelled` covers Stop pressed during saveFile
// (before the Worker exists); once started, `session` owns Worker termination
// and backend cancel/finish calls keyed by this exact runId. `superseded`
// marks a run replaced by loadSnapshot / unmount so it never emits run-finished.
let activeRun: {
  runId: string;
  cancelled: boolean;
  superseded: boolean;
  session: ScriptWorkerSession | null;
} | null = null;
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

function scheduleScroll() {
  if (scrollScheduled) return;
  scrollScheduled = true;
  void nextTick(() => {
    scrollScheduled = false;
    if (outEl.value) outEl.value.scrollTop = outEl.value.scrollHeight;
  });
}

function appendPanelLine(kind: OutputKind, rawText: string) {
  const text =
    rawText.length > MAX_PANEL_LINE_CHARS
      ? rawText.slice(0, MAX_PANEL_LINE_CHARS - 1) + "…"
      : rawText;
  output.value.push({ kind, text });
  panelOutputChars += text.length;
  if (output.value.length > MAX_PANEL_LINES || panelOutputChars > MAX_PANEL_TOTAL_CHARS) {
    let drop = 0;
    let droppedChars = 0;
    while (
      drop < output.value.length - 1 &&
      (output.value.length - drop > MAX_PANEL_LINES ||
        panelOutputChars - droppedChars > MAX_PANEL_TOTAL_CHARS)
    ) {
      droppedChars += output.value[drop].text.length;
      drop++;
    }
    if (drop > 0) {
      output.value.splice(0, drop);
      panelOutputChars = Math.max(0, panelOutputChars - droppedChars);
    }
  }
  scheduleScroll();
}

function pushText(kind: OutputKind, text: string) {
  appendPanelLine(kind, text);
}

function buildArchiveOutput(lines: OutputLine[]): OutputLine[] {
  const out: OutputLine[] = [];
  let total = 0;
  for (let i = lines.length - 1; i >= 0; i--) {
    const lineText = lines[i].text;
    const capped =
      lineText.length > MAX_ARCHIVE_LINE_CHARS
        ? lineText.slice(0, MAX_ARCHIVE_LINE_CHARS)
        : lineText;
    if (total + capped.length > MAX_ARCHIVE_OUTPUT_CHARS) {
      if (out.length === 0 && capped.length > 0) {
        out.unshift({
          kind: lines[i].kind,
          text: capped.slice(capped.length - MAX_ARCHIVE_OUTPUT_CHARS),
        });
      }
      break;
    }
    out.unshift({ kind: lines[i].kind, text: capped });
    total += capped.length;
  }
  return out;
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
        // Overwriting editor state invalidates any in-flight loadFile (M52).
        loadSeq++;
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
  // Invalidate in-flight reads from the old workspace BEFORE awaiting the
  // switch so a late workspaceRead can never overwrite the new workspace's
  // editor content (M52).
  const seqBefore = loadSeq;
  loadSeq++;
  try {
    await api.setWorkspaceDir(path);
    editingWorkspace.value = false;
    currentFile.value = null;
    script.value = "";
    await refreshWorkspace();
  } catch (e) {
    const msg = errorMessage(e);
    workspaceError.value = msg;
    // The switch failed, so the old workspace and selected file are still
    // active. Our pre-await invalidation dropped any in-flight read of that
    // file; reload it so editor content matches the dropdown again.
    if (currentFile.value && loadSeq === seqBefore + 1) {
      await loadFile();
      workspaceError.value = msg;
    }
  }
}

function startEditWorkspace() {
  editingWorkspace.value = true;
  workspaceInput.value = workspaceDir.value ?? "";
}

// --- files -------------------------------------------------------------------

async function loadFile() {
  const requested = currentFile.value;
  if (!requested) return;
  // A fast A→B switch fires two reads; without this guard a slow reply for A
  // could land after B's and make the editor show A's code while the dropdown
  // says B — "save" would then write A's content into B.
  const my = ++loadSeq;
  try {
    const content = await api.workspaceRead(requested);
    if (my !== loadSeq || currentFile.value !== requested) return;
    script.value = content;
    workspaceError.value = "";
  } catch (e) {
    if (my !== loadSeq || currentFile.value !== requested) return;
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
  const seqBefore = loadSeq;
  try {
    // Invalidate pending reads of this file before deletion and again right
    // before clearing editor state so no reply resurrects a deleted script (M52).
    loadSeq++;
    await api.workspaceDelete(currentFile.value);
    loadSeq++;
    confirmDelete.value = null;
    currentFile.value = null;
    script.value = "";
    await refreshWorkspace(false);
  } catch (e) {
    const msg = errorMessage(e);
    workspaceError.value = msg;
    // Delete failed: the file still exists and any in-flight read invalidated
    // above must not leave the dropdown and editor content mismatched.
    if (currentFile.value && loadSeq === seqBefore + 1) {
      await loadFile();
      workspaceError.value = msg;
    }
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

async function run() {
  if (!workspaceDir.value || running.value) return;
  // Set the running flag BEFORE the saveFile await: a second click during the
  // save round-trip must not start a parallel run.
  running.value = true;
  output.value = [];
  panelOutputChars = 0;
  // Snapshot WHAT is running: the editor stays editable during a long run.
  const runFile = currentFile.value;
  const runCode = script.value;
  const epochAtStart = viewEpoch;
  const runId =
    "run-" +
    (typeof crypto !== "undefined" && typeof crypto.randomUUID === "function"
      ? crypto.randomUUID()
      : Math.random().toString(36).slice(2) + Date.now().toString(36));
  const state: {
    runId: string;
    cancelled: boolean;
    superseded: boolean;
    session: ScriptWorkerSession | null;
  } = {
    runId,
    cancelled: false,
    superseded: false,
    session: null,
  };
  activeRun = state;
  const isStopped = () => state.cancelled || state.superseded || activeRun !== state;
  // Per-run log buffer for archiving (M53): archive NEVER reads shared
  // `output.value` (which a restored history snapshot may have replaced).
  // Bounded locally so a long run's archive buffer cannot grow without limit.
  const runOutput: OutputLine[] = [];
  let runOutputChars = 0;
  const canMirror = () =>
    activeRun === state && viewEpoch === epochAtStart && !state.superseded;
  const pushRunLog = (kind: OutputKind, text: string) => {
    const raw = typeof text === "string" ? text : String(text ?? "");
    runOutput.push({ kind, text: raw });
    runOutputChars += raw.length;
    if (runOutputChars > MAX_RUN_BUFFER_CHARS && runOutput.length > 1) {
      let drop = 0;
      let droppedChars = 0;
      while (drop < runOutput.length - 1 && runOutputChars - droppedChars > MAX_RUN_BUFFER_CHARS) {
        droppedChars += runOutput[drop].text.length;
        drop++;
      }
      if (drop > 0) {
        runOutput.splice(0, drop);
        runOutputChars = Math.max(0, runOutputChars - droppedChars);
      }
    }
    if (canMirror()) appendPanelLine(kind, raw);
  };
  try {
    if (currentFile.value) await saveFile(false);
    if (isStopped()) {
      pushRunLog("warn", "⏹ 脚本已停止");
      return;
    }
    state.session = startScriptWorkerSession(runCode, {
      runId,
      io: {
        scriptAction: api.scriptAction,
        workspaceRead: api.workspaceRead,
        workspaceWrite: api.workspaceWrite,
        workspaceList: api.workspaceList,
        cancelScriptRun: api.cancelScriptRun,
        finishScriptRun: api.finishScriptRun,
      },
      onLog: (level, text) => pushRunLog(level, text),
    });
    await state.session.done;
    if (isStopped()) pushRunLog("warn", "⏹ 脚本已停止");
    else pushRunLog("done", "✓ 脚本执行完成");
  } catch (e) {
    if (isStopped() || e instanceof ScriptStoppedError) {
      pushRunLog("warn", "⏹ 脚本已停止");
    } else if (e instanceof ScriptTimeoutError) {
      pushRunLog("error", "✗ " + e.message);
    } else {
      const msg = e instanceof Error ? e.message : errorMessage(e);
      pushRunLog("error", "✗ " + msg);
    }
  } finally {
    // Worker sessions run cancel/finish inside closeSession before `done`
    // settles. Runs cancelled/failed BEFORE a Worker existed still get a
    // backend tombstone here (cancelScriptRun was already sent by stop()).
    if (!state.session) {
      try {
        await api.finishScriptRun(runId);
      } catch (e) {
        console.error("[script] finish run failed:", e);
      }
    }
    if (activeRun === state) {
      activeRun = null;
      running.value = false;
    }
    // Archive only if this run was NOT superseded by loadSnapshot / unmount
    // (M53). Manual Stop still archives its own code + own partial runOutput.
    // Payloads are byte-budgeted, not merely line-counted (M54).
    if (!state.superseded && viewEpoch === epochAtStart) {
      emit("run-finished", {
        file: runFile,
        code: runCode.length > MAX_ARCHIVE_CODE_CHARS ? runCode.slice(0, MAX_ARCHIVE_CODE_CHARS) : runCode,
        output: buildArchiveOutput(runOutput),
        ts: Date.now(),
      });
    }
  }
}

function stopActiveRun(announce: boolean) {
  const r = activeRun;
  if (!r || r.cancelled) return;
  r.cancelled = true;
  if (r.session) {
    // Hard terminate Worker + reject pending RPC + cancel/finish backend run.
    r.session.stop();
  } else {
    // Stop pressed during saveFile, before Worker creation: record the
    // backend tombstone now so a delayed start can never act.
    void api.cancelScriptRun(r.runId).catch((e) => console.error("[script] cancel failed:", e));
  }
  if (announce) pushText("warn", "⏹ 正在停止…");
}

function stop() {
  if (!running.value) return;
  stopActiveRun(true);
}

/** Load a past run from the session history: code into the editor, output
 *  replayed into the panel, and the file selected if still in the workspace.
 *  Returns a promise — the caller dispatches it right after the panel mounts,
 *  when the file list is still loading (see refreshWorkspace). */
async function loadSnapshot(snap: ScriptRunSnapshot) {
  // A file read still in flight (a switch just before opening history) must
  // not land on top of the restored code.
  loadSeq++;
  // Supersede any previous run's view before stopping it: its late output,
  // "脚本已停止" lines and run-finished emission must not touch snapshot B (M53).
  viewEpoch++;
  workspaceError.value = "";
  if (activeRun) activeRun.superseded = true;
  stopActiveRun(false);
  // Wait for the file list first: matching against the still-empty list
  // always failed on the first restore, and re-picking the file by hand then
  // reloaded the DISK content over the snapshot code. Programmatic selection
  // here does not fire the select's @change, so nothing reloads the editor.
  await refreshWorkspace();
  script.value = snap.code ?? "";
  const restored = snap.output
    ? snap.output.slice(-MAX_PANEL_LINES).map((l) => ({
        kind: l.kind,
        text: l.text.length > MAX_PANEL_LINE_CHARS ? l.text.slice(0, MAX_PANEL_LINE_CHARS) : l.text,
      }))
    : [];
  output.value = restored;
  panelOutputChars = restored.reduce((sum, l) => sum + l.text.length, 0);
  scheduleScroll();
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
  // nobody able to press Stop. Terminate its Worker immediately and mark it
  // superseded so its late finally never emits run-finished.
  viewEpoch++;
  if (activeRun) activeRun.superseded = true;
  stopActiveRun(false);
});

// --- demo script -------------------------------------------------------------

const DEMO_SCRIPT = `// 演示脚本：导航 → 提取链接 → 截图 → 保存到工作区
// 脚本在一次性隔离 Web Worker 中运行，xbr.* 通过白名单调用浏览器；均为 async，需要 await。
// xbr.evaluate(code) 在目标页面执行：单表达式直接返回值，多语句须显式 return；
// 跨多次 evaluate 调用保留页面数据请写 window.x（不要用局部 var）。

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
        placeholder="// 隔离 Worker 中运行，xbr.* 控制浏览器，console.log 输出到面板。xbr.evaluate 多语句用 return，跨调用共享页面变量用 window.x"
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
      导航、点击、填表、提取、截图、多标签页、委托 Agent 等。<br />
      脚本在隔离 Worker 中执行；xbr.evaluate 单表达式直接返回，多语句请用 return，跨调用共享页面数据用 window.x。<br /><br />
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
        <button class="btn run" :disabled="running || !workspaceDir" title="在隔离 Worker 中运行；xbr.evaluate 多语句用 return，跨调用状态用 window.x" @click="run">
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
