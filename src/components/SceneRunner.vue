<script setup lang="ts">
// Shared runner that drives the scene-aware agent and visualizes its progress.
// Each scene panel emits a task; this component runs runAgentTask(scene) and
// shows steps/actions/screenshots, then persists the result as a Job.

import { computed, inject, onBeforeUnmount, ref, watch } from "vue";
import { convertFileSrc } from "@tauri-apps/api/core";
import * as api from "../lib/tauri";
import { useJobsStore } from "../stores/jobs";
import { useSettingsStore } from "../stores/settings";
import type { UnlistenFn } from "@tauri-apps/api/event";

const props = defineProps<{
  scene: api.Scene;
  /** Cleared each time the parent starts a new run. */
  task: string;
  tabId: string | null;
}>();

const jobs = useJobsStore();
const settings = useSettingsStore();
const openSettings = inject<() => void>("openSettings", () => {});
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
const pendingConfirm = ref<api.AgentConfirm | null>(null);
const shots = ref<Record<number, string>>({});
const jobId = ref<string>("");
let unlisten: UnlistenFn[] = [];

const sceneLabel = computed(() => {
  switch (props.scene) {
    case "test": return "AI 测试";
    case "security": return "AI 安全扫描";
    case "crawler": return "AI 爬虫";
    case "analytics": return "AI 数据分析";
    default: return "自动任务";
  }
});

/** Turn a raw Rust/backend error string into a friendlier Chinese hint. */
function friendlyError(raw: string): string {
  const s = (raw || "").toLowerCase();
  if (/401|unauthor|forbidden|api[ _-]?key|invalid.*key|key.*invalid|未授权|无权/.test(s)) {
    return "API Key 无效或未授权";
  }
  if (/network|fetch failed|timeout|timed out|econnrefused|econnreset|dns|failed to fetch|connect/.test(s)) {
    return "网络连接失败";
  }
  if (/no active provider|未配置|not configured|no provider|missing.*provider/.test(s)) {
    return "未配置 AI 模型";
  }
  return raw;
}

async function ensureList() {
  unlisten.push(
    await api.onAgentStep((s) => {
      const ex = steps.value.find((x) => x.index === s.index);
      if (ex) {
        ex.result = s.result;
        ex.thought = s.thought;
        ex.done = s.done;
      } else {
        steps.value.push({ index: s.index, result: s.result, thought: s.thought, done: s.done });
      }
    })
  );
  unlisten.push(
    await api.onAgentAction((a) => {
      // Ignore events from other runs (a cancelled run may still be draining).
      if (a.taskId && jobId.value && a.taskId !== jobId.value) return;
      const ex = steps.value.find((x) => x.index === a.step);
      if (ex) {
        ex.action = a.name;
        ex.args = a.args;
      } else {
        steps.value.push({ index: a.step, action: a.name, args: a.args });
      }
    })
  );
  unlisten.push(
    await api.onAgentScreenshot((s) => {
      if (s.taskId && jobId.value && s.taskId !== jobId.value) return;
      shots.value[s.step] = s.path;
    })
  );
  unlisten.push(
    await api.onAgentConfirm((c) => {
      if (c.taskId && jobId.value && c.taskId !== jobId.value) return;
      pendingConfirm.value = c;
    })
  );
}
ensureList();

async function run() {
  if (!props.tabId || !props.task || running.value) return;
  needConfig.value = false;
  if (!configured.value) {
    needConfig.value = true;
    return;
  }
  steps.value = [];
  result.value = "";
  error.value = "";
  shots.value = {};
  running.value = true;
  jobId.value = "job-" + Date.now();
  const startedAt = Date.now();

  try {
    // The autonomous vision agent has its own backend command (per-step
    // screenshot + element coordinates); every other scene uses runAgentTask.
    const summary =
      props.scene === "agent"
        ? await api.runAutonomousAgent(props.tabId, props.task, jobId.value)
        : await api.runAgentTask(props.tabId, props.task, props.scene, jobId.value);
    result.value = summary;
    // Detect cancellation: backend returns Ok("用户已停止任务。") for cancel.
    const wasCancelled = summary.includes("已停止") || summary.includes("已取消");
    await jobs.save({
      id: jobId.value,
      scene: props.scene,
      task: props.task,
      status: wasCancelled ? "failed" : "done",
      summary,
      data: { steps: steps.value },
      screenshots: Object.values(shots.value),
      startedAt,
      finishedAt: Date.now(),
    });
  } catch (e) {
    error.value = "任务执行失败：" + friendlyError(String(e));
    await jobs.save({
      id: jobId.value,
      scene: props.scene,
      task: props.task,
      status: "failed",
      summary: String(e),
      data: { steps: steps.value },
      screenshots: Object.values(shots.value),
      startedAt,
      finishedAt: Date.now(),
    });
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
  // backend entry is dismissed by the loop, so drop it from the UI too.
  pendingConfirm.value = null;
  await api.cancelAgentTask(jobId.value).catch(() => {});
}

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
  { immediate: true }
);

async function answerConfirm(allow: boolean) {
  const c = pendingConfirm.value;
  pendingConfirm.value = null;
  if (c) await api.resolveAgentAction(c.requestId, allow).catch(() => {});
}

onBeforeUnmount(() => {
  unlisten.forEach((u) => u());
  unlisten = [];
});

defineExpose({ run });
</script>

