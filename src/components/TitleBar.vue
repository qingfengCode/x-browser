<script setup lang="ts">
// Custom title bar for the main window (native decorations are off).
//
// The whole bar is a `data-tauri-drag-region` so it drags the window, and the
// right side carries the window controls (minimize / maximize / close) plus
// the About button just left of the minimize button. Colors match the app's
// dark chrome palette so the strip reads as one continuous dark surface.

import { onBeforeUnmount, onMounted, ref } from "vue";
import { getCurrentWindow } from "@tauri-apps/api/window";

const emit = defineEmits<{ (e: "open-about"): void }>();

const win = getCurrentWindow();
const maximized = ref(false);
let unlistenResized: (() => void) | null = null;

async function refreshMaximized() {
  maximized.value = await win.isMaximized();
}

function onDblClick(e: MouseEvent) {
  // Window control buttons shouldn't trigger the maximize toggle.
  if ((e.target as HTMLElement).closest("button")) return;
  win.toggleMaximize();
}

onMounted(() => {
  refreshMaximized();
  // Maximizing/restoring fires a resize on Windows, keeping the □/❐ icon in
  // sync (the restore icon needs the state, not just the event).
  win.onResized(() => refreshMaximized()).then((u) => (unlistenResized = u));
});

onBeforeUnmount(() => {
  unlistenResized?.();
});
</script>

<template>
  <div class="titlebar" data-tauri-drag-region @dblclick="onDblClick">
    <div class="titlebar-title" data-tauri-drag-region>x-browser</div>
    <div class="titlebar-controls">
      <button class="tb-btn about" title="关于 x-browser" @click="emit('open-about')">
        <svg viewBox="0 0 16 16" width="14" height="14" fill="none" stroke="currentColor" stroke-width="1.3">
          <circle cx="8" cy="8" r="6.4" />
          <path d="M8 7.2v3.6" stroke-linecap="round" />
          <circle cx="8" cy="5" r="0.9" fill="currentColor" stroke="none" />
        </svg>
      </button>
      <button class="tb-btn" title="最小化" @click="win.minimize()">
        <svg viewBox="0 0 16 16" width="14" height="14" fill="none" stroke="currentColor" stroke-width="1.3">
          <path d="M2.5 8h11" stroke-linecap="round" />
        </svg>
      </button>
      <button class="tb-btn" :title="maximized ? '还原' : '最大化'" @click="win.toggleMaximize()">
        <svg v-if="!maximized" viewBox="0 0 16 16" width="14" height="14" fill="none" stroke="currentColor" stroke-width="1.3">
          <rect x="3" y="3" width="10" height="10" rx="1" />
        </svg>
        <svg v-else viewBox="0 0 16 16" width="14" height="14" fill="none" stroke="currentColor" stroke-width="1.3">
          <path d="M6 6V3.6A.6.6 0 0 1 6.6 3h5.8a.6.6 0 0 1 .6.6v5.8a.6.6 0 0 1-.6.6H10" stroke-linecap="round" />
          <rect x="3" y="6" width="7" height="7" rx="1" />
        </svg>
      </button>
      <button class="tb-btn close" title="关闭" @click="win.close()">
        <svg viewBox="0 0 16 16" width="14" height="14" fill="none" stroke="currentColor" stroke-width="1.3">
          <path d="M4 4l8 8M12 4l-8 8" stroke-linecap="round" />
        </svg>
      </button>
    </div>
  </div>
</template>

<style scoped>
.titlebar {
  display: flex;
  align-items: center;
  justify-content: space-between;
  height: 32px;
  flex: 0 0 auto;
  background: var(--chrome-bg);
  border-bottom: 1px solid var(--border);
  user-select: none;
  -webkit-user-select: none;
}

.titlebar-title {
  padding-left: 12px;
  font-size: 12px;
  color: var(--text-faint);
  letter-spacing: 0.3px;
}

.titlebar-controls {
  display: flex;
  height: 100%;
}

.tb-btn {
  width: 40px;
  height: 100%;
  border: none;
  background: transparent;
  color: var(--text-dim);
  cursor: pointer;
  display: flex;
  align-items: center;
  justify-content: center;
  transition: background 0.12s, color 0.12s;
}

.tb-btn:hover {
  background: var(--hover-strong);
  color: var(--text);
}

/* Close button gets the classic red hover so it is unmistakable. */
.tb-btn.close:hover {
  background: #e81123;
  color: #fff;
}
</style>
