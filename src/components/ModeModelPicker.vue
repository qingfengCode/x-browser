<script setup lang="ts">
// Mode (对话/任务/智能体/脚本) + model pickers. Shared by the ask/auto picker
// row above the input box and the agent/script panels' tool bars. Ask mode
// relocates the model picker into the chat input's action row, so it passes
// `noModel` to hide it here.

import Dropdown from "./Dropdown.vue";
import ModelPicker from "./ModelPicker.vue";
import type { DropdownOption } from "./Dropdown.vue";

defineProps<{
  modelValue: string;
  /** Hide the model picker (it docks next to the send/run button instead). */
  noModel?: boolean;
  /** Borderless mode dropdown — for pickers embedded in the input box. */
  borderless?: boolean;
}>();
const emit = defineEmits<{ (e: "update:modelValue", v: string): void }>();

const modeOptions: DropdownOption[] = [
  { value: "ask", label: "对话", icon: "💬" },
  { value: "auto", label: "任务", icon: "🤖" },
  { value: "agent", label: "智能体", icon: "🧠" },
  { value: "script", label: "脚本", icon: "📜" },
];
</script>

<template>
  <Dropdown
    class="mode-dd"
    compact
    :borderless="borderless"
    :model-value="modelValue"
    :options="modeOptions"
    @update:model-value="(v) => emit('update:modelValue', v)"
  />
  <ModelPicker v-if="!noModel" :borderless="borderless" />
</template>

<style scoped>
.mode-dd {
  flex: 0 0 auto;
}
</style>
