<script setup lang="ts">
// Startup: whether the previous session's tabs are opened again when the app
// starts. One switch, written at once by the backend — like 划词问 AI, this
// section is NOT part of the dialog's footer save.

import { onMounted, ref } from "vue";
import { errorMessage } from "../../lib/errors";
import { useToastStore } from "../../stores/toast";
import * as api from "../../lib/tauri";

const toast = useToastStore();
const enabled = ref(true);
const busy = ref(false);
const loadErr = ref("");

onMounted(async () => {
  try {
    enabled.value = await api.getSessionRestore();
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
    await api.setSessionRestore(on);
  } catch (e) {
    // Keep the switch honest when the backend refused the change.
    enabled.value = prev;
    toast.error("切换「启动时恢复标签页」失败", e);
  } finally {
    busy.value = false;
  }
}
</script>

<template>
  <div>
    <h3 class="section-title">启动</h3>
    <p class="hint">
      开启后，下次启动会重新打开上次关闭时开着的标签页（含固定状态、当时所在的标签页、移动版模式）。
      标签页一有变化就会保存，程序崩溃或被强制结束后同样能恢复。只开着起始页时不算一次会话，照常打开起始页。
      开关立即生效并会被记住，无需点底部「保存」。
    </p>
    <label class="toggle-row">
      <input
        type="checkbox"
        :checked="enabled"
        :disabled="busy"
        @change="set(($event.target as HTMLInputElement).checked)"
      />
      启动时恢复上次打开的标签页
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
