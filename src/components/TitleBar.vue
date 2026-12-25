<script setup lang="ts">
// Custom title bar for the main window (native decorations are off).
//
// The whole bar is a `data-tauri-drag-region` so it drags the window, and the
// right side carries the window controls (minimize / maximize / close) plus
// the browser-settings gear and About buttons just left of the minimize
// button. Colors match the app's dark chrome palette so the strip reads as
// one continuous dark surface.
//
// In full screen (`fullscreen`) the tab strip and the toolbar are gone and
// this strip is all that is left of the chrome — on purpose. It keeps the
// window controllable (the custom title bar IS the window frame: without it
// a full-screen window could neither be moved nor closed with the mouse)
// and gives the one action full screen needs: a way out.

import { onBeforeUnmount, onMounted, ref } from "vue";
import { getCurrentWindow } from "@tauri-apps/api/window";

withDefaults(
  defineProps<{
    /** Full-screen mode: the page fills the window, the rest of the chrome is hidden. */
    fullscreen?: boolean;
    /** The active page's title, shown next to the brand. */
    pageTitle?: string;
  }>(),
  { fullscreen: false, pageTitle: "" },
);

const emit = defineEmits<{
  (e: "open-about"): void;
  (e: "open-settings"): void;
  (e: "exit-fullscreen"): void;
}>();

const win = getCurrentWindow();
const maximized = ref(false);
let unlistenResized: (() => void) | null = null;
/** `win.onResized()` resolves on an IPC round-trip. If the bar unmounts before
 *  it lands, the handle arrives AFTER onBeforeUnmount already ran — the
 *  listener then stays registered for the whole window lifetime, calling into
 *  a dead component on every resize. */
let unmounted = false;

async function refreshMaximized() {
  const m = await win.isMaximized();
  if (!unmounted) maximized.value = m;
}

function onDblClick(e: MouseEvent) {
  // Window control buttons shouldn't trigger the maximize toggle.
  if ((e.target as HTMLElement).closest("button")) return;
  guard(win.toggleMaximize());
}

// Window-control calls reject when the window is already gone or not resizable
// (maximized, closing). An unhandled rejection made the button look dead with
// nothing the user could act on.
function guard(p: Promise<unknown>) {
  p.catch((e) => console.error("[titlebar] window call failed:", e));
}

// Left-drag on the top strip resizes from the N edge. Tauri's native
// undecorated resize hit-testing doesn't reach multiwebview windows
// (tauri-apps/tauri#9268), and the drag region would swallow it anyway.
function onResizeStart(e: MouseEvent) {
  if (e.button === 0 && !maximized.value) guard(win.startResizeDragging("North"));
}

onMounted(() => {
  refreshMaximized();
  // Maximizing/restoring fires a resize on Windows, keeping the □/❐ icon in
  // sync (the restore icon needs the state, not just the event).
  win.onResized(() => refreshMaximized()).then((u) => {
    if (unmounted) u();
    else unlistenResized = u;
  });
});

onBeforeUnmount(() => {
  unmounted = true;
  unlistenResized?.();
});
</script>

