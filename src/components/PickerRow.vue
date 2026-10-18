<script setup lang="ts">
// Mode/model pickers as one row. Rendered directly above the chat input (ask
// mode) and above each scene panel's task form (auto mode) so the pickers
// always sit immediately above the input box. In auto mode the scene picker
// joins the row too (mirroring the agent mode's 操作方法 bar).

import ModeModelPicker from "./ModeModelPicker.vue";
import Dropdown from "./Dropdown.vue";
import type { DropdownOption } from "./Dropdown.vue";

defineProps<{
  modelValue: string;
  /** Hide the model picker (it docks next to the run button instead). */
  noModel?: boolean;
  /** Borderless dropdowns — for pickers docked inside the input box. */
  borderless?: boolean;
  /** Auto-mode scene picker; hidden when null/undefined. */
  scene?: string | null;
  sceneOptions?: DropdownOption[];
}>();
const emit = defineEmits<{
  (e: "update:modelValue", v: string): void;
  (e: "update:scene", v: string): void;
}>();
</script>

<template>
  <div class="picker-row">
    <ModeModelPicker
      :model-value="modelValue"
      :no-model="noModel"
      :borderless="borderless"
      @update:model-value="(v) => emit('update:modelValue', v)"
    />
    <template v-if="scene && sceneOptions">
      <span class="bar-label">场景</span>
      <Dropdown
        class="scene-dd"
        compact
        :borderless="borderless"
        :model-value="scene"
        :options="sceneOptions"
        @update:model-value="(v) => emit('update:scene', v)"
      />
    </template>
  </div>
</template>

<style scoped>
.picker-row {
  display: flex;
  align-items: center;
  gap: var(--space-1);
}
.bar-label {
  font-size: 11px;
  color: var(--text-faint);
  flex-shrink: 0;
}
</style>
