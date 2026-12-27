<script setup lang="ts">
// Shared runner that drives the scene-aware agent and visualizes its progress.
// Each scene panel emits a task; this component runs runAgentTask(scene) and
// shows steps/actions/screenshots. The result is persisted as a Job by the
// backend engine on every exit path, so UI / MCP / script runs all land in
// the history view. While another entry point (MCP, script) is running, this
// panel also shows that run's live steps ("外部任务").

import { computed, inject, onBeforeUnmount, ref, watch } from "vue";
import { convertFileSrc } from "@tauri-apps/api/core";
import * as api from "../lib/tauri";
import { errorMessage, friendlyError } from "../lib/errors";
import { OpenSettingsKey } from "../lib/injection-keys";
import { isGlobalDialogTask } from "../lib/mcpDialog";
import { useAgentDialogs } from "../composables/useAgentDialogs";
import { useAgentStore } from "../stores/agent";
import { useSettingsStore } from "../stores/settings";
import { useToastStore } from "../stores/toast";
import Icon from "./Icon.vue";
import type { UnlistenFn } from "@tauri-apps/api/event";

const props = defineProps<{
  scene: api.Scene;
  /** Cleared each time the parent starts a new run. */
  task: string;
  tabId: string | null;
}>();

const agentStore = useAgentStore();
const settings = useSettingsStore();
const toast = useToastStore();
const openSettings = inject(OpenSettingsKey, () => {});
const configured = computed(() => settings.loaded && !!settings.active);
const needConfig = ref(false);

interface StepView {
  index: number;
  action?: string;
  args?: Record<string, unknown>;
  result?: string;
  thought?: string;
  done?: boolean;
}
const steps = ref<StepView[]>([]);
const running = ref(false);
const result = ref("");
const error = ref("");
/** Execution mode (执行模式) for this panel's runs: auto = scene default,
 *  manual = every state-changing action confirms, whitelist = whitelisted
 *  tools run free (danger keywords still confirm). Remembered per window. */
const execMode = ref<api.ExecutionMode>(
  (localStorage.getItem("xbr-exec-mode") as api.ExecutionMode) || "auto",
);
function setExecMode(m: api.ExecutionMode) {
  execMode.value = m;
  localStorage.setItem("xbr-exec-mode", m);
}
/** How the last finished run ended (factual: completed/cancelled/error). */
const outcome = ref<api.AgentRunResult["outcome"] | null>(null);
const shots = ref<Record<number, string>>({});
const jobId = ref<string>("");
/** Task id of the most recent FOREIGN run (MCP/script) we started displaying.
 *  Captured locally because the agent store clears its taskId on the done
 *  event, which races our own done listener. */
let foreignTaskId = "";
let unlisten: UnlistenFn[] = [];

/** A run triggered elsewhere (MCP / script / another panel) is live right now. */
const foreignActive = computed(() => agentStore.running && agentStore.taskId !== jobId.value);

const outcomeLabel = computed(() => {
  switch (outcome.value) {
    case "completed":
      return "✓ 已完成";
    case "cancelled":
      return "已取消";
    case "error":
      return "✗ 执行出错";
    default:
      return "";
  }
});

/** Whether a step/action/screenshot event belongs to the run being shown:
 *  ours, or the task currently running globally (the backend emits the same
 *  events for MCP/script-triggered runs, and their taskId is the agent
 *  store's active task while they run). */
function showRun(taskId?: string) {
  if (!taskId) return true; // legacy backend without task ids
  // While OUR run is active, ONLY its events may land here: a foreign task
  // (MCP/script) shares the same step numbering, and letting its events
  // through used to overwrite our steps' action/result mid-run while its
  // done event was dropped (foreignTaskId only updates when idle).
  if (running.value) return taskId === jobId.value;
  return taskId === jobId.value || taskId === agentStore.taskId;
}