<template>
  <div class="runner">
    <div class="head">
      <span class="scene">{{ sceneLabel }}</span>
      <span class="status" :class="{ on: running }">
        {{ stopping ? "正在停止…" : running ? "运行中…" : result ? "已完成" : "待运行" }}
      </span>
      <span v-if="steps.length" class="progress">已完成 {{ steps.length }} 步</span>
      <span v-else-if="running" class="spacer"></span>
      <button v-if="running" class="stop-btn" :disabled="stopping" @click="stop" title="停止任务">
        {{ stopping ? "⏳" : "⏹" }} 停止
      </button>
    </div>

    <div class="task" v-if="props.task">{{ props.task }}</div>

    <div v-if="needConfig" class="need-config">
      尚未配置 AI 模型，无法运行此场景。
      <button class="link" @click="openSettings">前往设置 →</button>
    </div>

    <div class="log">
      <div v-for="s in steps" :key="s.index" class="step">
        <div class="step-head">
          <span class="idx">#{{ s.index }}</span>
          <span v-if="s.action" class="action">{{ s.action }}<span v-if="s.args" class="args"> {{ JSON.stringify(s.args) }}</span></span>
        </div>
        <div v-if="s.thought" class="thought">{{ s.thought }}</div>
        <div v-if="s.result" class="result" :class="{ pass: /^PASS/i.test(s.result), fail: /^FAIL/i.test(s.result) }">{{ s.result }}</div>
        <img v-if="shots[s.index]" :src="convertFileSrc(shots[s.index])" class="shot" />
      </div>
      <div v-if="!steps.length && running" class="muted">正在分析页面…</div>
    </div>

    <div v-if="result" class="summary">
      <strong>结果：</strong>
      <pre>{{ result }}</pre>
    </div>
    <div v-if="error" class="err">{{ error }}</div>

    <div v-if="pendingConfirm" class="confirm">
      <div class="confirm-title">⚠ 需要确认</div>
      <div class="confirm-body">AI 想要{{ pendingConfirm.action === "click" ? "点击" : "操作" }}「{{ pendingConfirm.label || pendingConfirm.elementId }}」</div>
      <div v-if="pendingConfirm.reason" class="confirm-reason">🔎 {{ pendingConfirm.reason }}</div>
      <div class="confirm-actions">
        <button class="danger" @click="answerConfirm(true)">允许</button>
        <button class="ghost" @click="answerConfirm(false)">拒绝</button>
      </div>
    </div>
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
  gap: var(--space-2);
}
.scene {
  font-weight: 600;
  font-size: 12px;
}
.status {
  font-size: 11px;
  color: var(--text-dim);
  padding: 1px 8px;
  border-radius: var(--radius);
  background: var(--hover);
}
.status.on { color: var(--accent); }
.progress {
  font-size: 11px;
  color: var(--text-faint);
  padding: 1px 8px;
  border-radius: var(--radius);
  background: var(--hover);
  margin-left: auto;
}
.stop-btn { margin-left: var(--space-1); }
.stop-btn {
  margin-left: var(--space-1);
  background: var(--danger);
  border: none;
  color: #14161a;
  font-weight: 600;
  border-radius: var(--radius);
  padding: 4px 12px;
  font-size: 11px;
  cursor: pointer;
}
/* Spacer that pushes status group right when only the stop button is present. */
.head .spacer { margin-left: auto; }
.stop-btn:hover { opacity: 0.85; }
.task {
  font-size: 12px;
  color: var(--accent);
  padding: var(--space-1) var(--space-2);
  background: var(--chrome-bg-2);
  border-radius: var(--radius);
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
.idx { font-size: 11px; color: var(--text-faint); }
.action { font-size: 12px; color: var(--text); font-weight: 500; }
.args { color: var(--text-faint); font-family: ui-monospace, monospace; font-size: 11px; }
.thought { font-size: 12px; color: var(--text); line-height: 1.5; margin-top: 2px; white-space: pre-wrap; }
.result {
  font-size: 11px; color: var(--text-dim); margin-top: 2px;
  font-family: ui-monospace, monospace; white-space: pre-wrap; word-break: break-word;
}
.result.pass { color: #8bd88b; }
.result.fail { color: var(--danger); }
.shot { max-width: 100%; margin-top: 6px; border-radius: var(--radius); border: 1px solid var(--border); }
.muted { color: var(--text-faint); font-size: 12px; }
.summary {
  background: var(--chrome-bg-2);
  border: 1px solid var(--border);
  border-radius: var(--radius-lg);
  padding: var(--space-2);
  font-size: 12px;
}
.summary pre { margin: var(--space-1) 0 0; white-space: pre-wrap; word-break: break-word; line-height: 1.5; }
.err { color: var(--danger); font-size: 12px; }
.confirm {
  background: rgba(224, 179, 65, 0.08);
  border: 1px solid rgba(224, 179, 65, 0.4);
  border-radius: var(--radius-lg);
  padding: var(--space-2);
  font-size: 12px;
}
.confirm-title { font-weight: 600; margin-bottom: var(--space-1); }
.confirm-reason {
  margin-top: var(--space-1);
  color: #e0b341;
}
.confirm-actions { display: flex; gap: var(--space-2); margin-top: var(--space-2); }
.confirm-actions button { flex: 1; border-radius: var(--radius); padding: 6px; cursor: pointer; font-size: 12px; border: none; }
.confirm-actions .danger { background: var(--danger); color: #14161a; font-weight: 600; }
.confirm-actions .ghost { background: transparent; border: 1px solid var(--border); color: var(--text); }
.need-config {
  background: rgba(224, 179, 65, 0.08); border: 1px solid rgba(224, 179, 65, 0.4);
  border-radius: var(--radius-lg); padding: var(--space-2); font-size: 12px; color: var(--text);
  display: flex; align-items: center; gap: var(--space-2); flex-wrap: wrap;
}
.link { background: transparent; border: none; color: var(--accent); cursor: pointer; font-size: 12px; padding: 0; }
.link:hover { text-decoration: underline; }
</style>
