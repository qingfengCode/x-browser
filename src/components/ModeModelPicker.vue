<script setup lang="ts">
// Mode (对话/自动/智能体/脚本) + model pickers. Shared by the ask/auto picker
// row above the input box and the agent/script panels' tool bars.

import { computed } from "vue";
import { useSettingsStore } from "../stores/settings";
import Dropdown from "./Dropdown.vue";
import type { DropdownOption } from "./Dropdown.vue";

defineProps<{ modelValue: string }>();
const emit = defineEmits<{ (e: "update:modelValue", v: string): void }>();

const settings = useSettingsStore();

const modeOptions: DropdownOption[] = [
  { value: "ask", label: "对话", icon: "💬" },
  { value: "auto", label: "自动", icon: "🤖" },
  { value: "agent", label: "智能体", icon: "🧠" },
  { value: "script", label: "脚本", icon: "📜" },
];

// Model selector: one entry per configured provider. Empty when none configured.
const providerOptions = computed<DropdownOption[]>(() =>
  Object.entries(settings.providers).map(([id, p]) => ({
    value: id,
    label: p.name || p.model || id,
    icon: undefined,
  }))
);

async function onPickModel(id: string) {
  await settings.setActive(id);
}
</script>

<template>
  <Dropdown
    class="mode-dd"
    compact
    :model-value="modelValue"
    :options="modeOptions"
    @update:model-value="(v) => emit('update:modelValue', v)"
  />
  <Dropdown
    class="model-dd"
    compact
    :model-value="settings.active"
    :options="providerOptions"
    :placeholder="providerOptions.length ? '选择模型' : '未配置模型'"
    :title="'当前模型：' + (settings.active ? settings.providers[settings.active]?.model : '')"
    @update:model-value="onPickModel"
  />
</template>

<style scoped>
.mode-dd {
  flex: 0 0 auto;
}
.model-dd {
  flex: 1 1 auto;
  min-width: 0;
}
.model-dd :deep(.trigger .lbl) {
  max-width: none;
}
</style>