// Mid-run dialogs (confirm / ask) — shared logic with AgentPanel lives in the
// composable; the task filter is the same showRun predicate as the events.
const {
  pendingConfirm,
  pendingAsk,
  askState,
  rememberAllow,
  sessionAutoAllow,
  answerConfirm,
  resetAutoAllow,
  skipAsk,
  toggleAsk,
  pickAsk,
  submitAsk,
  clearPendingLocal,
} = useAgentDialogs({
  // Global-host runs ("mcp"/"mcp-…", "script-…", "task-…") are answered by the
  // always-mounted McpConfirmHost. An idle runner treats any task in the agent
  // store as the one it is showing, so claiming those here too put the SAME
  // request in two dialogs — and this runner's unmount dismissed its copy with
  // a DENY while the user was still looking at the global host's.
  isCurrent: (taskId) => !isGlobalDialogTask(taskId) && showRun(taskId),
});

// A foreign run starting (agent store picks up a new active task that isn't
// ours) clears the panel so its steps don't merge into a previous run's log.
watch(
  () => agentStore.taskId,
  (id) => {
    if (id && id !== jobId.value && !running.value) {
      foreignTaskId = id;
      steps.value = [];
      result.value = "";
      outcome.value = null;
      error.value = "";
      shots.value = {};
    }
  },
);

const sceneLabel = computed(() => {
  switch (props.scene) {
    case "test":
      return "AI 测试";
    case "security":
      return "AI 安全扫描";
    case "crawler":
      return "AI 爬虫";
    case "analytics":
      return "AI 数据分析";
    default:
      return "自动任务";
  }
});

/** Register one backend listener on its own: a failed registration used to
 *  reject the whole setup and leave every LATER listener unregistered
 *  (same policy as App.vue) — without the step/action listeners the run
 *  shows nothing while it still drives the browser. `register` never
 *  rejects, so the setup promise always settles and the unmount hook
 *  drains whatever did register. */
async function register<T>(
  listen: (cb: (payload: T) => void) => Promise<UnlistenFn>,
  cb: (payload: T) => void,
  label: string,
) {
  try {
    unlisten.push(await listen(cb));
  } catch (e) {
    console.error(`[runner] ${label} listener failed:`, e);
    toast.error(`${label}监听注册失败`, e);
  }
}

async function ensureList() {
  await register(
    api.onAgentStep,
    (s) => {
      // Ignore events from other runs. `taskId` may be absent on old builds.
      if (!showRun(s.taskId)) return;
      const ex = steps.value.find((x) => x.index === s.index);
      if (ex) {
        ex.result = s.result;
        ex.thought = s.thought;
        ex.done = s.done;
      } else {
        steps.value.push({ index: s.index, result: s.result, thought: s.thought, done: s.done });
      }
    },
    "任务步骤",
  );
  await register(
    api.onAgentAction,
    (a) => {
      if (!showRun(a.taskId)) return;
      const ex = steps.value.find((x) => x.index === a.step);
      if (ex) {
        ex.action = a.name;
        ex.args = a.args;
      } else {
        steps.value.push({ index: a.step, action: a.name, args: a.args });
      }
    },
    "任务动作",
  );
  await register(
    api.onAgentScreenshot,
    (s) => {
      if (!showRun(s.taskId)) return;
      shots.value[s.step] = s.path;
    },
    "任务截图",
  );
  // confirm / ask dialogs are handled by useAgentDialogs (shared takeover
  // logic with AgentPanel — a newer request resolves the old one).
  // A displayed run ended without us starting it (MCP/script): the backend
  // already persisted the job — just surface the final summary + outcome.
  // Our own runs are handled by the run() return value.
  await register(
    api.onAgentDone,
    (d) => {
      if (d.taskId && d.taskId !== jobId.value && d.taskId === foreignTaskId) {
        result.value = d.summary;
        outcome.value = d.outcome;
        foreignTaskId = "";
      }
    },
    "任务结束",
  );
}
// Keep the setup promise: `listen()` resolves on an IPC round-trip, and a
// listener resolving AFTER this component unmounted used to leak forever
// (pushed into an array nothing ever drains). The unmount hook awaits it.
const setupPromise = ensureList();

