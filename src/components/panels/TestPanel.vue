<script setup lang="ts">
// AI Testing: enter a test case (steps or natural language), run against the
// active tab, see pass/fail per assertion.

import { onBeforeUnmount, onMounted, ref } from "vue";
import SceneRunner from "../SceneRunner.vue";

const props = defineProps<{ tabId: string | null }>();
const task = ref("");
const runTask = ref("");
// Re-keying the runner remounts it, so re-running the SAME task string still
// fires SceneRunner's immediate watch (a plain prop change wouldn't).
const runCount = ref(0);

const examples = [
  "打开登录页，用错误密码登录，验证出现错误提示",
  "在搜索框输入 'tauri' 并回车，验证结果列表非空",
  "打开注册页，留空必填字段提交，验证表单校验提示",
];

function run() {
  if (!task.value.trim()) return;
  runTask.value = task.value.trim();
  runCount.value++;
}
function useExample(e: string) {
  task.value = e;
}

// Rerun from the JobsView history (relayed by AiSidebar).
function onRerunTask(e: Event) {
  const detail = (e as CustomEvent).detail;
  if (detail && detail.scene === "test" && detail.task) {
    task.value = detail.task;
    run();
  }
}
onMounted(() => window.addEventListener("xbr:rerun-task", onRerunTask));
onBeforeUnmount(() => window.removeEventListener("xbr:rerun-task", onRerunTask));
</script>

<template>
  <div class="panel">
    <div class="examples">
      <span>示例：</span>
      <button v-for="(e, i) in examples" :key="i" class="ex" @click="useExample(e)">{{ e }}</button>
    </div>
    <SceneRunner v-if="runTask" :key="runCount" scene="test" :task="runTask" :tab-id="props.tabId" />
    <p v-else-if="!props.tabId" class="warn">请先打开一个标签页作为被测对象。</p>

    <!-- Mode/model pickers (sidebar slot) + test form, pinned to the bottom -->
    <div class="form-zone">
      <slot name="picker" />
      <div class="form">
        <textarea
          v-model="task"
          placeholder="描述测试用例，例如：打开页面 X，执行 Y，验证 Z…"
          rows="3"
        ></textarea>
        <button class="primary" :disabled="!task.trim() || !props.tabId" @click="run">
          ▶ 运行测试
        </button>
      </div>
    </div>
  </div>
</template>

<style scoped>
.panel { display: flex; flex-direction: column; gap: var(--space-2); flex: 1 1 auto; min-height: 0; }
/* Bottom zone: pickers above the test form, pinned to the panel bottom */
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
.examples { display: flex; flex-wrap: wrap; gap: var(--space-1); align-items: center; }
.examples span { font-size: 11px; color: var(--text-faint); }
.ex {
  background: transparent; border: 1px solid var(--border); color: var(--text-dim);
  border-radius: var(--radius); padding: 3px 8px; font-size: 11px; cursor: pointer;
}
.ex:hover { color: var(--text); border-color: var(--border-light); }
.warn { color: var(--warn); font-size: 12px; }
</style>
