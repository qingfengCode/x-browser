<script setup lang="ts">
// Minimal context menu: positioned at (x,y), closes on outside click / Esc.

import { onBeforeUnmount, onMounted } from "vue";

export interface MenuItem {
  label: string;
  action: () => void;
  danger?: boolean;
  separator?: boolean;
}

defineProps<{ x: number; y: number; items: MenuItem[] }>();
const emit = defineEmits<{ (e: "close"): void }>();

function onDocClick() {
  emit("close");
}
function onKey(e: KeyboardEvent) {
  if (e.key === "Escape") emit("close");
}
onMounted(() => {
  document.addEventListener("click", onDocClick);
  document.addEventListener("keydown", onKey);
});
onBeforeUnmount(() => {
  document.removeEventListener("click", onDocClick);
  document.removeEventListener("keydown", onKey);
});
</script>

<template>
  <div class="ctx-menu" :style="{ left: x + 'px', top: y + 'px' }" @click.stop>
    <template v-for="(it, i) in items" :key="i">
      <div v-if="it.separator" class="sep"></div>
      <button v-else :class="{ danger: it.danger }" @click="it.action(); emit('close')">
        {{ it.label }}
      </button>
    </template>
  </div>
</template>

<style scoped>
.ctx-menu {
  position: fixed;
  z-index: 1000;
  min-width: 150px;
  background: var(--chrome-bg-2);
  border: 1px solid var(--border-light);
  border-radius: var(--radius-lg);
  padding: 4px;
  box-shadow: 0 8px 24px rgba(0, 0, 0, 0.4);
  display: flex;
  flex-direction: column;
  gap: 1px;
}
button {
  text-align: left;
  border: none;
  background: transparent;
  color: var(--text);
  padding: 6px 12px;
  border-radius: var(--radius);
  cursor: pointer;
  font-size: 12.5px;
  font-family: inherit;
}
button:hover {
  background: var(--hover);
}
button.danger {
  color: var(--danger);
}
.sep {
  height: 1px;
  background: var(--border);
  margin: 3px 0;
}
</style>
