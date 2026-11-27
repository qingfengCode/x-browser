<script setup lang="ts">
// Minimal context menu: positioned at (x,y), closes on outside click / Esc.

import { onBeforeUnmount, onMounted } from "vue";

export interface MenuItem {
  label: string;
  action: () => void;
  danger?: boolean;
  separator?: boolean;
  /** Greyed out and not clickable. */
  disabled?: boolean;
}

defineProps<{
  x: number;
  y: number;
  items: MenuItem[];
  /** Tighter padding/typography for compact menus (e.g. the sidebar header's
   *  ⋯ menu) — matches the Dropdown popup sizing. Default keeps the original
   *  context-menu sizing used by tab/bookmark right-clicks. */
  compact?: boolean;
}>();
const emit = defineEmits<{ (e: "close"): void }>();

function onDocClick() {
  emit("close");
}
function onKey(e: KeyboardEvent) {
  if (e.key === "Escape") emit("close");
}
// Defer the close-on-outside-click listener to a macrotask: this menu can be
// opened by a LEFT click (e.g. the sidebar header's ⋯ button), and a listener
// registered in the mount microtask already sees that same click while it is
// still bubbling to document — instantly closing the just-opened menu.
let registerTimer: number | undefined;
onMounted(() => {
  registerTimer = window.setTimeout(() => {
    document.addEventListener("click", onDocClick);
  }, 0);
  document.addEventListener("keydown", onKey);
});
onBeforeUnmount(() => {
  window.clearTimeout(registerTimer);
  document.removeEventListener("click", onDocClick);
  document.removeEventListener("keydown", onKey);
});
</script>

<template>
  <div class="ctx-menu" :class="{ compact }" :style="{ left: x + 'px', top: y + 'px' }" @click.stop>
    <template v-for="(it, i) in items" :key="i">
      <div v-if="it.separator" class="sep"></div>
      <button v-else :class="{ danger: it.danger }" :disabled="it.disabled" @click="it.action(); emit('close')">
        {{ it.label }}
      </button>
    </template>
  </div>
</template>

<style scoped>
.ctx-menu {
  position: fixed;
  z-index: var(--z-menu);
  min-width: 160px;
  background: var(--chrome-bg-3);
  border: 1px solid var(--border-light);
  border-radius: var(--radius-lg);
  padding: 5px;
  box-shadow: var(--shadow-menu);
  display: flex;
  flex-direction: column;
  gap: 1px;
  animation: ctx-in var(--dur-fast) ease-out;
}
@keyframes ctx-in {
  from { opacity: 0; transform: translateY(-2px) scale(0.98); }
  to { opacity: 1; transform: none; }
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
  transition: background var(--dur-fast);
}
button:hover:not(:disabled) {
  background: var(--hover-strong);
}
button:disabled {
  opacity: 0.45;
}
button.danger {
  color: var(--danger);
}
.sep {
  height: 1px;
  background: var(--border);
  margin: 4px 6px;
}
/* Compact variant: Dropdown-popup sizing (sidebar header ⋯ menu). Width
   hugs the longest item — no reserved minimum. */
.compact {
  min-width: 0;
  padding: 3px;
}
.compact button {
  padding: 4px 8px;
  font-size: 11.5px;
}
.compact .sep {
  margin: 3px 5px;
}
</style>
