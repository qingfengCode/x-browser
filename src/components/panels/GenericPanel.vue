<script setup lang="ts">
// Generic automation panel: natural-language task input + task templates
// (save/load/delete) + run via SceneRunner.

import { inject, onMounted, onBeforeUnmount, ref, watch } from "vue";
import SceneRunner from "../SceneRunner.vue";
import InputBox from "../InputBox.vue";
import ModelPicker from "../ModelPicker.vue";
import Icon from "../Icon.vue";
import * as api from "../../lib/tauri";
import type { TaskTemplate } from "../../lib/tauri";
import { useSceneRun } from "../../composables/useSceneRun";
import { GenericTaskKey } from "../../lib/injection-keys";
import { useToastStore } from "../../stores/toast";

const props = defineProps<{ tabId: string | null }>();
const { task, runTask, runCount, run } = useSceneRun("generic", {
  canRun: () => !!props.tabId,
});
// Publish the task: the sidebar's ⋯ menu greys out 存为模板 while it is empty.
const publishedTask = inject(GenericTaskKey, ref(""));
watch(task, (t) => (publishedTask.value = t), { immediate: true });
const toast = useToastStore();
const templates = ref<TaskTemplate[]>([]);
const showSaveDialog = ref(false);
const templateName = ref("");

async function loadTemplates() {
  try {
    templates.value = await api.listTemplates("generic");
  } catch (e) {
    // An unhandled rejection left the template list silently empty.
    console.error("[generic] listTemplates failed:", e);
  }
}

async function saveAsTemplate() {
  if (!task.value.trim()) return;
  templateName.value = task.value.length > 20 ? task.value.slice(0, 20) + "…" : task.value;
  showSaveDialog.value = true;
}

async function confirmSave() {
  const name = templateName.value.trim() || "未命名";
  try {
    await api.saveTemplate({
      id: "tpl-" + Date.now(),
      name,
      task: task.value.trim(),
      scene: "generic",
    });
    showSaveDialog.value = false;
    await loadTemplates();
  } catch (e) {
    // The dialog stays open with no sign of what went wrong.
    console.error("[generic] saveTemplate failed:", e);
    toast.error("保存模板失败", e);
  }
}

function loadTemplate(t: TaskTemplate) {
  task.value = t.task;
}

async function removeTemplate(id: string) {
  try {
    await api.deleteTemplate(id);
    await loadTemplates();
  } catch (e) {
    console.error("[generic] deleteTemplate failed:", e);
    toast.error("删除模板失败", e);
  }
}

onMounted(() => {
  loadTemplates();
  // Header 💾 (AiSidebar) opens this panel's save-as-template dialog.
  window.addEventListener("xbr:save-template", saveAsTemplate);
});
onBeforeUnmount(() => {
  window.removeEventListener("xbr:save-template", saveAsTemplate);
});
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
        <button class="tpl-del" @click="removeTemplate(t.id)" title="删除模板"><Icon name="close" :size="11" /></button>
      </div>
    </div>

    <SceneRunner v-if="runTask" :key="runCount" scene="generic" :task="runTask" :tab-id="props.tabId" />
    <p v-else-if="!props.tabId" class="warn">请先打开一个标签页。</p>

    <!-- Task input (unified input box): picker + run docked bottom-right -->
    <div class="form-zone">
      <InputBox>
        <textarea
          v-model="task"
          placeholder="描述要自动完成的任务，例如：打开 GitHub 搜索 tauri，打开第一个结果的仓库页面，告诉我它的 star 数"
          rows="3"
        ></textarea>
        <template #left>
          <slot name="picker" />
        </template>
        <template #right>
          <ModelPicker borderless />
          <button class="run" :disabled="!task.trim() || !props.tabId" title="运行" @click="run"><Icon name="play" :size="12" /></button>
        </template>
      </InputBox>
    </div>
  </div>
</template>

<style scoped>
.panel { display: flex; flex-direction: column; gap: var(--space-2); flex: 1 1 auto; min-height: 0; overflow: hidden; }
/* Bottom zone: the task input box, pinned to the panel bottom */
.form-zone {
  margin-top: auto;
}
.primary {
  background: var(--accent); border: none; color: var(--accent-ink); font-weight: 600;
  border-radius: var(--radius); padding: 6px 16px; cursor: pointer; font-size: 12px; white-space: nowrap;
  transition: filter var(--dur-fast);
}
.primary:hover:not(:disabled) { filter: brightness(1.1); }
.primary.sm { padding: 5px 12px; }
.primary:disabled { opacity: 0.5; }
.ghost {
  background: transparent; border: 1px solid var(--border); color: var(--text-dim);
  border-radius: var(--radius); padding: 6px 14px; cursor: pointer; font-size: 12px;
}
.ghost.sm { padding: 5px 10px; }
.ghost:hover:not(:disabled) { color: var(--text); background: var(--hover); }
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
.tpl-del { display: inline-flex; align-items: center; background: transparent; border: none; color: var(--text-faint); cursor: pointer; font-size: 11px; padding: 0 2px; }
.tpl-del:hover { color: var(--danger); }
.warn { color: var(--warn); font-size: 12px; }
</style>
