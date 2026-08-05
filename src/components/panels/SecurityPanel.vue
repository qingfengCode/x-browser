<script setup lang="ts">
// AI Security: scan the active page (read-only) and produce a risk report.

import { onBeforeUnmount, onMounted, ref } from "vue";
import SceneRunner from "../SceneRunner.vue";

const props = defineProps<{ tabId: string | null }>();
const task = ref("");
const runTask = ref("");
// Re-keying the runner remounts it, so re-running the SAME task string still
// fires SceneRunner's immediate watch (a plain prop change wouldn't).
const runCount = ref(0);

function run() {
  if (!props.tabId) return;
  // Frame the task as a full security review of the current page.
  runTask.value = task.value.trim()
    ? `全面安全审查当前页面，重点关注：${task.value.trim()}`
    : "对当前页面进行完整的安全审查：表单安全、敏感信息泄露、不安全链接、混合内容、可疑外部资源。";
  runCount.value++;
}

// Rerun from the JobsView history (relayed by AiSidebar).
function onRerunTask(e: Event) {
  const detail = (e as CustomEvent).detail;
  if (detail && detail.scene === "security" && detail.task) {
    task.value = detail.task;
    run();
  }
}
onMounted(() => window.addEventListener("xbr:rerun-task", onRerunTask));
onBeforeUnmount(() => window.removeEventListener("xbr:rerun-task", onRerunTask));
</script>

<template>
  <div class="panel">
    <p class="note">只读扫描，不会修改或提交任何内容。结果按严重程度（高/中/低）分级。</p>
    <SceneRunner v-if="runTask" :key="runCount" scene="security" :task="runTask" :tab-id="props.tabId" />
    <p v-else-if="!props.tabId" class="warn">请先打开要扫描的页面。</p>

    <!-- Mode/model pickers (sidebar slot) + scan form, pinned to the bottom -->
    <div class="form-zone">
      <slot name="picker" />
      <div class="form">
        <input
          v-model="task"
          placeholder="（可选）重点关注项，例如：表单 CSRF、密码字段明文…"
        />
        <button class="primary" :disabled="!props.tabId" @click="run">🛡 扫描</button>
      </div>
    </div>
  </div>
</template>

<style scoped>
.panel { display: flex; flex-direction: column; gap: var(--space-2); flex: 1 1 auto; min-height: 0; }
/* Bottom zone: pickers above the scan form, pinned to the panel bottom */
.form-zone {
  margin-top: auto;
  display: flex;
  flex-direction: column;
  gap: var(--space-2);
}
.form { display: flex; gap: var(--space-2); }
.form input {
  flex: 1; background: var(--chrome-bg-2); border: 1px solid var(--border); color: var(--text);
  border-radius: var(--radius-lg); padding: 7px 10px; font-size: 12.5px; outline: none;
}
.form input:focus { border-color: var(--accent); }
.primary {
  background: var(--accent); border: none; color: #14161a; font-weight: 600;
  border-radius: var(--radius-lg); padding: 0 16px; cursor: pointer; font-size: 12px; white-space: nowrap;
}
.primary:disabled { opacity: 0.4; }
.note { font-size: 11px; color: var(--text-faint); margin: 0; }
.warn { color: var(--warn); font-size: 12px; }
</style>
