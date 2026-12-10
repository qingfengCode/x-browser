<script setup lang="ts">
// Downloads: whether every download first asks where to save it. One switch,
// written at once by the backend — like 启动 and 划词问 AI, this section is
// NOT part of the dialog's footer save.

import { onMounted, ref } from "vue";
import { errorMessage } from "../../lib/errors";
import { useToastStore } from "../../stores/toast";
import * as api from "../../lib/tauri";

const toast = useToastStore();
const askWhereToSave = ref(false);
const busy = ref(false);
const loadErr = ref("");

onMounted(async () => {
  try {
    askWhereToSave.value = (await api.getBrowserPrefs()).askWhereToSave;
  } catch (e) {
    loadErr.value = errorMessage(e);
  }
});

async function set(on: boolean) {
  if (busy.value) return;
  busy.value = true;
  const prev = askWhereToSave.value;
  askWhereToSave.value = on;
  try {
    await api.setBrowserPrefs({ askWhereToSave: on });
  } catch (e) {
    // Keep the switch honest when the backend could not save the change.
    askWhereToSave.value = prev;
    toast.error("切换「下载前询问保存位置」失败", e);
  } finally {
    busy.value = false;
  }
}
</script>

<template>
  <div>
    <h3 class="section-title">下载</h3>
    <p class="hint">
      关闭时，文件直接保存到系统的「下载」文件夹，可在工具栏的下载按钮里查看进度、打开文件。
      开启后，每个下载开始前会弹出系统的「保存」对话框，由你决定文件名和位置；点取消则不下载。
      开关立即生效并会被记住，无需点底部「保存」。
    </p>
    <label class="toggle-row">
      <input
        type="checkbox"
        :checked="askWhereToSave"
        :disabled="busy"
        @change="set(($event.target as HTMLInputElement).checked)"
      />
      下载前询问保存位置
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
