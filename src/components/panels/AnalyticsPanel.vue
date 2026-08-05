<script setup lang="ts">
// AI Data Analysis: extract the page's table/data, then analyze via the agent
// or the direct `analyze` command for ad-hoc questions on already-captured data.

import { computed, inject, onBeforeUnmount, onMounted, ref } from "vue";
import SceneRunner from "../SceneRunner.vue";
import * as api from "../../lib/tauri";
import { useSettingsStore } from "../../stores/settings";

const props = defineProps<{ tabId: string | null }>();
const settings = useSettingsStore();
const openSettings = inject<() => void>("openSettings", () => {});
const configured = computed(() => settings.loaded && !!settings.active);
const needConfig = ref(false);
const goal = ref("");
const runTask = ref("");
// Re-keying the runner remounts it, so re-running the SAME task string still
// fires SceneRunner's immediate watch (a plain prop change wouldn't).
const runCount = ref(0);

// Ad-hoc analysis on extracted table.
const quickBusy = ref(false);
const quickResult = ref("");
const quickErr = ref("");

function runAgent() {
  if (!goal.value.trim() || !props.tabId) return;
  runTask.value = goal.value.trim();
  runCount.value++;
}

// Rerun from the JobsView history (relayed by AiSidebar).
function onRerunTask(e: Event) {
  const detail = (e as CustomEvent).detail;
  if (detail && detail.scene === "analytics" && detail.task) {
    goal.value = detail.task;
    runAgent();
  }
}
onMounted(() => window.addEventListener("xbr:rerun-task", onRerunTask));
onBeforeUnmount(() => window.removeEventListener("xbr:rerun-task", onRerunTask));

async function quickAnalyze(instruction: string) {
  if (!props.tabId) return;
  needConfig.value = false;
  if (!configured.value) {
    needConfig.value = true;
    return;
  }
  quickBusy.value = true;
  quickResult.value = "";
  quickErr.value = "";
  try {
    const table = await api.extractTable(props.tabId);
    const data = table.found ? table : { note: "no table found", url: table.url };
    quickResult.value = await api.analyze(data, instruction);
  } catch (e) {
    quickErr.value = String(e);
  } finally {
    quickBusy.value = false;
  }
}
</script>

<template>
  <div class="panel">
    <div v-if="needConfig" class="need-config">
      尚未配置 AI 模型，无法分析。<button class="link" @click="openSettings">前往设置 →</button>
    </div>

    <div class="quick">
      <span class="ql">快速分析（直接抽取表格，无需 Agent）：</span>
      <button class="qb" :disabled="!props.tabId || quickBusy" @click="quickAnalyze('用中文总结这组数据的关键统计：行数、主要类别、数值范围和最大/最小值。')">📊 概览统计</button>
      <button class="qb" :disabled="!props.tabId || quickBusy" @click="quickAnalyze('列出这组数据中最值得关注的 3 条记录并说明原因。')">🏆 Top 关注项</button>
    </div>
    <p class="ql-note">💡 需要跨页/多步分析时，在下方的输入框输入目标用 Agent 模式。</p>
    <p v-if="quickBusy" class="muted">分析中…</p>
    <div v-if="quickResult" class="quick-result">{{ quickResult }}</div>
    <p v-if="quickErr" class="warn">{{ quickErr }}</p>

    <SceneRunner v-if="runTask" :key="runCount" scene="analytics" :task="runTask" :tab-id="props.tabId" />
    <p v-else-if="!props.tabId" class="warn">请先打开含数据/表格的页面。</p>

    <!-- Mode/model pickers (sidebar slot) + analysis form, pinned to the bottom -->
    <div class="form-zone">
      <slot name="picker" />
      <div class="form">
        <textarea
          v-model="goal"
          placeholder="分析目标，例如：总结本页表格中的销售数据，找出 Top 3 并给出趋势洞察"
          rows="2"
        ></textarea>
        <button class="primary" :disabled="!goal.trim() || !props.tabId" @click="runAgent">📊 分析</button>
      </div>
    </div>
  </div>
</template>

<style scoped>
.panel { display: flex; flex-direction: column; gap: var(--space-2); flex: 1 1 auto; min-height: 0; overflow: hidden; }
/* Bottom zone: pickers above the analysis form, pinned to the panel bottom */
.form-zone {
  margin-top: auto;
  display: flex;
  flex-direction: column;
  gap: var(--space-2);
}
.form { display: flex; gap: var(--space-2); }
.form textarea {
  flex: 1; resize: none; background: var(--chrome-bg-2); border: 1px solid var(--border);
  color: var(--text); border-radius: var(--radius-lg); padding: var(--space-2); font-size: 12.5px;
  font-family: inherit; outline: none;
}
.form textarea:focus { border-color: var(--accent); }
.primary {
  background: var(--accent); border: none; color: #14161a; font-weight: 600;
  border-radius: var(--radius-lg); padding: 0 16px; cursor: pointer; font-size: 12px; white-space: nowrap;
}
.primary:disabled { opacity: 0.4; }
.quick { display: flex; flex-wrap: wrap; gap: var(--space-1); align-items: center; }
.ql { font-size: 11px; color: var(--text-faint); }
.qb {
  background: transparent; border: 1px solid var(--border); color: var(--text-dim);
  border-radius: var(--radius); padding: 3px 8px; font-size: 11px; cursor: pointer;
}
.qb:hover:not(:disabled) { color: var(--text); }
.qb:disabled { opacity: 0.4; }
.muted { color: var(--text-faint); font-size: 12px; }
.quick-result {
  background: var(--chrome-bg-2); border: 1px solid var(--border); border-radius: var(--radius-lg);
  padding: var(--space-2); font-size: 12px; line-height: 1.6; white-space: pre-wrap; word-break: break-word;
}
.warn { color: var(--warn); font-size: 12px; }
.ql-note { font-size: 11px; color: var(--text-faint); margin: 0; }
.need-config {
  background: rgba(224, 179, 65, 0.08); border: 1px solid rgba(224, 179, 65, 0.4);
  border-radius: var(--radius-lg); padding: var(--space-2); font-size: 12px; color: var(--text);
  display: flex; align-items: center; gap: var(--space-2); flex-wrap: wrap;
}
.link { background: transparent; border: none; color: var(--accent); cursor: pointer; font-size: 12px; padding: 0; }
.link:hover { text-decoration: underline; }
</style>