<template>
  <div class="titlebar" data-tauri-drag-region @dblclick="onDblClick">
    <!-- 5px top strip for N-edge resize; deliberately NOT a drag region. -->
    <div class="resize-strip" @mousedown="onResizeStart"></div>
    <div class="titlebar-title" data-tauri-drag-region>
      <span class="brand-mark" data-tauri-drag-region>
        <svg viewBox="0 0 16 16" width="11" height="11" fill="none" stroke="#fff" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round">
          <path d="M2 8.5l2.2-2.2a1.2 1.2 0 0 1 1.7 0L8 8.5M7 7.5l1.6-1.6a1.2 1.2 0 0 1 1.7 0L13.5 10" />
          <path d="M11 3.2l.5 1.3 1.3.5-1.3.5-.5 1.3-.5-1.3L9.2 5l1.3-.5z" fill="#fff" stroke="none" />
        </svg>
      </span>
      <span class="brand-name">x-browser</span>
      <slot name="actions" />
      <!-- What the window is showing — the same text the taskbar carries. -->
      <span v-if="pageTitle && !fullscreen" class="page-title" :title="pageTitle">{{ pageTitle }}</span>
      <template v-if="fullscreen">
        <button class="fs-exit" title="退出全屏 (F11 / Esc)" @click="emit('exit-fullscreen')">
          退出全屏
        </button>
        <span v-if="pageTitle" class="page-title fs-page" :title="pageTitle">{{ pageTitle }}</span>
      </template>
    </div>
    <div class="titlebar-controls">
      <button v-if="!fullscreen" class="tb-btn" title="设置" @click="emit('open-settings')">
        <svg viewBox="0 0 24 24" width="14" height="14" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
          <path d="M12.22 2h-.44a2 2 0 0 0-2 2v.18a2 2 0 0 1-1 1.73l-.43.25a2 2 0 0 1-2 0l-.15-.08a2 2 0 0 0-2.73.73l-.22.38a2 2 0 0 0 .73 2.73l.15.1a2 2 0 0 1 1 1.72v.51a2 2 0 0 1-1 1.74l-.15.09a2 2 0 0 0-.73 2.73l.22.38a2 2 0 0 0 2.73.73l.15-.08a2 2 0 0 1 2 0l.43.25a2 2 0 0 1 1 1.73V20a2 2 0 0 0 2 2h.44a2 2 0 0 0 2-2v-.18a2 2 0 0 1 1-1.73l.43-.25a2 2 0 0 1 2 0l.15.08a2 2 0 0 0 2.73-.73l.22-.39a2 2 0 0 0-.73-2.73l-.15-.08a2 2 0 0 1-1-1.74v-.5a2 2 0 0 1 1-1.74l.15-.09a2 2 0 0 0 .73-2.73l-.22-.38a2 2 0 0 0-2.73-.73l-.15.08a2 2 0 0 1-2 0l-.43-.25a2 2 0 0 1-1-1.73V4a2 2 0 0 0-2-2z" />
          <circle cx="12" cy="12" r="3" />
        </svg>
      </button>
      <button v-if="!fullscreen" class="tb-btn about" title="关于 x-browser" @click="emit('open-about')">
        <svg viewBox="0 0 16 16" width="14" height="14" fill="none" stroke="currentColor" stroke-width="1.3">
          <circle cx="8" cy="8" r="6.4" />
          <path d="M8 7.2v3.6" stroke-linecap="round" />
          <circle cx="8" cy="5" r="0.9" fill="currentColor" stroke="none" />
        </svg>
      </button>
      <button class="tb-btn" title="最小化" @click="guard(win.minimize())">
        <svg viewBox="0 0 16 16" width="14" height="14" fill="none" stroke="currentColor" stroke-width="1.3">
          <path d="M2.5 8h11" stroke-linecap="round" />
        </svg>
      </button>
      <button class="tb-btn" :title="maximized ? '还原' : '最大化'" @click="guard(win.toggleMaximize())">
        <svg v-if="!maximized" viewBox="0 0 16 16" width="14" height="14" fill="none" stroke="currentColor" stroke-width="1.3">
          <rect x="3" y="3" width="10" height="10" rx="1" />
        </svg>
        <svg v-else viewBox="0 0 16 16" width="14" height="14" fill="none" stroke="currentColor" stroke-width="1.3">
          <path d="M6 6V3.6A.6.6 0 0 1 6.6 3h5.8a.6.6 0 0 1 .6.6v5.8a.6.6 0 0 1-.6.6H10" stroke-linecap="round" />
          <rect x="3" y="6" width="7" height="7" rx="1" />
        </svg>
      </button>
      <button class="tb-btn close" title="关闭" @click="guard(win.close())">
        <svg viewBox="0 0 16 16" width="14" height="14" fill="none" stroke="currentColor" stroke-width="1.3">
          <path d="M4 4l8 8M12 4l-8 8" stroke-linecap="round" />
        </svg>
      </button>
    </div>
  </div>
</template>

<style scoped>
.titlebar {
  position: relative;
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

/* Overlays the top 5px of the bar: mousedown here starts a N-resize instead
   of the drag-region move (the drag region checks e.target, so an un-marked
   child never triggers window dragging). Double-click bubbles to the bar's
   maximize toggle, matching native top-edge behavior. */
.resize-strip {
  position: absolute;
  top: 0;
  left: 0;
  right: 0;
  height: 5px;
  cursor: ns-resize;
  z-index: 1;
}

.titlebar-title {
  display: flex;
  align-items: center;
  gap: 7px;
  padding-left: 10px;
  user-select: none;
  -webkit-user-select: none;
}
.brand-mark {
  display: flex;
  align-items: center;
  justify-content: center;
  width: 17px;
  height: 17px;
  border-radius: 5px;
  background: var(--accent-grad);
  box-shadow: 0 1px 4px rgba(var(--accent-rgb) / 0.4);
}
.brand-name {
  font-size: 12px;
  font-weight: 600;
  color: var(--text-dim);
  letter-spacing: 0.2px;
}

/* The active page's title: quiet, on one line, never wider than the strip. */
.page-title {
  min-width: 0;
  max-width: 42vw;
  margin-left: 12px;
  padding-left: 12px;
  border-left: 1px solid var(--border);
  font-size: 12px;
  color: var(--text-faint);
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}

/* Full screen: the one way out that is always on screen. The page has the
   keyboard, so Esc may never reach the chrome — a button does not care. */
.fs-exit {
  flex: 0 0 auto;
  margin-left: 12px;
  padding: 2px 10px;
  border: 1px solid var(--border-light);
  border-radius: var(--radius-full);
  background: var(--chrome-bg-3);
  color: var(--text-dim);
  font-size: 11.5px;
  font-family: inherit;
  cursor: pointer;
  transition:
    background var(--dur-fast),
    color var(--dur-fast);
}
.fs-exit:hover {
  background: var(--hover-strong);
  color: var(--text);
}
.fs-page {
  margin-left: 10px;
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
  transition: background var(--dur-fast), color var(--dur-fast);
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
