<script setup lang="ts">
// Generic automation panel: natural-language task input + task templates
// (save/load/delete) + run via SceneRunner.

import { onMounted, onBeforeUnmount, ref } from "vue";
import SceneRunner from "../SceneRunner.vue";
import * as api from "../../lib/tauri";
import type { TaskTemplate } from "../../lib/tauri";

const props = defineProps<{ tabId: string | null }>();
const task = ref("");
const runTask = ref("");
// Re-keying the runner remounts it, so re-running the SAME task string still
// fires SceneRunner's immediate watch (a plain prop change wouldn't).
const runCount = ref(0);
const templates = ref<TaskTemplate[]>([]);
const showSaveDialog = ref(false);
const templateName = ref("");

async function loadTemplates() {
  templates.value = await api.listTemplates("generic");
}

function run() {
  if (!task.value.trim() || !props.tabId) return;
  runTask.value = task.value.trim();
  runCount.value++;
}

async function saveAsTemplate() {
  if (!task.value.trim()) return;
  templateName.value = task.value.length > 20 ? task.value.slice(0, 20) + "…" : task.value;
  showSaveDialog.value = true;
}

async function confirmSave() {
  const name = templateName.value.trim() || "未命名";
  await api.saveTemplate({
    id: "tpl-" + Date.now(),
    name,
    task: task.value.trim(),
    scene: "generic",
  });
  showSaveDialog.value = false;
  await loadTemplates();
}

function loadTemplate(t: TaskTemplate) {
  task.value = t.task;
}

async function removeTemplate(id: string) {
  await api.deleteTemplate(id);
  await loadTemplates();
}

function onRerunTask(e: Event) {
  const detail = (e as CustomEvent).detail;
  if (detail && detail.scene === "generic" && detail.task) {
    task.value = detail.task;
    run();
  }
}
onMounted(() => {
  loadTemplates();
  window.addEventListener("xbr:rerun-task", onRerunTask);
});
onBeforeUnmount(() => window.removeEventListener("xbr:rerun-task", onRerunTask));
</script>

<template>
  <div class="panel">
    <!-- Save dialog -->
    <div v-if="showSaveDialog" class="save-dialog">
      <input v-model="templateName" placeholder="模板名称" @keyup.enter="confirmSave" />
      <button class="primary sm" @click="confirmSave">保存</button>
      <button class="ghost sm" @click="showSaveDialog = false">取消</button>
    </div>

    <!-- Templates -->
    <div v-if="templates.length" class="templates">
      <div class="tpl-label">模板：</div>
      <div v-for="t in templates" :key="t.id" class="tpl-item">
        <button class="tpl" @click="loadTemplate(t)" :title="t.task">{{ t.name }}</button>
        <button class="tpl-del" @click="removeTemplate(t.id)">✕</button>
      </div>
    </div>

    <SceneRunner v-if="runTask" :key="runCount" scene="generic" :task="runTask" :tab-id="props.tabId" />
    <p v-else-if="!props.tabId" class="warn">请先打开一个标签页。</p>

    <!-- Mode/model pickers (sidebar slot) + task form, pinned to the bottom -->
    <div class="form-zone">
      <slot name="picker" />
      <div class="form">
        <textarea
          v-model="task"
          placeholder="描述要自动完成的任务，例如：打开 GitHub 搜索 tauri，打开第一个结果的仓库页面，告诉我它的 star 数"
          rows="3"
        ></textarea>
        <div class="btn-row">
          <button class="primary" :disabled="!task.trim() || !props.tabId" @click="run">▶ 运行</button>
          <button class="ghost" :disabled="!task.trim()" @click="saveAsTemplate">💾 存为模板</button>
        </div>
      </div>
    </div>
  </div>
</template>

<style scoped>
.panel { display: flex; flex-direction: column; gap: var(--space-2); flex: 1 1 auto; min-height: 0; overflow: hidden; }
/* Bottom zone: pickers above the task form, pinned to the panel bottom */
.form-zone {
  margin-top: auto;
  display: flex;
  flex-direction: column;
  gap: var(--space-2);
}
.form { display: flex; flex-direction: column; gap: var(--space-2); }
.form textarea {
  resize: none; background: var(--chrome-bg-2); border: 1px solid var(--border);
  color: var(--text); border-radius: var(--radius-lg); padding: var(--space-2); font-size: 12.5px;
  font-family: inherit; outline: none;
}
.form textarea:focus { border-color: var(--accent); }
.btn-row { display: flex; gap: var(--space-2); }
.primary {
  background: var(--accent); border: none; color: #14161a; font-weight: 600;
  border-radius: var(--radius-lg); padding: 7px 16px; cursor: pointer; font-size: 12px; white-space: nowrap;
}
.primary.sm { padding: 5px 12px; }
.primary:disabled { opacity: 0.4; }
.ghost {
  background: transparent; border: 1px solid var(--border); color: var(--text-dim);
  border-radius: var(--radius-lg); padding: 7px 14px; cursor: pointer; font-size: 12px;
}
.ghost.sm { padding: 5px 10px; }
.ghost:hover:not(:disabled) { color: var(--text); }
.save-dialog { display: flex; gap: var(--space-1); align-items: center; }
.save-dialog input {
  flex: 1; background: var(--chrome-bg-2); border: 1px solid var(--border); color: var(--text);
  border-radius: var(--radius); padding: 5px 8px; font-size: 12px; outline: none;
}
.templates { display: flex; flex-wrap: wrap; gap: var(--space-1); align-items: center; }
.tpl-label { font-size: 11px; color: var(--text-faint); }
.tpl-item { display: flex; align-items: center; gap: 2px; }
.tpl {
  background: var(--chrome-bg-2); border: 1px solid var(--border); color: var(--text-dim);
  border-radius: var(--radius); padding: 3px 8px; font-size: 11px; cursor: pointer; max-width: 140px;
  overflow: hidden; text-overflow: ellipsis; white-space: nowrap;
}
.tpl:hover { color: var(--text); border-color: var(--accent); }
.tpl-del { background: transparent; border: none; color: var(--text-faint); cursor: pointer; font-size: 10px; padding: 0 2px; }
.tpl-del:hover { color: var(--danger); }
.warn { color: var(--warn); font-size: 12px; }
</style>
