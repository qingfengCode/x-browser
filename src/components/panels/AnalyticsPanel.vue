<script setup lang="ts">
// AI Data Analysis: extract the page's table/data, then analyze via the agent
// or the direct `analyze` command for ad-hoc questions on already-captured data.

import { computed, inject, ref } from "vue";
import { errorMessage } from "../../lib/errors";
import SceneRunner from "../SceneRunner.vue";
import InputBox from "../InputBox.vue";
import ModelPicker from "../ModelPicker.vue";
import Icon from "../Icon.vue";
import MarkdownText from "../MarkdownText.vue";
import * as api from "../../lib/tauri";
import { useSettingsStore } from "../../stores/settings";
import { useSceneRun } from "../../composables/useSceneRun";
import { OpenSettingsKey } from "../../lib/injection-keys";

const props = defineProps<{ tabId: string | null }>();
const settings = useSettingsStore();
const openSettings = inject(OpenSettingsKey, () => {});
const configured = computed(() => settings.loaded && !!settings.active);
const needConfig = ref(false);
const { task: goal, runTask, runCount, run: runAgent } = useSceneRun("analytics", {
  canRun: () => !!props.tabId,
});

// Ad-hoc analysis on extracted table.
const quickBusy = ref(false);
const quickResult = ref("");
const quickErr = ref("");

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
    quickErr.value = errorMessage(e);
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
      <button class="qb" :disabled="!props.tabId || quickBusy" @click="quickAnalyze('用中文总结这组数据的关键统计：行数、主要类别、数值范围和最大/最小值。')"><Icon name="chart" :size="12" /> 概览统计</button>
      <button class="qb" :disabled="!props.tabId || quickBusy" @click="quickAnalyze('列出这组数据中最值得关注的 3 条记录并说明原因。')"><Icon name="star" :size="12" /> Top 关注项</button>
    </div>
    <p class="ql-note">需要跨页/多步分析时，在下方的输入框输入目标用 Agent 模式。</p>
    <p v-if="quickBusy" class="muted">分析中…</p>
    <div v-if="quickResult" class="quick-result"><MarkdownText :text="quickResult" /></div>
    <p v-if="quickErr" class="warn">{{ quickErr }}</p>

    <SceneRunner v-if="runTask" :key="runCount" scene="analytics" :task="runTask" :tab-id="props.tabId" />
    <p v-else-if="!props.tabId" class="warn">请先打开含数据/表格的页面。</p>

    <!-- Analysis input (unified input box): picker + analyze docked bottom-right -->
    <div class="form-zone">
      <InputBox>
        <textarea
          v-model="goal"
          placeholder="分析目标，例如：总结本页表格中的销售数据，找出 Top 3 并给出趋势洞察"
          rows="2"
        ></textarea>
        <template #left>
          <slot name="picker" />
        </template>
        <template #right>
          <ModelPicker borderless />
          <button class="run" :disabled="!goal.trim() || !props.tabId" title="分析" @click="runAgent"><Icon name="chart" :size="14" /></button>
        </template>
      </InputBox>
    </div>
  </div>
</template>

<style scoped>
.panel { display: flex; flex-direction: column; gap: var(--space-2); flex: 1 1 auto; min-height: 0; overflow: hidden; }
/* Bottom zone: the analysis input box, pinned to the panel bottom */
.form-zone {
  margin-top: auto;
}
.quick { display: flex; flex-wrap: wrap; gap: var(--space-1); align-items: center; }
.ql { font-size: 11px; color: var(--text-faint); }
.qb {
  display: inline-flex; align-items: center; gap: 4px;
  background: transparent; border: 1px solid var(--border); color: var(--text-dim);
  border-radius: var(--radius); padding: 4px 9px; font-size: 11px; cursor: pointer;
  transition: color var(--dur-fast), border-color var(--dur-fast), background var(--dur-fast);
}
.qb:hover:not(:disabled) { color: var(--text); border-color: var(--border-light); background: var(--hover); }
.qb:disabled { opacity: 0.4; }
.muted { color: var(--text-faint); font-size: 12px; }
.quick-result {
  background: var(--chrome-bg-2); border: 1px solid var(--border); border-radius: var(--radius-lg);
  padding: var(--space-3); font-size: 12px; line-height: 1.6; word-break: break-word;
}
.warn { color: var(--warn); font-size: 12px; }
.ql-note { font-size: 11px; color: var(--text-faint); margin: 0; }
.need-config {
  background: rgba(var(--warn-rgb) / 0.08); border: 1px solid rgba(var(--warn-rgb) / 0.4);
  border-radius: var(--radius-lg); padding: var(--space-2); font-size: 12px; color: var(--text);
  display: flex; align-items: center; gap: var(--space-2); flex-wrap: wrap;
}
.link { background: transparent; border: none; color: var(--accent); cursor: pointer; font-size: 12px; padding: 0; }
.link:hover { text-decoration: underline; }
</style>
