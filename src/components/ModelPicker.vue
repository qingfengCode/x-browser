<script setup lang="ts">
// Model selector: one entry per configured provider. Shared by the picker row
// (inside ModeModelPicker, for the auto/agent/script tool bars) and the chat
// input's action row (ask mode, docked left of the send button — borderless).

import { computed } from "vue";
import { useSettingsStore } from "../stores/settings";
import { useToastStore } from "../stores/toast";
import Dropdown from "./Dropdown.vue";
import type { DropdownOption } from "./Dropdown.vue";

withDefaults(defineProps<{ borderless?: boolean }>(), { borderless: false });

const settings = useSettingsStore();
const toast = useToastStore();

const providerOptions = computed<DropdownOption[]>(() =>
  Object.entries(settings.providers).map(([id, p]) => ({
    value: id,
    label: p.name || p.model || id,
    icon: undefined,
  }))
);

async function onPickModel(id: string) {
  try {
    await settings.setActive(id);
  } catch (e) {
    // setActive rolls the store back; surface the failure instead of an
    // unhandled rejection with no feedback.
    console.error("[model] switch failed:", e);
    toast.error("切换模型失败", e);
  }
}
</script>

<template>
  <Dropdown
    class="model-dd"
    compact
    :borderless="borderless"
    :model-value="settings.active"
    :options="providerOptions"
    :placeholder="providerOptions.length ? '选择模型' : '未配置模型'"
    :title="'当前模型：' + (settings.active ? settings.providers[settings.active]?.model : '')"
    @update:model-value="onPickModel"
  />
</template>

<style scoped>
.model-dd {
  flex: 0 0 auto;
  min-width: 0;
}
.model-dd :deep(.trigger .lbl) {
  max-width: 110px;
}
</style>
