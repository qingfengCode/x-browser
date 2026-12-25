<script setup lang="ts">
// AI Security: scan the active page (read-only) and produce a risk report.

import SceneRunner from "../SceneRunner.vue";
import InputBox from "../InputBox.vue";
import ModelPicker from "../ModelPicker.vue";
import Icon from "../Icon.vue";
import { useSceneRun } from "../../composables/useSceneRun";

const props = defineProps<{ tabId: string | null }>();
// Empty input still runs — framed as a full security review of the page.
const { task, runTask, runCount, run } = useSceneRun("security", {
  canRun: () => !!props.tabId,
  buildTask: (raw) =>
    raw.trim()
      ? `全面安全审查当前页面，重点关注：${raw.trim()}`
      : "对当前页面进行完整的安全审查：表单安全、敏感信息泄露、不安全链接、混合内容、可疑外部资源。",
});

function onEnter(e: KeyboardEvent) {
  // Enter during IME composition confirms a candidate — not a scan.
  if (e.isComposing || e.keyCode === 229) return;
  void run();
}
</script>

<template>
  <div class="panel">
    <p class="note">只读扫描，不会修改或提交任何内容。结果按严重程度（高/中/低）分级。</p>
    <SceneRunner v-if="runTask" :key="runCount" scene="security" :task="runTask" :tab-id="props.tabId" />
    <p v-else-if="!props.tabId" class="warn">请先打开要扫描的页面。</p>

    <!-- Scan input (unified input box): picker + scan docked bottom-right -->
    <div class="form-zone">
      <InputBox>
        <input
          v-model="task"
          placeholder="（可选）重点关注项，例如：表单 CSRF、密码字段明文…"
          @keydown.enter="onEnter"
        />
        <template #left>
          <slot name="picker" />
        </template>
        <template #right>
          <ModelPicker borderless />
          <button class="run" :disabled="!props.tabId" title="扫描" @click="run"><Icon name="shield" :size="14" /></button>
        </template>
      </InputBox>
    </div>
  </div>
</template>

<style scoped>
.panel { display: flex; flex-direction: column; gap: var(--space-2); flex: 1 1 auto; min-height: 0; }
/* Bottom zone: the scan input box, pinned to the panel bottom */
.form-zone {
  margin-top: auto;
}
.note { font-size: 11px; color: var(--text-faint); margin: 0; }
.warn { color: var(--warn); font-size: 12px; }
</style>
