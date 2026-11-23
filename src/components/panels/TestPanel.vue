<script setup lang="ts">
// AI Testing: enter a test case (steps or natural language), run against the
// active tab, see pass/fail per assertion.

import SceneRunner from "../SceneRunner.vue";
import InputBox from "../InputBox.vue";
import ModelPicker from "../ModelPicker.vue";
import Icon from "../Icon.vue";
import { useSceneRun } from "../../composables/useSceneRun";

const props = defineProps<{ tabId: string | null }>();
const { task, runTask, runCount, run } = useSceneRun("test");

const examples = [
  "打开登录页，用错误密码登录，验证出现错误提示",
  "在搜索框输入 'tauri' 并回车，验证结果列表非空",
  "打开注册页，留空必填字段提交，验证表单校验提示",
];

function useExample(e: string) {
  task.value = e;
}
</script>

<template>
  <div class="panel">
    <div class="examples">
      <span>示例：</span>
      <button v-for="(e, i) in examples" :key="i" class="ex" @click="useExample(e)">{{ e }}</button>
    </div>
    <SceneRunner v-if="runTask" :key="runCount" scene="test" :task="runTask" :tab-id="props.tabId" />
    <p v-else-if="!props.tabId" class="warn">请先打开一个标签页作为被测对象。</p>

    <!-- Test input (unified input box): picker + run docked bottom-right -->
    <div class="form-zone">
      <InputBox>
        <textarea
          v-model="task"
          placeholder="描述测试用例，例如：打开页面 X，执行 Y，验证 Z…"
          rows="3"
        ></textarea>
        <template #left>
          <slot name="picker" />
        </template>
        <template #right>
          <ModelPicker borderless />
          <button class="run" :disabled="!task.trim() || !props.tabId" title="运行测试" @click="run"><Icon name="play" :size="12" /></button>
        </template>
      </InputBox>
    </div>
  </div>
</template>

<style scoped>
.panel { display: flex; flex-direction: column; gap: var(--space-2); flex: 1 1 auto; min-height: 0; }
/* Bottom zone: the test input box, pinned to the panel bottom */
.form-zone {
  margin-top: auto;
}
.examples { display: flex; flex-wrap: wrap; gap: var(--space-1); align-items: center; }
.examples span { font-size: 11px; color: var(--text-faint); }
.ex {
  background: transparent; border: 1px solid var(--border); color: var(--text-dim);
  border-radius: var(--radius); padding: 3px 8px; font-size: 11px; cursor: pointer;
}
.ex:hover { color: var(--text); border-color: var(--border-light); }
.warn { color: var(--warn); font-size: 12px; }
</style>