async function run() {
  if (!props.tabId || !props.task || running.value) return;
  needConfig.value = false;
  if (!configured.value) {
    needConfig.value = true;
    return;
  }
  steps.value = [];
  result.value = "";
  outcome.value = null;
  error.value = "";
  shots.value = {};
  running.value = true;
  // A unique id per run: the backend keys the cancel flag, the run slot and
  // the confirmation dialogs by it, and now REJECTS a second run that reuses a
  // live id — `Date.now()` collided for two panels started in the same ms.
  jobId.value =
    "job-" +
    (crypto.randomUUID
      ? crypto.randomUUID()
      : Date.now() + "-" + Math.random().toString(36).slice(2));
  foreignTaskId = ""; // our own run takes over the panel

  try {
    // The autonomous vision agent has its own backend command (per-step
    // screenshot + element coordinates); every other scene uses runAgentTask.
    // Both return a structured AgentRunResult — factual outcome
    // (completed/cancelled/error) + the full result content — and the backend
    // persists the Job itself, so nothing to sniff here.
    const r =
      props.scene === "agent"
        ? await api.runAutonomousAgent(props.tabId, props.task, jobId.value, execMode.value)
        : await api.runAgentTask(props.tabId, props.task, props.scene, jobId.value, execMode.value);
    result.value = r.summary;
    outcome.value = r.outcome;
  } catch (e) {
    error.value = "任务执行失败：" + friendlyError(errorMessage(e));
    outcome.value = "error";
  } finally {
    running.value = false;
    stopping.value = false;
  }
}

/** Request the running task to stop at the next step boundary. */
const stopping = ref(false);
async function stop() {
  if (!running.value || stopping.value) return;
  stopping.value = true;
  // The old confirm dialog (if any) belongs to the run we're stopping — its
  // backend entry is dismissed by the loop, so drop it from the UI too
  // (through the composable so its expiry timer + remember/ask state clear).
  clearPendingLocal();
  try {
    await api.cancelAgentTask(jobId.value);
  } catch (e) {
    // A failed cancel IPC used to be swallowed, leaving stopping=true (and
    // the unmount guard skipping its retry) while the backend kept driving
    // the browser. Surface it and re-arm Stop so the user can retry.
    console.error("[runner] cancelAgentTask failed:", e);
    toast.error("停止任务失败，请重试", e);
    if (running.value) stopping.value = false;
  }
}

/** Status pill. How the last run ENDED wins over "there is a summary" — an
 *  errored or cancelled run has a summary too and used to read as 已完成. */
const statusLabel = computed(() => {
  if (foreignActive.value) return "外部任务运行中…";
  if (stopping.value) return "正在停止…";
  if (running.value) return "运行中…";
  switch (outcome.value) {
    case "completed":
      return "已完成";
    case "cancelled":
      return "已取消";
    case "error":
      return "执行出错";
    default:
      return "待运行";
  }
});

// Re-run when the task changes. immediate: true — the parent mounts this
// component with `v-if="runTask"`, so by the time the watcher is created the
// task value is already final; without `immediate` the first run never fired.
// Re-running the SAME task string is handled by the parent re-keying the
// component (a fresh mount re-triggers this watcher).
watch(
  () => props.task,
  (t) => {
    if (t) run();
  },
  { immediate: true },
);

onBeforeUnmount(() => {
  // The panel unmounts when the sidebar switches mode/scene — the backend run
  // it started keeps driving the REAL browser, and its confirmation dialogs
  // would have no listener left to answer them. Retry cancel whenever OUR run
  // is still considered running — do not trust `!stopping`, since an earlier
  // stop's IPC may have failed or be stuck (cancel_agent_task is idempotent).
  if (running.value) {
    void api.cancelAgentTask(jobId.value).catch(() => {});
  }
  // Wait for any still-pending listener registration before draining the
  // array — a listen() resolving after unmount used to leak its unlisten fn.
  void setupPromise.then(() => {
    unlisten.forEach((u) => u());
    unlisten = [];
  });
});

