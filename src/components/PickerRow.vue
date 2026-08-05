<script setup lang="ts">
// Mode/model pickers + linkage toggle, as one row. Rendered directly above the
// chat input (ask mode) and above each scene panel's task form (auto mode) so
// the pickers always sit immediately above the input box. In auto mode the
// scene picker joins the row too (mirroring the agent mode's 操作方法 bar).

import ModeModelPicker from "./ModeModelPicker.vue";
import Dropdown from "./Dropdown.vue";
import type { DropdownOption } from "./Dropdown.vue";

defineProps<{
  modelValue: string;
  linkageOn: boolean;
  /** Auto-mode scene picker; hidden when null/undefined. */
  scene?: string | null;
  sceneOptions?: DropdownOption[];
}>();
const emit = defineEmits<{
  (e: "update:modelValue", v: string): void;
  (e: "update:scene", v: string): void;
  (e: "toggleLinkage"): void;
}>();
</script>

<template>
  <div class="picker-row">
    <ModeModelPicker
      :model-value="modelValue"
      @update:model-value="(v) => emit('update:modelValue', v)"
    />
    <template v-if="scene && sceneOptions">
      <span class="bar-label">场景</span>
      <Dropdown
        class="scene-dd"
        compact
        :model-value="scene"
        :options="sceneOptions"
        @update:model-value="(v) => emit('update:scene', v)"
      />
    </template>
    <label class="linkage-switch" title="联动模式：选中页面文字后出现「问AI」气泡">
      <span class="sw-track" :class="{ on: linkageOn }" @click="emit('toggleLinkage')">
        <span class="sw-label">联动</span>
        <span class="sw-thumb"></span>
      </span>
    </label>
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
/* Linkage toggle switch — label lives inside the track */
.linkage-switch {
  cursor: pointer;
  user-select: none;
  display: flex;
  align-items: center;
}
.sw-track {
  position: relative;
  width: 46px;
  height: 18px;
  border-radius: 9px;
  background: var(--border);
  transition: background 0.2s;
  flex-shrink: 0;
}
.sw-track.on {
  background: var(--accent);
}
.sw-label {
  position: absolute;
  top: 50%;
  transform: translateY(-50%);
  right: 5px;
  font-size: 9px;
  line-height: 1;
  white-space: nowrap;
  color: var(--text-faint);
  transition: color 0.2s;
}
.sw-track.on .sw-label {
  right: auto;
  left: 6px;
  color: #14161a;
  font-weight: 600;
}
.sw-thumb {
  position: absolute;
  top: 2px;
  left: 2px;
  width: 14px;
  height: 14px;
  border-radius: 50%;
  background: #fff;
  box-shadow: 0 1px 3px rgba(0, 0, 0, 0.3);
  transition: transform 0.2s;
}
.sw-track.on .sw-thumb {
  transform: translateX(28px);
}
</style>
