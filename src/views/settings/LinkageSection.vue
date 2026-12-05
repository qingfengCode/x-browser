<script setup lang="ts">
// 划词问 AI (page↔AI linkage): one switch, applied immediately. The backend
// flips the mode on every open tab and persists it, so this section is NOT
// part of the dialog's footer save — there is no draft to collect.

import { onMounted, ref } from "vue";
import { errorMessage } from "../../lib/errors";
import { useToastStore } from "../../stores/toast";
import * as api from "../../lib/tauri";

const toast = useToastStore();
const enabled = ref(false);
const busy = ref(false);
const loadErr = ref("");

onMounted(async () => {
  try {
    enabled.value = await api.getLinkageMode();
  } catch (e) {
    loadErr.value = errorMessage(e);
  }
});

async function set(on: boolean) {
  if (busy.value) return;
  busy.value = true;
  const prev = enabled.value;
  enabled.value = on;
  try {
    await api.setLinkageMode(on);
  } catch (e) {
    // Keep the switch honest when the backend refused the change.
    enabled.value = prev;
    toast.error("切换「划词问 AI」失败", e);
  } finally {
    busy.value = false;
  }
}
</script>

<template>
  <div>
    <h3 class="section-title">划词问 AI</h3>
    <p class="hint">
      开启后，在网页上选中文字会出现「问 AI」气泡，点击即可把选中的内容送进 AI 助手。
      关闭时网页与助手互不影响。开关立即生效并会被记住，无需点底部「保存」。
    </p>
    <label class="toggle-row">
      <input
        type="checkbox"
        :checked="enabled"
        :disabled="busy"
        @change="set(($event.target as HTMLInputElement).checked)"
      />
      启用划词问 AI
    </label>
    <p v-if="loadErr" class="test-result">读取当前状态失败：{{ loadErr }}</p>
  </div>
</template>

<style scoped src="./shared.css"></style>
<style scoped>
/* shared.css defines .toggle-row for labels inside a .grid; standalone it
   still needs to be a flex row. */
.toggle-row {
  display: flex;
}
</style>