defineExpose({ run });
</script>

<template>
  <div class="runner">
    <div class="head">
      <span class="scene">{{ sceneLabel }}</span>
      <span class="status" :class="{ on: running || foreignActive }">{{ statusLabel }}</span>
      <span v-if="outcome" class="outcome" :class="outcome">{{ outcomeLabel }}</span>
      <span v-if="steps.length" class="progress">已完成 {{ steps.length }} 步</span>
      <span v-else-if="running || foreignActive" class="spacer"></span>
      <button v-if="running" class="stop-btn" :disabled="stopping" @click="stop" title="停止任务">
        <Icon :name="stopping ? 'clock' : 'stop'" :size="10" /> {{ stopping ? "停止中…" : "停止" }}
      </button>
      <select
        v-else
        class="exec-mode"
        :value="execMode"
        :disabled="foreignActive"
        title="执行模式：自动 = 场景默认（危险操作仍确认）；手动 = 所有改动操作逐个确认；白名单 = 白名单内工具直接执行，其余确认"
        @change="setExecMode(($event.target as HTMLSelectElement).value as api.ExecutionMode)"
      >
        <option value="auto">自动</option>
        <option value="manual">手动</option>
        <option value="whitelist">白名单</option>
      </select>
    </div>

    <div class="task" v-if="props.task" :title="props.task">{{ props.task }}</div>

    <div v-if="needConfig" class="need-config">
      尚未配置 AI 模型，无法运行此场景。
      <button class="link" @click="openSettings">前往设置 →</button>
    </div>

    <div class="log">
      <div v-for="s in steps" :key="s.index" class="step">
        <div class="step-head">
          <span class="idx">#{{ s.index }}</span>
          <span v-if="s.action" class="action"
            >{{ s.action
            }}<span v-if="s.args" class="args"> {{ JSON.stringify(s.args) }}</span></span
          >
        </div>
        <div v-if="s.thought" class="thought">{{ s.thought }}</div>
        <div
          v-if="s.result"
          class="result"
          :class="{ pass: /^PASS/i.test(s.result), fail: /^FAIL/i.test(s.result) }"
        >
          {{ s.result }}
        </div>
        <img v-if="shots[s.index]" :src="convertFileSrc(shots[s.index])" class="shot" />
      </div>
      <div v-if="!steps.length && (running || foreignActive)" class="muted">正在分析页面…</div>
    </div>

    <div v-if="result" class="summary">
      <strong>结果：</strong>
      <pre>{{ result }}</pre>
    </div>
    <div v-if="error" class="err">{{ error }}</div>

    <!-- Auto-allow armed: no more dialogs will show during this scene run —
         surface the state with a one-click disarm. -->
    <div v-if="!pendingConfirm && sessionAutoAllow" class="confirm-notice">
      <Icon name="alert" :size="12" />
      <span>本次任务已默认允许后续确认操作</span>
      <button class="ghost" @click="resetAutoAllow">撤销</button>
    </div>

    <!-- Confirm / ask dialogs: teleported above full-window overlays (JobsView
         uses --z-overlay and used to cover inline cards until timeout). -->
    <Teleport to="body">
      <div v-if="pendingConfirm" class="agent-inline-dialog-overlay">
        <div class="confirm agent-inline-dialog">
          <div class="confirm-title"><Icon name="alert" :size="12" /> 需要确认</div>
          <div class="confirm-body">
            AI 想要{{ pendingConfirm.action === "click" ? "点击" : "操作" }}「{{
              pendingConfirm.label || pendingConfirm.elementId
            }}」
          </div>
          <div v-if="pendingConfirm.reason" class="confirm-reason">
            <Icon name="search" :size="12" /> {{ pendingConfirm.reason }}
          </div>
          <label
            v-if="!pendingConfirm.noAutoAllow"
            class="confirm-remember"
            title="勾选后点击「允许」，本次会话后续的确认请求将自动通过，不再逐条询问"
          >
            <input v-model="rememberAllow" type="checkbox" />
            <span>本会话默认允许</span>
          </label>
          <div v-else class="confirm-reason">
            此类高风险操作每次都需要人工确认，不支持本会话默认允许
          </div>
          <div class="confirm-actions">
            <button class="danger" @click="answerConfirm(true)">允许</button>
            <button class="ghost" @click="answerConfirm(false)">拒绝</button>
          </div>
        </div>
      </div>

      <!-- ask_user_question dialog: the model asks the user (answers go back) -->
      <div v-if="pendingAsk" class="agent-inline-dialog-overlay">
        <div class="confirm ask agent-inline-dialog">
          <div class="confirm-title"><Icon name="question" :size="12" /> 智能体提问</div>
          <div v-for="(q, qi) in pendingAsk.questions" :key="qi" class="ask-item">
            <div class="ask-question">
              <span v-if="q.header" class="ask-header">{{ q.header }}</span
              >{{ q.question }}
            </div>
            <div v-if="q.options && q.options.length" class="ask-options">
              <label v-for="(opt, oi) in q.options" :key="oi" class="ask-option">
                <input
                  v-if="q.multi_select"
                  type="checkbox"
                  :checked="askState[qi] && askState[qi].selected.includes(opt.label)"
                  @change="toggleAsk(qi, opt.label)"
                />
                <input
                  v-else
                  type="radio"
                  :name="'ask-' + qi"
                  :checked="askState[qi] && askState[qi].selected[0] === opt.label"
                  @change="pickAsk(qi, opt.label)"
                />
                <span class="ask-option-label">{{ opt.label }}</span>
                <span v-if="opt.description" class="ask-option-desc">{{ opt.description }}</span>
              </label>
            </div>
            <input v-model="askState[qi].custom" class="ask-custom" placeholder="或直接输入答案…" />
          </div>
          <div class="confirm-actions">
            <button class="primary" @click="submitAsk">提交</button>
            <button class="ghost" @click="skipAsk">跳过</button>
          </div>
        </div>
      </div>
    </Teleport>
  </div>
