<script setup lang="ts">
// Renders the toast store's notice. Mounted once per window root — App.vue
// (main window) and SidebarApp.vue (sidebar window).
//
// The band is passed in by each root because the two windows have different
// constraints. The main window's tab webviews are native children ABOVE this
// webview, so a notice is only ever visible inside the chrome strip: the free
// middle of the 32px title bar, between the brand and the window controls
// (one ellipsized line, full text in the tooltip). The sidebar has no webviews
// and puts it just under its conversation header, clear of the header's button
// cluster (the window can be as narrow as 280px) — there it wraps.

import { useToastStore } from "../stores/toast";

withDefaults(
  defineProps<{
    /** Offsets (px) of the notice band inside the window. */
    top: number;
    left: number;
    right: number;
    /** Clamp to one line (height-constrained strips). */
    singleLine?: boolean;
  }>(),
  { singleLine: false },
);

const toast = useToastStore();
</script>

<template>
  <Teleport to="body">
    <div
      v-if="toast.current"
      class="toast-host"
      :class="{ 'single-line': singleLine }"
      :style="{ top: top + 'px', left: left + 'px', right: right + 'px' }"
    >
      <div class="toast" :class="toast.current.kind" :title="toast.current.text" role="status">
        <span class="toast-text">{{ toast.current.text }}</span>
        <button v-if="toast.current.action" class="toast-action" @click="toast.runAction()">
          {{ toast.current.action.label }}
        </button>
        <button class="toast-close" title="关闭" aria-label="关闭" @click="toast.dismiss()">×</button>
      </div>
    </div>
  </Teleport>
</template>

<style scoped>
.toast-host {
  position: fixed;
  /* Above popovers and modal overlays (a notice raised while one is open must
   * stay readable), below context menus. The sidebar's dropdown menus all open
   * upward from the composer at the bottom, so they never reach this strip. */
  z-index: 200;
  display: flex;
  justify-content: center;
  pointer-events: none;
}
.toast {
  display: flex;
  align-items: flex-start;
  gap: var(--space-1);
  min-width: 0;
  max-width: 100%;
  padding: 4px 5px 4px 10px;
  background: var(--chrome-bg-3);
  border: 1px solid var(--border-light);
  border-left: 2px solid var(--danger);
  border-radius: var(--radius);
  box-shadow: var(--shadow-menu);
  color: var(--text);
  font-size: 12px;
  line-height: 1.5;
  pointer-events: auto;
  animation: pop-in var(--dur-fast) var(--ease-out);
}
.toast.info {
  border-left-color: var(--accent);
}
.toast-text {
  min-width: 0;
  overflow-wrap: anywhere;
  /* At most three lines — the rest is in the tooltip. */
  max-height: 4.6em;
  overflow: hidden;
}
.single-line .toast {
  align-items: center;
  height: 24px;
}
.single-line .toast-text {
  white-space: nowrap;
  text-overflow: ellipsis;
  max-height: none;
}
/* The notice's optional action ("打开" a finished download): a small accent
   pill that survives the 24px single-line strip. */
.toast-action {
  flex: 0 0 auto;
  align-self: center;
  border: 1px solid rgba(var(--accent-rgb) / 0.45);
  background: rgba(var(--accent-rgb) / 0.12);
  color: var(--accent);
  font-size: 11.5px;
  line-height: 1;
  padding: 3px 8px;
  border-radius: var(--radius-full);
  cursor: pointer;
  white-space: nowrap;
}
.toast-action:hover {
  background: rgba(var(--accent-rgb) / 0.22);
  color: var(--accent-strong);
}
.toast-close {
  flex: 0 0 auto;
  border: none;
  background: transparent;
  color: var(--text-faint);
  font-size: 13px;
  line-height: 1;
  padding: 2px 4px;
  border-radius: var(--radius-xs);
}
.toast-close:hover {
  background: var(--hover-strong);
  color: var(--text);
}
</style>