</template>

<style scoped>
.runner {
  display: flex;
  flex-direction: column;
  gap: var(--space-2);
  flex: 1 1 auto;
  min-height: 0;
  overflow: hidden;
}
.head {
  display: flex;
  align-items: center;
  /* One toolbar row. The pills are short badges; wrapping them onto a second
     line made the header grow and shrink as a run progressed (状态 / 结果 /
     进度 appear and disappear). The scene name truncates instead. */
  flex-wrap: nowrap;
  min-width: 0;
  gap: var(--space-2);
}
.scene {
  font-weight: 600;
  font-size: var(--text-sm);
  flex: 0 1 auto;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.status {
  font-size: var(--text-xs);
  color: var(--text-dim);
  padding: 1px 8px;
  border-radius: var(--radius);
  background: var(--hover);
}
.status.on {
  color: var(--accent);
}
.outcome {
  font-size: var(--text-xs);
  padding: 1px 8px;
  border-radius: var(--radius);
}
.outcome.completed {
  color: var(--success);
  background: rgba(var(--success-rgb) / 0.12);
}
.outcome.error {
  color: var(--danger);
  background: rgba(var(--danger-rgb) / 0.12);
}
.outcome.cancelled {
  color: var(--text-dim);
  background: var(--hover);
}
.progress {
  font-size: var(--text-xs);
  color: var(--text-faint);
  padding: 1px 8px;
  border-radius: var(--radius);
  background: var(--hover);
}
/* Badges keep their intrinsic width; the scene name absorbs the slack. */
.status,
.outcome,
.progress {
  flex: 0 0 auto;
  white-space: nowrap;
}
/* Native select in the toolbar — same compact silhouette as the pill badges. */
.exec-mode {
  margin-left: auto;
  flex: 0 0 auto;
  font-size: var(--text-xs);
  padding: 2px 24px 2px 9px;
  border-radius: var(--radius-full);
  background-color: var(--chrome-bg-2);
  color: var(--text-dim);
}
.stop-btn {
  margin-left: auto;
  flex: 0 0 auto;
  display: inline-flex;
  align-items: center;
  gap: 4px;
  background: var(--danger);
  border: none;
  color: var(--accent-ink);
  font-weight: 600;
  border-radius: var(--radius);
  padding: 4px 12px;
  font-size: var(--text-xs);
  cursor: pointer;
}
/* The stop button already pushes itself right; the old spacer would split the
   free space (two auto margins) and leave a gap before it. */
.head .spacer {
  display: none;
}
.stop-btn:hover {
  opacity: 0.85;
}
.task {
  font-size: var(--text-sm);
  color: var(--accent);
  padding: var(--space-1) var(--space-2);
  background: var(--chrome-bg-2);
  border-radius: var(--radius);
  /* A pasted paragraph of instructions must not push the log off-screen:
     two lines, full text in the tooltip. */
  display: -webkit-box;
  -webkit-line-clamp: 2;
  -webkit-box-orient: vertical;
  overflow: hidden;
  overflow-wrap: anywhere;
}
.log {
  flex: 1 1 auto;
  overflow-y: auto;
  display: flex;
  flex-direction: column;
  gap: var(--space-2);
}
.step {
  border-left: 2px solid var(--accent-dim);
  padding-left: var(--space-2);
}
.step-head {
  display: flex;
  gap: var(--space-2);
  align-items: baseline;
  flex-wrap: wrap;
}
.idx {
  font-size: 11px;
  color: var(--text-faint);
}
.action {
  font-size: 12px;
  color: var(--text);
  font-weight: 500;
}
.args {
  color: var(--text-faint);
  font-family: var(--font-mono);
  font-size: 11px;
}
.thought {
  font-size: 12px;
  color: var(--text);
  line-height: 1.5;
  margin-top: 2px;
  white-space: pre-wrap;
}
.result {
  font-size: 11px;
  color: var(--text-dim);
  margin-top: 2px;
  font-family: var(--font-mono);
  white-space: pre-wrap;
  word-break: break-word;
}
.result.pass {
  color: var(--success);
}
.result.fail {
  color: var(--danger);
}
.shot {
  max-width: 100%;
  margin-top: 6px;
  border-radius: var(--radius);
  border: 1px solid var(--border);
}
.muted {
  color: var(--text-faint);
  font-size: 12px;
}
.summary {
  background: var(--chrome-bg-2);
  border: 1px solid var(--border);
  border-radius: var(--radius-lg);
  padding: var(--space-2);
  font-size: 12px;
}
/* Confirm / ask card bodies live in global.css (shared with AgentPanel);
   their Teleported overlay shell must sit above JobsView (--z-overlay). */
.agent-inline-dialog-overlay {
  position: fixed;
  inset: 0;
  z-index: calc(var(--z-overlay) + 10);
  display: flex;
  align-items: center;
  justify-content: center;
  padding: 16px;
  background: var(--overlay);
  backdrop-filter: blur(3px);
}
.agent-inline-dialog {
  width: min(420px, calc(100vw - 32px));
  max-height: calc(100vh - 48px);
  overflow-y: auto;
  /* Solid surface: global .confirm is a translucent tint meant for --chrome-bg. */
  background: var(--chrome-bg-2);
  color: var(--text);
  border-radius: var(--radius-lg);
  box-shadow: var(--shadow-modal, 0 16px 48px rgba(0, 0, 0, 0.4));
}
.need-config {
  background: rgba(var(--warn-rgb) / 0.08);
  border: 1px solid rgba(var(--warn-rgb) / 0.4);
  border-radius: var(--radius-lg);
  padding: var(--space-2);
  font-size: 12px;
  color: var(--text);
  display: flex;
  align-items: center;
  gap: var(--space-2);
  flex-wrap: wrap;
}
.link {
  background: transparent;
  border: none;
  color: var(--accent);
  cursor: pointer;
  font-size: 12px;
  padding: 0;
}
.link:hover {
  text-decoration: underline;
}
</style>
